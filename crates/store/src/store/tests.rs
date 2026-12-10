//! Multi-repository `Store::open` recovery isolation tests (SEAM-1): a bit-flip inside one
//! repository's record in `changesets` must never block indexing or serving healthy repositories
//! written after it, while never indexing or serving corrupt bytes and still stopping at torn
//! uncommitted tails.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hyper_block::block::BlockFile;
use slates_land::store_root::{StoreGrant, StoreRoot};

use super::{
  CHANGESET_ENTRY_BYTES, Contents, LOG_FILE, LogHead, PIECE_BYTES, PieceMetrics, ROWS_FILE,
  SEAL_ROW, Sizing, Store, StoreError, VALUE_BYTES, adopt, block_key, changeset_key, engine_sizing,
  forget_payload_section, inspect_log_file, keyed_block_tag, payloads,
  prepare_damaged_preamble_log, prepare_empty_log, prepare_sealed_log, put_changeset_counted,
  read_seal_row, read_verified_span_with, section_texts, validate_sizing_bounds,
  verify_keyed_section_and_block_digests, write_known_keyed_section,
};
use crate::log::{
  ChangesetLog, FORMAT, HEADER_BYTES, Header, LogError, SEAL_BYTES, SEAL_PREAMBLE_BYTES,
  SECTION_HEAD_BYTES, SectionKind, TRAILER_BYTES, Tool, encode_seal_preamble,
};
use crate::staging::Staging;
use crate::texts::{self, Place, TextCache, TextEntry};

/// Scratch directory beside the test binary, removed on drop (never `/tmp`, R1).
struct ScratchDir {
  path: PathBuf,
}

impl ScratchDir {
  #[allow(clippy::disallowed_methods)] // test code: scratch store directory beside test binary
  fn new(name: &str) -> Self {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::current_exe()
      .unwrap()
      .parent()
      .unwrap()
      .join(format!(
        "slates-store-lib-{name}-{}-{seq}",
        std::process::id()
      ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Self {
      path: dir.canonicalize().unwrap(),
    }
  }

  fn path(&self) -> &Path {
    &self.path
  }
}

impl Drop for ScratchDir {
  #[allow(clippy::disallowed_methods)] // test code: clean up scratch store directory
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.path);
  }
}

fn open_store(dir: &Path) -> Store {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  Store::open(
    root,
    Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    },
  )
  .unwrap()
}

fn land_for(
  store: &mut Store,
  tool: Tool,
  repository: u128,
  sequence: u64,
  payload: &[u8],
) -> crate::log::Located {
  let staging = Staging::new(0);
  store
    .land(
      Header {
        tool,
        repository,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: store.grant().id,
        work: 500 + sequence,
        time_ns: sequence,
        sections: 0,
      },
      &[
        (SectionKind::Record, Contents::Bytes(b"refs")),
        (SectionKind::Payload, Contents::Bytes(payload)),
      ],
      &staging,
    )
    .unwrap()
}

fn flip_bit_in_file(path: &Path, offset: u64, bit: u8) {
  let mut file = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open(path)
    .unwrap();
  file.seek(SeekFrom::Start(offset)).unwrap();
  let mut byte = [0u8; 1];
  file.read_exact(&mut byte).unwrap();
  byte[0] ^= 1u8 << bit;
  file.seek(SeekFrom::Start(offset)).unwrap();
  file.write_all(&byte).unwrap();
  file.sync_all().unwrap();
}

fn read_piece_whole(store: &mut Store, payload: &[u8]) -> Option<Vec<u8>> {
  let staging = Staging::new(0);
  let identity = *blake3::hash(payload).as_bytes();
  let len = u64::try_from(payload.len()).unwrap();
  store
    .piece(&staging, &identity, len, 0)
    .unwrap()
    .map(std::borrow::Cow::into_owned)
}

fn pattern_bytes(len: usize, mul: u8, add: u8) -> Vec<u8> {
  (0..len)
    .map(|n| n.to_le_bytes()[0].wrapping_mul(mul).wrapping_add(add))
    .collect()
}

/// Verifies `repository` has one indexed changeset matching `expected_id` and its payload reads
/// back byte-for-byte.
fn assert_single_changeset_intact(
  store: &mut Store,
  repository: u128,
  expected_id: [u8; blake3::OUT_LEN],
  payload: &[u8],
) {
  let rows = store.changesets(repository, 0, 10).unwrap();
  assert_eq!(rows.len(), 1);
  assert_eq!(rows[0].identity, expected_id);
  assert_eq!(read_piece_whole(store, payload).as_deref(), Some(payload));
}

/// Reopens the store at `dir` and verifies repository 1 stays unindexed, Hg/SVN/r4 payloads read
/// back intact, and `log.end()` matches `expected_end`.
fn assert_reopened_after_append(
  dir: &Path,
  hg_bytes: &[u8],
  svn_bytes: &[u8],
  r4_bytes: &[u8],
  expected_end: u64,
) {
  let mut reopened = open_store(dir);
  assert!(reopened.changesets(1, 0, 10).unwrap().is_empty());
  assert_eq!(
    read_piece_whole(&mut reopened, hg_bytes).as_deref(),
    Some(hg_bytes)
  );
  assert_eq!(
    read_piece_whole(&mut reopened, svn_bytes).as_deref(),
    Some(svn_bytes)
  );
  assert_eq!(
    read_piece_whole(&mut reopened, r4_bytes).as_deref(),
    Some(r4_bytes)
  );
  assert_eq!(reopened.log().end(), expected_end);
}

/// SEAM-1: Do: land Git (1), Mercurial (2), and Subversion (3) records into one `Store` without
/// checkpointing `rows`; flip 1 bit in Git's payload on disk; reopen `Store`.
/// Expect: Git's corrupt record is NOT indexed and its payload is NOT served; Hg and SVN ARE
/// indexed and read back with exact bytes; `log.end()` is past record 3; appending record 4
/// preserves Hg and SVN across another reopen.
#[test]
fn multi_protocol_store_recovery_isolates_corrupt_git_record_from_hg_and_svn() {
  let dir = ScratchDir::new("seam1-payload");
  let git_bytes = pattern_bytes(2_048, 7, 1);
  let hg_bytes = pattern_bytes(1_536, 13, 2);
  let svn_bytes = pattern_bytes(1_792, 19, 3);
  let (r1_payload_offset, r2_id, r3_id, r3_end) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    let r3 = land_for(&mut store, Tool::Subversion, 3, 1, &svn_bytes);
    let r1_sections = store.log().sections(&r1).unwrap();
    (r1_sections[1].offset, r2.identity, r3.identity, r3.end())
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r1_payload_offset + 256, 3);

  let mut store = open_store(dir.path());
  assert!(
    store.changesets(1, 0, 10).unwrap().is_empty(),
    "corrupt Git record must never be indexed"
  );
  assert_eq!(read_piece_whole(&mut store, &git_bytes), None);
  assert_single_changeset_intact(&mut store, 2, r2_id, &hg_bytes);
  assert_single_changeset_intact(&mut store, 3, r3_id, &svn_bytes);
  assert_eq!(store.log().end(), r3_end);

  let r4_bytes = b"fresh git push after isolated recovery";
  let r4 = land_for(&mut store, Tool::Git, 4, 1, r4_bytes);
  assert_eq!(r4.offset, r3_end);
  drop(store);

  assert_reopened_after_append(dir.path(), &hg_bytes, &svn_bytes, r4_bytes, r4.end());
}

/// SEAM-1: Do: flip 1 bit in record 1's header mid-file AND leave a torn uncommitted tail after
/// record 3; reopen `Store`, then append record 4.
/// Expect: records 2 (Hg) and 3 (SVN) recover intact, `log.end()` stops at record 3's end
/// (before the torn tail), and record 4 overwrites the torn tail cleanly.
#[test]
fn multi_protocol_store_recovery_isolates_corrupt_header_and_stops_at_torn_tail() {
  let dir = ScratchDir::new("seam1-header-tail");
  let git_bytes = b"git pack with damaged header".to_vec();
  let hg_bytes = b"healthy mercurial bundle after header flip".to_vec();
  let svn_bytes = b"healthy subversion revision after header flip".to_vec();
  let (r1_offset, r3_end) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let _r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    let r3 = land_for(&mut store, Tool::Subversion, 3, 1, &svn_bytes);
    {
      let mut torn = store
        .begin(Header {
          tool: Tool::Git,
          repository: 9,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 99,
          time_ns: 9,
          sections: 1,
        })
        .unwrap();
      torn.section(SectionKind::Payload, 256).unwrap();
      torn.piece(&[0xAB; 256]).unwrap();
      // Dropped uncommitted: torn tail past `r3.end()`.
    }
    (r1.offset, r3.end())
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r1_offset + 12, 1);

  let mut store = open_store(dir.path());
  assert!(store.changesets(1, 0, 10).unwrap().is_empty());
  assert_eq!(
    read_piece_whole(&mut store, &hg_bytes),
    Some(hg_bytes.clone())
  );
  assert_eq!(
    read_piece_whole(&mut store, &svn_bytes),
    Some(svn_bytes.clone())
  );
  assert_eq!(store.log().end(), r3_end);

  let r4_bytes = b"record 4 overwrites torn tail".to_vec();
  let r4 = land_for(&mut store, Tool::Subversion, 3, 2, &r4_bytes);
  assert_eq!(r4.offset, r3_end);
  drop(store);

  let mut reopened = open_store(dir.path());
  assert_eq!(read_piece_whole(&mut reopened, &hg_bytes), Some(hg_bytes));
  assert_eq!(read_piece_whole(&mut reopened, &svn_bytes), Some(svn_bytes));
  assert_eq!(read_piece_whole(&mut reopened, &r4_bytes), Some(r4_bytes));
}

fn to_u64(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// Reads a landed payload in pieces starting at `start_offset` until EOF or error.
fn read_all_pieces(
  store: &mut Store,
  payload: &[u8],
  start_offset: u64,
) -> Result<(Vec<u8>, usize), StoreError> {
  let staging = Staging::new(0);
  let id = *blake3::hash(payload).as_bytes();
  let len = to_u64(payload.len());
  let (mut out, mut offset, mut pieces) = (Vec::new(), start_offset, 0usize);
  while let Some(chunk) = store.piece(&staging, &id, len, offset)? {
    pieces += 1;
    offset += to_u64(chunk.len());
    out.extend_from_slice(&chunk);
  }
  Ok((out, pieces))
}

/// Encodes a checksummed `SLSE` preamble for a foreign format version `format` with valid CRC-32C
/// and bitwise complement so `decode_seal_preamble` classifies it as `UnsupportedFormat(format)`.
fn encode_future_preamble(format: u16, seal: &[u8; SEAL_BYTES]) -> [u8; SEAL_PREAMBLE_BYTES] {
  let mut out = encode_seal_preamble(seal);
  out[4..6].copy_from_slice(&format.to_le_bytes());
  let crc = mantle_crc::crc32c(&out[..40]);
  out[40..44].copy_from_slice(&crc.to_le_bytes());
  out[44..48].copy_from_slice(&(!crc).to_le_bytes());
  out
}

/// Lands `payload` and a healthy sibling, checkpoints, flips one bit at `payload + flip_at`,
/// reopens, and asserts that walking from `start_offset` refuses `LogError::Corrupt` (and when
/// `expect_first_call_refused`, asserts the very first `Store::piece` call refuses with 0 verified
/// reads).
fn assert_corrupt_checkpointed_piece_refused(
  name: &str,
  payload_len: usize,
  flip_at: u64,
  start_offset: u64,
  expect_first_call_refused: bool,
) {
  let dir = ScratchDir::new(name);
  let git_bytes = pattern_bytes(payload_len, 31, 7);
  let hg_bytes = b"checkpointed hg payload staying intact".to_vec();
  let r1_payload_offset = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let _r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    store.checkpoint().unwrap();
    store.log().sections(&r1).unwrap()[1].offset
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r1_payload_offset + flip_at, 4);

  let mut store = open_store(dir.path());
  if expect_first_call_refused {
    let staging = Staging::new(0);
    let id = *blake3::hash(&git_bytes).as_bytes();
    let first = store.piece(&staging, &id, to_u64(git_bytes.len()), start_offset);
    assert!(
      matches!(first, Err(StoreError::Log(LogError::Corrupt(_)))),
      "{name}: first Store::piece(offset={start_offset}) must refuse Corrupt, got {first:?}"
    );
    assert_eq!(store.payload_verifications(), 0);
  } else {
    let walk = read_all_pieces(&mut store, &git_bytes, start_offset);
    assert!(
      matches!(walk, Err(StoreError::Log(LogError::Corrupt(_)))),
      "{name}: full walk from offset={start_offset} must refuse Corrupt, got {walk:?}"
    );
  }
  assert_eq!(read_piece_whole(&mut store, &hg_bytes), Some(hg_bytes));
}

/// SEAM-1 item 3 / Blocker 3 / Round-4 B-rows A5: Do: land and checkpoint payloads of (a) 1 piece
/// (1,000 B), (b) exact 65,536 B read from suffix offset 1, (c) 200,000 B with a bit-flip in
/// piece 1 (+5) and in piece 3 (+150,000) requested at block 2, unaligned across block 2, and
/// walked from offset 0/1; and (d) a healthy 131,089-byte 3-piece payload.
/// Expect: every read touching a flipped block refuses `LogError::Corrupt` before returning any
/// corrupt byte while healthy Hg reads intact; (d) returns exact bytes in 3 pieces hashing each
/// block once (`payload_verifications() == 3`, `piece_bytes_hashed() == 131_089`).
#[test]
fn checkpointed_stale_row_does_not_mask_corrupt_payload_on_piece_read() {
  assert_corrupt_checkpointed_piece_refused("seam1-ckpt-1piece", 1_000, 5, 0, true);
  assert_corrupt_checkpointed_piece_refused("seam1-ckpt-suffix", PIECE_BYTES, 5, 1, true);
  assert_corrupt_checkpointed_piece_refused("seam1-ckpt-mp-first", 200_000, 5, 0, true);
  assert_corrupt_checkpointed_piece_refused(
    "seam1-ckpt-mp-third-direct",
    200_000,
    150_000,
    to_u64(2 * PIECE_BYTES),
    true,
  );
  assert_corrupt_checkpointed_piece_refused(
    "seam1-ckpt-mp-third-unaligned",
    200_000,
    150_000,
    to_u64(2 * PIECE_BYTES - 16),
    true,
  );
  assert_corrupt_checkpointed_piece_refused("seam1-ckpt-mp-third-off0", 200_000, 150_000, 0, false);
  assert_corrupt_checkpointed_piece_refused("seam1-ckpt-mp-third-off1", 200_000, 150_000, 1, false);

  let dir = ScratchDir::new("seam1-ckpt-healthy-3piece");
  let healthy = pattern_bytes(131_089, 17, 3);
  {
    let mut store = open_store(dir.path());
    land_for(&mut store, Tool::Git, 1, 1, &healthy);
    store.checkpoint().unwrap();
  }
  let mut store = open_store(dir.path());
  let (got, pieces) = read_all_pieces(&mut store, &healthy, 0).unwrap();
  assert_eq!((got, pieces), (healthy, 3));
  assert_eq!(store.payload_verifications(), 3);
  assert_eq!(store.piece_bytes_hashed(), 131_089);
}

/// Builds raw serialized bytes of a valid committed record for repository 2 from a separate store.
fn build_forged_record_bytes(forged_payload: &[u8]) -> Vec<u8> {
  let source = ScratchDir::new("seam1-forge-source");
  let mut store = open_store(source.path());
  let record = land_for(&mut store, Tool::Mercurial, 2, 1, forged_payload);
  let bytes = std::fs::read(source.path().join(LOG_FILE)).unwrap();
  bytes[usize::try_from(record.offset).unwrap()..usize::try_from(record.end()).unwrap()].to_vec()
}

/// Asserts that reopening `dir` leaves repository 2 unindexed, refuses serving `forged_payload`,
/// and stops `log.end()` at `expected_end`.
fn assert_forged_tail_rejected(dir: &Path, forged_payload: &[u8], expected_end: u64) {
  let mut store = open_store(dir);
  let repo1 = store.changesets(1, 0, 10).unwrap();
  let repo2 = store.changesets(2, 0, 10).unwrap();
  assert_eq!((repo1.len(), repo2.len()), (1, 0));
  assert_eq!(store.log().end(), expected_end);
  assert_eq!(read_piece_whole(&mut store, forged_payload), None);
}

/// Overwrites an existing scratch file in place (fault injection for torn/truncated logs).
fn overwrite_file(path: &Path, bytes: &[u8]) {
  let mut file = std::fs::OpenOptions::new()
    .write(true)
    .truncate(true)
    .open(path)
    .unwrap();
  file.write_all(bytes).unwrap();
  file.sync_all().unwrap();
}

/// Blocker 1 (`probe_embedded` regression): Do: land repository 1 push 1, then land repository 1
/// push 2 whose payload carries a whole valid record naming repository 2; tear push 2 both by
/// (a) zeroing its trailer at EOF and (b) truncating the file mid-payload after the forged record;
/// reopen `Store`.
/// Expect: repository 2 has 0 rows, its forged payload is never served, and `log.end()` stops right
/// after repository 1's committed push 1.
#[test]
fn torn_record_carrying_forged_record_for_other_repo_is_never_indexed() {
  let forged_payload = b"FORGED: bytes repository 2's owner never pushed";
  let forged = build_forged_record_bytes(forged_payload);

  // Variant A: trailer zeroed at EOF.
  let dir_a = ScratchDir::new("seam1-forged-zero-trailer");
  let (r1_end, torn_end) = {
    let mut store = open_store(dir_a.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"legit git push one");
    let torn = land_for(&mut store, Tool::Git, 1, 2, &forged);
    (r1.end(), torn.end())
  };
  let log_a = dir_a.path().join(LOG_FILE);
  let mut bytes = std::fs::read(&log_a).unwrap();
  let start = usize::try_from(torn_end).unwrap() - TRAILER_BYTES;
  bytes[start..start + TRAILER_BYTES].fill(0);
  overwrite_file(&log_a, &bytes);
  assert_forged_tail_rejected(dir_a.path(), forged_payload, r1_end);

  // Variant B: truncated mid-payload after the embedded forged record.
  let mut padded = forged;
  padded.extend_from_slice(&[0x55; 256]);
  let dir_b = ScratchDir::new("seam1-forged-truncated");
  let (r1_end, torn_end) = {
    let mut store = open_store(dir_b.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"legit git push one");
    let torn = land_for(&mut store, Tool::Git, 1, 2, &padded);
    (r1.end(), torn.end())
  };
  let log_b = dir_b.path().join(LOG_FILE);
  let mut bytes = std::fs::read(&log_b).unwrap();
  bytes.truncate(usize::try_from(torn_end).unwrap() - 128);
  overwrite_file(&log_b, &bytes);
  assert_forged_tail_rejected(dir_b.path(), forged_payload, r1_end);
}

/// Encodes a same-grant `SLCS..SLCC` record image for repository 2 without the store's per-store seal,
/// targeting `target_offset` (or offset 0 when `target_offset == 0`).
fn forge_unsealed_same_grant_record(
  grant: u64,
  target_offset: u64,
  forged_payload: &[u8],
) -> Vec<u8> {
  let sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    99,
  )
  .unwrap();
  if target_offset > 0 {
    let pad = vec![0u8; usize::try_from(target_offset).unwrap()];
    sim.write_all_at(&pad, 0).unwrap();
    sim.sync_data().unwrap();
  }
  let mut log = ChangesetLog::recover(sim, target_offset, |_, _| {}).unwrap();
  let mut record = log
    .begin(Header {
      tool: Tool::Mercurial,
      repository: 2,
      sequence: 1,
      judged_over: 0,
      grant,
      work: 77,
      time_ns: 77,
      sections: 2,
    })
    .unwrap();
  record.section(SectionKind::Record, 4).unwrap();
  record.piece(b"refs").unwrap();
  record
    .section(SectionKind::Payload, to_u64(forged_payload.len()))
    .unwrap();
  record.piece(forged_payload).unwrap();
  let located = record.commit().unwrap();
  let image = log.into_file().durable_image().unwrap();
  image[usize::try_from(located.offset).unwrap()..usize::try_from(located.end()).unwrap()].to_vec()
}

/// Runs C1 (mid-file broken header followed by healthy repo 3) over a real `Store` with either a
/// verbatim copy of the first record sealed by the SAME store or an unsealed exact-offset forgery.
fn assert_c1_store_nested_rejected(exact_offset: bool, forged_payload: &[u8]) {
  let healthy_r3 = b"healthy repository 3 sibling after broken carrier".to_vec();
  let dir = ScratchDir::new(if exact_offset {
    "seam1-c1-exact-offset"
  } else {
    "seam1-c1-verbatim"
  });
  let (carrier_offset, r3_id, r3_end) = {
    let mut store = open_store(dir.path());
    let seed = land_for(&mut store, Tool::Git, 99, 1, b"seed at preamble end");
    let nested_base =
      seed.end() + to_u64(HEADER_BYTES + SECTION_HEAD_BYTES + 4 + SECTION_HEAD_BYTES);
    let forged = if exact_offset {
      forge_unsealed_same_grant_record(store.grant().id, nested_base, forged_payload)
    } else {
      let raw = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
      raw[usize::try_from(seed.offset).unwrap()..usize::try_from(seed.end()).unwrap()].to_vec()
    };
    let carrier = land_for(&mut store, Tool::Git, 1, 1, &forged);
    assert_eq!(
      store.log().sections(&carrier).unwrap()[1].offset,
      nested_base
    );
    let r3 = land_for(&mut store, Tool::Subversion, 3, 1, &healthy_r3);
    (carrier.offset, r3.identity, r3.end())
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), carrier_offset + 8, 2);
  let mut store = open_store(dir.path());
  let seed_rows = store.changesets(99, 0, 10).unwrap();
  assert_eq!(seed_rows.len(), 1);
  assert_eq!(seed_rows[0].offset, to_u64(SEAL_PREAMBLE_BYTES));
  assert!(
    store.changesets(2, 0, 10).unwrap().is_empty(),
    "C1 (exact_offset={exact_offset}): forged repo 2 record must never be indexed"
  );
  assert_eq!(read_piece_whole(&mut store, forged_payload), None);
  assert_single_changeset_intact(&mut store, 3, r3_id, &healthy_r3);
  assert_eq!(store.log().end(), r3_end);
}

/// Runs C2 (zeroed header at EOF) or C3 (zeroed header + trailer at EOF) over a real `Store` with
/// an exact-offset same-grant unsealed forgery embedded inside the carrier payload.
fn assert_c2_c3_store_nested_rejected(zero_trailer: bool, forged_payload: &[u8]) {
  let dir = ScratchDir::new(if zero_trailer {
    "seam1-c3-zero-head-trailer"
  } else {
    "seam1-c2-zero-head"
  });
  let (r1_end, carrier_offset, carrier_end) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"legit git push one");
    let nested_offset =
      r1.end() + to_u64(HEADER_BYTES + SECTION_HEAD_BYTES + 4 + SECTION_HEAD_BYTES);
    let forged = forge_unsealed_same_grant_record(store.grant().id, nested_offset, forged_payload);
    let carrier = land_for(&mut store, Tool::Git, 1, 2, &forged);
    assert_eq!(
      store.log().sections(&carrier).unwrap()[1].offset,
      nested_offset
    );
    (r1.end(), carrier.offset, carrier.end())
  };
  let log_path = dir.path().join(LOG_FILE);
  let mut bytes = std::fs::read(&log_path).unwrap();
  let head_start = usize::try_from(carrier_offset).unwrap();
  bytes[head_start..head_start + HEADER_BYTES].fill(0);
  if zero_trailer {
    let tail_start = usize::try_from(carrier_end).unwrap() - TRAILER_BYTES;
    bytes[tail_start..tail_start + TRAILER_BYTES].fill(0);
  }
  overwrite_file(&log_path, &bytes);
  assert_forged_tail_rejected(dir.path(), forged_payload, r1_end);
}

/// Round-2 Blocker 1 (C1/C2/C3): Do: embed a complete same-grant `SLCS..SLCC` record image naming
/// repository 2 inside repository 1's carrier payload — both (a) a verbatim copy of the first
/// record sealed by the same store and (b) a record freshly encoded for the exact nested offset
/// with the victim store's `grant` but without its per-store seal — and test C1 (mid-file broken
/// header + healthy sibling 3), C2 (zeroed header at EOF), and C3 (zeroed header + trailer torn
/// tail at EOF).
/// Expect: repository 2 is NEVER indexed (`changesets(2)` empty, `piece` returns `None`),
/// repository 3 recovers intact on C1, and `log.end()` stays at the last genuine committed record
/// on C2 and C3.
#[test]
fn nested_same_grant_forged_record_never_indexes_on_broken_header_or_torn_tail() {
  let forged_payload = b"FORGED same-grant repo 2 bytes never pushed by owner";
  assert_c1_store_nested_rejected(false, forged_payload);
  assert_c1_store_nested_rejected(true, forged_payload);
  assert_c2_c3_store_nested_rejected(false, forged_payload);
  assert_c2_c3_store_nested_rejected(true, forged_payload);
}

/// Attempts `Store::open` on `dir`, returning the full `Result`.
fn try_open_store(dir: &Path) -> Result<Store, StoreError> {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir)?,
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant)?;
  Store::open(
    root,
    Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    },
  )
}

/// Writes `bytes` to a brand-new file at `path` without calling disallowed convenience helpers.
fn create_file_with(path: &Path, bytes: &[u8]) {
  let mut file = std::fs::OpenOptions::new()
    .write(true)
    .create_new(true)
    .open(path)
    .unwrap();
  file.write_all(bytes).unwrap();
  file.sync_all().unwrap();
}

/// Snapshot of every regular file name and its exact bytes in `dir`.
fn snapshot_dir(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
  let mut map = std::collections::BTreeMap::new();
  for entry in std::fs::read_dir(dir).unwrap() {
    let entry = entry.unwrap();
    if entry.file_type().unwrap().is_file() {
      let name = entry.file_name().to_string_lossy().into_owned();
      map.insert(name, std::fs::read(entry.path()).unwrap());
    }
  }
  map
}

/// Round-3 Blocker 2 (`upgrade.py::rebuild_index`): Do: land Git, Hg, and SVN records into a
/// `Store` and checkpoint; copy only `changesets` into a fresh store directory without `rows`;
/// open `Store`.
/// Expect: `Store::open` extracts the seal from `changesets`'s `SLSE` preamble, rebuilds `rows`
/// with 100% of records/sections/pieces recovered and `log.end()` preserved, and leaves
/// `changesets` byte-for-byte identical.
#[test]
fn rebuilding_deleted_rows_recovers_all_records_with_byte_identical_log() {
  let src = ScratchDir::new("seam3-rebuild-src");
  let git_bytes = b"git commit payload for rebuild".to_vec();
  let hg_bytes = b"hg bundle payload for rebuild".to_vec();
  let svn_bytes = b"svn revision payload for rebuild".to_vec();
  let (r1, r2, r3, expected_seal) = {
    let mut store = open_store(src.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    let r3 = land_for(&mut store, Tool::Subversion, 3, 1, &svn_bytes);
    store.checkpoint().unwrap();
    (r1, r2, r3, store.seal())
  };
  let log_before = std::fs::read(src.path().join(LOG_FILE)).unwrap();

  let dst = ScratchDir::new("seam3-rebuild-dst");
  create_file_with(&dst.path().join(LOG_FILE), &log_before);
  assert!(!dst.path().join(ROWS_FILE).exists());

  let mut rebuilt = open_store(dst.path());
  assert_eq!(rebuilt.seal(), expected_seal);
  assert_eq!(rebuilt.log().end(), r3.end());
  assert_single_changeset_intact(&mut rebuilt, 1, r1.identity, &git_bytes);
  assert_single_changeset_intact(&mut rebuilt, 2, r2.identity, &hg_bytes);
  assert_single_changeset_intact(&mut rebuilt, 3, r3.identity, &svn_bytes);
  drop(rebuilt);

  let log_after = std::fs::read(dst.path().join(LOG_FILE)).unwrap();
  assert_eq!(log_before, log_after, "rebuild must not mutate changesets");
  assert!(dst.path().join(ROWS_FILE).exists());
}

/// Creates `files` in a fresh scratch directory, verifies `Store::open` refuses with the expected
/// format error (`Some(fmt)`) or `LogError::Corrupt` (`None`), and asserts zero files changed.
fn assert_open_refused_without_mutation(
  name: &str,
  files: &[(&str, &[u8])],
  expected_unsupported: Option<u16>,
) {
  let dir = ScratchDir::new(name);
  for (file_name, bytes) in files {
    create_file_with(&dir.path().join(file_name), bytes);
  }
  let before = snapshot_dir(dir.path());
  let err = try_open_store(dir.path());
  match expected_unsupported {
    Some(fmt) => assert!(
      matches!(err, Err(StoreError::Log(LogError::UnsupportedFormat(found))) if found == fmt),
      "{name}: expected UnsupportedFormat({fmt}), got {err:?}"
    ),
    None => assert!(
      matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
      "{name}: expected Corrupt, got {err:?}"
    ),
  }
  assert_eq!(snapshot_dir(dir.path()), before, "{name}: mutated store");
}

/// Round-3 Blocker 2 (`upgrade.py` refusal & damaged preamble fallback): Do: open (a) a legacy
/// `FORMAT = 1` `SLCS` store (without and with existing `rows`), (b) a future `FORMAT + 1` `SLSE`
/// store, (c) a damaged `SLSE` preamble without `rows`, and (d) a damaged `SLSE` preamble with
/// existing `rows` holding backup `SEAL_ROW`.
/// Expect: (a)-(b) refuse `LogError::UnsupportedFormat(1 | FORMAT + 1)` with ZERO files created or
/// mutated; (c) refuses `LogError::Corrupt` without creating `rows`; (d) recovers 100% of records
/// using backup `SEAL_ROW`.
#[test]
fn opening_unsupported_format_store_refuses_without_mutating_files() {
  let mut legacy = [0u8; HEADER_BYTES];
  legacy[..4].copy_from_slice(b"SLCS");
  legacy[4..6].copy_from_slice(&1u16.to_le_bytes());
  assert_open_refused_without_mutation("seam3-refuse-v1", &[(LOG_FILE, &legacy)], Some(1));
  assert_open_refused_without_mutation(
    "seam3-refuse-v1-rows",
    &[(LOG_FILE, &legacy), (ROWS_FILE, b"legacy-rows-sentinel")],
    Some(1),
  );

  let legacy_v2 = encode_future_preamble(2, &[0x22u8; SEAL_BYTES]);
  assert_open_refused_without_mutation("seam3-refuse-v2", &[(LOG_FILE, &legacy_v2)], Some(2));
  assert_open_refused_without_mutation(
    "seam3-refuse-v2-rows",
    &[(LOG_FILE, &legacy_v2), (ROWS_FILE, b"v2-rows-sentinel")],
    Some(2),
  );

  let future = encode_future_preamble(FORMAT + 1, &[0x33u8; SEAL_BYTES]);
  assert_open_refused_without_mutation("seam3-refuse-v4", &[(LOG_FILE, &future)], Some(FORMAT + 1));

  let mut damaged = encode_seal_preamble(&[0x44u8; SEAL_BYTES]);
  damaged[12] ^= 0xFF;
  assert_open_refused_without_mutation("seam3-damaged-no-rows", &[(LOG_FILE, &damaged)], None);

  // Damaged SLSE preamble WITH existing rows recovers via backup SEAL_ROW.
  let dir_bak = ScratchDir::new("seam3-damaged-with-rows");
  let body = b"survives damaged preamble via backup SEAL_ROW".to_vec();
  let r1 = {
    let mut store = open_store(dir_bak.path());
    land_for(&mut store, Tool::Git, 1, 1, &body)
  };
  flip_bit_in_file(&dir_bak.path().join(LOG_FILE), 16, 0);
  let mut recovered = open_store(dir_bak.path());
  assert_single_changeset_intact(&mut recovered, 1, r1.identity, &body);
  assert_eq!(recovered.log().end(), r1.end());
}

/// Round-3 Blocker 1 (`disk_sector`): Do: zero an aligned 512 B sector over the middle committed
/// record's section head in a real `Store` (sparing the middle record's header), reopen, and land
/// a 5th record.
/// Expect: trailing Hg and SVN records recover intact, `log.end() == svn.end()`, and the 5th
/// record lands at `svn.end()` leaving Hg and SVN bytes intact on disk.
#[test]
fn disk_sector_zeroed_over_middle_record_recovers_siblings_and_preserves_on_next_land() {
  /// Format: standard 512-byte storage sector width.
  const SECTOR: usize = 512;
  let dir = ScratchDir::new("seam3-disk-sector");
  let overhead = HEADER_BYTES + SECTION_HEAD_BYTES + TRAILER_BYTES;
  let hg_bytes = b"healthy Hg after zeroed 512B sector".to_vec();
  let svn_bytes = b"healthy SVN after zeroed 512B sector".to_vec();
  let (hg, svn) = {
    let mut store = open_store(dir.path());
    let staging = Staging::new(0);
    let mut land_one = |tool: Tool, repo: u128, body: &[u8]| {
      store
        .land(
          Header {
            tool,
            repository: repo,
            sequence: 1,
            judged_over: 0,
            grant: store.grant().id,
            work: 1,
            time_ns: 1,
            sections: 1,
          },
          &[(SectionKind::Payload, Contents::Bytes(body))],
          &staging,
        )
        .unwrap()
    };
    // Position record 2 so its section head sits at exact offset 512 (sparing record 2's header!).
    let pad = SECTOR - SEAL_PREAMBLE_BYTES - overhead - HEADER_BYTES;
    land_one(Tool::Git, 1, &vec![b'p'; pad]);
    let middle = land_one(Tool::Git, 2, &vec![b'm'; 2 * SECTOR]);
    assert_eq!(middle.offset + to_u64(HEADER_BYTES), to_u64(SECTOR));
    let hg = land_one(Tool::Mercurial, 3, &hg_bytes);
    let svn = land_one(Tool::Subversion, 4, &svn_bytes);
    (hg, svn)
  };
  let log_path = dir.path().join(LOG_FILE);
  let before = std::fs::read(&log_path).unwrap();
  let mut faulted = before.clone();
  faulted[SECTOR..2 * SECTOR].fill(0);
  overwrite_file(&log_path, &faulted);

  let mut store = open_store(dir.path());
  assert_single_changeset_intact(&mut store, 3, hg.identity, &hg_bytes);
  assert_single_changeset_intact(&mut store, 4, svn.identity, &svn_bytes);
  assert_eq!(store.log().end(), svn.end());
  let fifth = land_for(&mut store, Tool::Git, 5, 1, &[b'n'; 4 * SECTOR]);
  assert_eq!(fifth.offset, svn.end());
  drop(store);

  let after = std::fs::read(&log_path).unwrap();
  let range = usize::try_from(hg.offset).unwrap()..usize::try_from(svn.end()).unwrap();
  assert_eq!(before[range.clone()], after[range]);
}

/// Round-3 A5 (`Store::piece`): Do: land and checkpoint a 2-piece payload, reopen, read piece 0
/// cleanly, then flip 1 bit on disk inside piece 1, and call `Store::piece(offset = PIECE_BYTES)`.
/// Expect: piece 1 refuses `Err(StoreError::Log(LogError::Corrupt(_)))` instead of serving corrupt
/// bytes from a prior verification cache hit.
#[test]
fn a5_disk_bitflip_after_piece_zero_is_caught_on_piece_one() {
  let dir = ScratchDir::new("seam3-a5-piece1");
  let payload = pattern_bytes(131_089, 29, 11);
  let payload_offset = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &payload);
    store.checkpoint().unwrap();
    store.log().sections(&r1).unwrap()[1].offset
  };
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let id = *blake3::hash(&payload).as_bytes();
  let len = to_u64(payload.len());
  let piece0 = store.piece(&staging, &id, len, 0).unwrap().unwrap();
  assert_eq!(piece0.as_ref(), &payload[..PIECE_BYTES]);
  assert_eq!(store.payload_verifications(), 1);

  flip_bit_in_file(
    &dir.path().join(LOG_FILE),
    payload_offset + to_u64(PIECE_BYTES) + 19,
    3,
  );
  let piece1 = store.piece(&staging, &id, len, to_u64(PIECE_BYTES));
  assert!(
    matches!(piece1, Err(StoreError::Log(LogError::Corrupt(_)))),
    "A5: piece 1 after disk bit-flip must refuse Corrupt, got {piece1:?}"
  );
  assert_eq!(store.payload_verifications(), 1);
}

/// Opens a store in `dir` with caller-chosen `sizing`, returning the full `Result`.
fn try_open_store_with(dir: &Path, sizing: Sizing) -> Result<Store, StoreError> {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir)?,
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant)?;
  Store::open(root, sizing)
}

/// Round-4 Item 1 (`Store` end-to-end): Do: land two oversized 512 KiB payloads under small
/// `Sizing`, interleave piece reads across both payloads, copy only `changesets` into a fresh
/// directory without `rows`, reopen, and re-read.
/// Expect: every `Store::piece` call hashes at most `2 * PIECE_BYTES` (O(1) bytes hashed, zero
/// cache cliff) both before and after rebuilding `rows` from `changesets`.
#[test]
fn oversized_and_interleaved_piece_reads_stay_o1_before_and_after_rows_rebuild() {
  let dir = ScratchDir::new("rt4-o1-interleaved");
  let sizing = Sizing {
    memory: 1 << 20,
    disk: 1 << 30,
    extent_bytes: 128 << 10,
    fanout: 8,
  };
  let payload_a = pattern_bytes(8 * PIECE_BYTES + 37, 13, 5);
  let payload_b = pattern_bytes(8 * PIECE_BYTES + 91, 29, 7);
  {
    let mut store = try_open_store_with(dir.path(), sizing).unwrap();
    land_for(&mut store, Tool::Git, 1, 1, &payload_a);
    land_for(&mut store, Tool::Mercurial, 2, 1, &payload_b);
    store.checkpoint().unwrap();
  }
  assert_interleaved_piece_o1(dir.path(), sizing, &payload_a, &payload_b);
  let rebuilt = ScratchDir::new("rt4-o1-interleaved-rebuilt");
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  create_file_with(&rebuilt.path().join(LOG_FILE), &log_bytes);
  assert!(!rebuilt.path().join(ROWS_FILE).exists());
  assert_interleaved_piece_o1(rebuilt.path(), sizing, &payload_a, &payload_b);
}

/// Reads one piece at `off` from `store` and asserts exact bytes and `<= 2 * PIECE_BYTES` hashed.
fn assert_one_o1_piece(
  store: &mut Store,
  staging: &Staging,
  (id, expected): ([u8; blake3::OUT_LEN], &[u8]),
  off: u64,
) {
  let cap = to_u64(PIECE_BYTES);
  let hashed_before = store.piece_bytes_hashed();
  let got = store
    .piece(staging, &id, to_u64(expected.len()), off)
    .unwrap()
    .unwrap();
  let hashed_delta = store.piece_bytes_hashed() - hashed_before;
  let start = usize::try_from(off).unwrap();
  let end = (start + PIECE_BYTES).min(expected.len());
  assert_eq!(got.as_ref(), &expected[start..end]);
  assert!(
    hashed_delta <= 2 * cap,
    "piece(off={off}) hashed {hashed_delta} bytes (> 2 * PIECE_BYTES)"
  );
}

/// Interleaves piece reads across `payload_a` and `payload_b`, asserting every call hashes
/// `<= 2 * PIECE_BYTES` and returns exact bytes.
fn assert_interleaved_piece_o1(dir: &Path, sizing: Sizing, payload_a: &[u8], payload_b: &[u8]) {
  let mut store = try_open_store_with(dir, sizing).unwrap();
  let staging = Staging::new(0);
  let id_a = *blake3::hash(payload_a).as_bytes();
  let id_b = *blake3::hash(payload_b).as_bytes();
  let cap = to_u64(PIECE_BYTES);
  for block in 0..9u64 {
    let off = block * cap;
    assert_one_o1_piece(&mut store, &staging, (id_a, payload_a), off);
    assert_one_o1_piece(&mut store, &staging, (id_b, payload_b), off);
  }
}

/// Round-4 Item 1 (A5 on `places_bytes` & `text_at`/`make_chain`): Do: land a multi-piece payload
/// carrying two full texts and a `Texts` section, checkpoint, flip 1 bit in the second text on
/// disk, and read through both `places_bytes` and `text_at`.
/// Expect: both `places_bytes` and `text_at` refuse `LogError::Corrupt`, and `TextCache` is NOT
/// poisoned (the corrupted text identity stays absent from `cache`).
#[test]
fn a5_disk_bitflip_caught_by_places_bytes_and_text_at_without_poisoning_cache() {
  let dir = ScratchDir::new("rt4-a5-texts");
  let first_text = pattern_bytes(PIECE_BYTES + 64, 17, 3);
  let second_text = pattern_bytes(4_096, 31, 9);
  let payload = [first_text.as_slice(), second_text.as_slice()].concat();
  let payload_id = *blake3::hash(&payload).as_bytes();
  let place1 = Place {
    payload: payload_id,
    offset: 0,
    len: to_u64(first_text.len()),
  };
  let place2 = Place {
    payload: payload_id,
    offset: to_u64(first_text.len()),
    len: to_u64(second_text.len()),
  };
  let id1 = *blake3::hash(&first_text).as_bytes();
  let id2 = *blake3::hash(&second_text).as_bytes();
  let section = texts::encode(&[
    TextEntry {
      path: b"a.bin".to_vec(),
      tool_id: b"n1".to_vec(),
      text: id1,
      len: place1.len,
      base: None,
      place: place1,
      form: texts::Form::Raw,
    },
    TextEntry {
      path: b"b.bin".to_vec(),
      tool_id: b"n2".to_vec(),
      text: id2,
      len: place2.len,
      base: None,
      place: place2,
      form: texts::Form::Raw,
    },
  ]);
  let payload_offset = {
    let mut store = open_store(dir.path());
    let staging = Staging::new(0);
    let located = store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 0,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(&payload)),
          (SectionKind::Texts, Contents::Bytes(&section)),
        ],
        &staging,
      )
      .unwrap();
    store.checkpoint().unwrap();
    store.log().sections(&located).unwrap()[0].offset
  };
  flip_bit_in_file(
    &dir.path().join(LOG_FILE),
    payload_offset + place2.offset + 77,
    2,
  );
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let places_err = store.places_bytes(&staging, &[place2]);
  assert!(matches!(
    places_err,
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
  let mut cache = TextCache::new(1 << 20);
  let text_err = store.text_at(&staging, 1, &id2, 0, &mut cache);
  assert!(matches!(
    text_err,
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
  assert!(
    cache.get(&id2).is_none(),
    "corrupt text must never poison TextCache"
  );
  assert!(
    cache.changesets.is_empty(),
    "corrupt text must not insert sequence into TextCache.changesets"
  );
}

/// Round-4 Items 2 & S1 (`P_FORMAT` bit-flip recovery + preamble self-repair): Do: land and
/// checkpoint a record, flip bit 0 of `P_FORMAT` (offset 4) in `changesets`, reopen `Store` (which
/// must recover via `rows`'s backup `SEAL_ROW` AND repair the 48-byte preamble on disk), then
/// copy only the repaired `changesets` into a fresh directory without `rows` and reopen again.
/// Expect: both reopens succeed with 100% of records intact and `changesets`'s 48-byte preamble
/// repaired cleanly on disk.
#[test]
fn p_format_bitflip_recovers_repairs_preamble_and_survives_rows_deletion() {
  let dir = ScratchDir::new("rt4-pformat-repair");
  let body = b"survives P_FORMAT bit-flip and subsequent rows loss".to_vec();
  let (r1, seal) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &body);
    store.checkpoint().unwrap();
    (r1, store.seal())
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), 4, 0);
  {
    let mut repaired = open_store(dir.path());
    assert_eq!(repaired.seal(), seal);
    assert_single_changeset_intact(&mut repaired, 1, r1.identity, &body);
  }
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  assert_eq!(
    &log_bytes[..SEAL_PREAMBLE_BYTES],
    &encode_seal_preamble(&seal),
    "damaged preamble must be durably repaired on disk"
  );
  let rebuilt_dir = ScratchDir::new("rt4-pformat-rebuilt");
  create_file_with(&rebuilt_dir.path().join(LOG_FILE), &log_bytes);
  assert!(!rebuilt_dir.path().join(ROWS_FILE).exists());
  let mut rebuilt = open_store(rebuilt_dir.path());
  assert_eq!(rebuilt.seal(), seal);
  assert_single_changeset_intact(&mut rebuilt, 1, r1.identity, &body);
}

/// Round-4 Item 4 (Truncated `changesets` refusal): Do: checkpoint a `FORMAT = 3` store, then truncate
/// `changesets` to (a) 48 bytes (`48 < applied`) and (b) 20 bytes (`1..47` with `SEAL_ROW` in
/// `rows`), and call `Store::open`.
/// Expect: both refuse `Err(StoreError::Log(LogError::Corrupt(_)))` without mutating `changesets`
/// or `rows`.
#[test]
fn truncated_changesets_log_refuses_without_mutating_files() {
  for (name, cut) in [("rt4-trunc-48", SEAL_PREAMBLE_BYTES), ("rt4-trunc-20", 20)] {
    let dir = ScratchDir::new(name);
    {
      let mut store = open_store(dir.path());
      land_for(&mut store, Tool::Git, 1, 1, b"checkpointed record");
      store.checkpoint().unwrap();
    }
    let log_path = dir.path().join(LOG_FILE);
    let mut truncated = std::fs::read(&log_path).unwrap();
    truncated.truncate(cut);
    overwrite_file(&log_path, &truncated);
    let before = snapshot_dir(dir.path());
    let err = try_open_store(dir.path());
    assert!(
      matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
      "{name} (cut={cut}): expected Corrupt, got {err:?}"
    );
    assert_eq!(snapshot_dir(dir.path()), before, "{name}: mutated files");
  }
}

/// Round-4 Item 5 (`expected_grant: None` on resync across directory copy): Do: land 3 records in
/// `src`, copy `changesets` to a fresh directory `dst` (different inode -> different `grant_id`),
/// flip 1 bit in record 1's header, and open `Store` on `dst`.
/// Expect: `dst`'s grant id differs from `src`, record 1 is skipped, and records 2 & 3 recover
/// 100% intact.
#[test]
fn copied_changesets_with_flipped_first_header_resyncs_trailing_records() {
  let src = ScratchDir::new("rt4-copy-resync-src");
  let git_bytes = b"record 1 damaged after copy".to_vec();
  let hg_bytes = b"record 2 healthy Hg after copy".to_vec();
  let svn_bytes = b"record 3 healthy SVN after copy".to_vec();
  let (src_grant, r1, r2, r3) = {
    let mut store = open_store(src.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    let r3 = land_for(&mut store, Tool::Subversion, 3, 1, &svn_bytes);
    (store.grant().id, r1, r2, r3)
  };
  let dst = ScratchDir::new("rt4-copy-resync-dst");
  let copied = std::fs::read(src.path().join(LOG_FILE)).unwrap();
  create_file_with(&dst.path().join(LOG_FILE), &copied);
  flip_bit_in_file(&dst.path().join(LOG_FILE), r1.offset + 12, 1);

  let mut recovered = open_store(dst.path());
  assert_ne!(recovered.grant().id, src_grant);
  assert!(recovered.changesets(1, 0, 10).unwrap().is_empty());
  assert_single_changeset_intact(&mut recovered, 2, r2.identity, &hg_bytes);
  assert_single_changeset_intact(&mut recovered, 3, r3.identity, &svn_bytes);
  assert_eq!(recovered.log().end(), r3.end());
}

/// Asserts that opening `dir` with an invalid `sizing` refuses `StoreError::Sizing` without
/// creating `ROWS_FILE` or `LOG_FILE`.
fn assert_bad_sizing_refused_without_rows(dir: &Path, sizing: Sizing, label: &str) {
  let refused = try_open_store_with(dir, sizing);
  assert!(
    matches!(refused, Err(StoreError::Sizing(_)))
      && !dir.join(ROWS_FILE).exists()
      && !dir.join(LOG_FILE).exists(),
    "{label}: expected Sizing refusal with zero store files created, got {refused:?}"
  );
}

/// Round-4 Item 5 / Round-5 Suggestion 3 / Round-7 Suggestion 1 (0-byte `rows` & pre-create sizing
/// validation): Do: call `Store::open` with invalid `memory: 0`, `extent_bytes: 1`, `extent_bytes:
/// 4096`, `fanout: 1`, and `disk = 2, 3, 4 * extent_bytes`; verify `disk = 5 * extent_bytes` opens
/// cleanly in a fresh directory; then test a manually left 0-byte `rows` file beside a sealed
/// `changesets` and reopen with valid `Sizing`.
/// Expect: every invalid sizing (including `extents = 2, 3, 4`) refuses `StoreError::Sizing` BEFORE
/// creating `rows` or `changesets`; `extents = 5` opens cleanly; and reopening over 0-byte `rows`
/// recovers cleanly.
#[test]
fn zero_byte_rows_and_bad_sizing_recover_on_valid_reopen() {
  let valid = Sizing {
    memory: 8 << 20,
    disk: 1 << 30,
    extent_bytes: 128 << 10,
    fanout: 8,
  };
  let dir = ScratchDir::new("rt4-zero-rows");
  assert_bad_sizing_refused_without_rows(dir.path(), Sizing { memory: 0, ..valid }, "memory=0");
  assert_bad_sizing_refused_without_rows(
    dir.path(),
    Sizing {
      extent_bytes: 1,
      ..valid
    },
    "extent_bytes=1",
  );
  assert_bad_sizing_refused_without_rows(
    dir.path(),
    Sizing {
      extent_bytes: 4_096,
      ..valid
    },
    "extent_bytes=4096",
  );
  assert_bad_sizing_refused_without_rows(dir.path(), Sizing { fanout: 1, ..valid }, "fanout=1");
  for extents in [2u64, 3, 4] {
    assert_bad_sizing_refused_without_rows(
      dir.path(),
      Sizing {
        disk: extents * valid.extent_bytes,
        ..valid
      },
      &format!("disk={extents}*extent_bytes"),
    );
  }
  let min_dir = ScratchDir::new("rt7-s1-five-extents");
  let opened_five = try_open_store_with(
    min_dir.path(),
    Sizing {
      disk: 5 * valid.extent_bytes,
      ..valid
    },
  );
  assert!(
    opened_five.is_ok(),
    "extents=5 must open cleanly, got {:?}",
    opened_five.err()
  );

  let body = b"lands cleanly after bad sizing".to_vec();
  let r1 = {
    let mut store = try_open_store_with(dir.path(), valid).unwrap();
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &body);
    store.checkpoint().unwrap();
    r1
  };
  overwrite_file(&dir.path().join(ROWS_FILE), &[]);
  let mut rebuilt = try_open_store_with(dir.path(), valid).unwrap();
  assert_single_changeset_intact(&mut rebuilt, 1, r1.identity, &body);
}

/// Round-5 Blocker 2 (real `Store::open`): Do: create Store A and Store B, flip 1 bit in Store B's
/// seal preamble, pair Store B's damaged `changesets` with Store A's `rows`, call `Store::open`,
/// then pair Store B's `changesets` back with Store B's `rows` and reopen.
/// Expect: mismatched pair refuses `Corrupt("a store seal preamble")` leaving BOTH `changesets`
/// and `rows` byte-identical; pairing Store B back with Store B's `rows` recovers all records.
#[test]
fn damaged_preamble_with_mismatched_rows_refuses_without_mutation_and_recovers_with_own_rows() {
  let dir_a = ScratchDir::new("rt5-b2-store-a");
  let dir_b = ScratchDir::new("rt5-b2-store-b");
  let a_body = b"store A committed payload".to_vec();
  let b1_body = b"store B committed payload 1".to_vec();
  let b2_body = b"store B committed payload 2".to_vec();
  {
    let mut store_a = open_store(dir_a.path());
    let _ = land_for(&mut store_a, Tool::Git, 1, 1, &a_body);
    store_a.checkpoint().unwrap();
  }
  let (b1, b2) = {
    let mut store_b = open_store(dir_b.path());
    let r1 = land_for(&mut store_b, Tool::Mercurial, 10, 1, &b1_body);
    let r2 = land_for(&mut store_b, Tool::Subversion, 20, 1, &b2_body);
    store_b.checkpoint().unwrap();
    (r1, r2)
  };
  flip_bit_in_file(&dir_b.path().join(LOG_FILE), 4, 0);
  let log_b_bytes = std::fs::read(dir_b.path().join(LOG_FILE)).unwrap();
  let rows_a_bytes = std::fs::read(dir_a.path().join(ROWS_FILE)).unwrap();
  let rows_b_bytes = std::fs::read(dir_b.path().join(ROWS_FILE)).unwrap();

  let mixed = ScratchDir::new("rt5-b2-mixed");
  create_file_with(&mixed.path().join(LOG_FILE), &log_b_bytes);
  create_file_with(&mixed.path().join(ROWS_FILE), &rows_a_bytes);
  let before = snapshot_dir(mixed.path());
  let err = try_open_store(mixed.path());
  assert!(matches!(
    err,
    Err(StoreError::Log(LogError::Corrupt("a store seal preamble")))
  ));
  assert_eq!(snapshot_dir(mixed.path()), before);

  // Pair Store B's untouched log back with Store B's rows -> recovers 100% cleanly.
  let restored = ScratchDir::new("rt5-b2-restored");
  create_file_with(&restored.path().join(LOG_FILE), &log_b_bytes);
  create_file_with(&restored.path().join(ROWS_FILE), &rows_b_bytes);
  let mut reopened = open_store(restored.path());
  assert_single_changeset_intact(&mut reopened, 10, b1.identity, &b1_body);
  assert_single_changeset_intact(&mut reopened, 20, b2.identity, &b2_body);
}

/// Round-5 Blocker 3 (real `Store`): Do: land an inline (`<= 64 KiB`) and a multi-piece
/// (`> 64 KiB`) `SectionKind::Record`, checkpoint, flip 1 bit in each record section on disk,
/// reopen, and read both via `Store::read_section`.
/// Expect: both inline and multi-piece tampered `SectionKind::Record` reads refuse `Corrupt`.
#[test]
fn post_checkpoint_record_section_bitflip_refused_for_inline_and_multipiece() {
  let dir = ScratchDir::new("rt5-b3-record-crc");
  let inline_msg = b"svn:log clean-audit-msg".to_vec();
  let multi_msg = pattern_bytes(2 * PIECE_BYTES + 137, 13, 7);
  let staging = Staging::new(0);
  let (inline_off, multi_off) = {
    let mut store = open_store(dir.path());
    let grant = store.grant().id;
    let r1 = store
      .land(
        Header {
          tool: Tool::Subversion,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant,
          work: 1,
          time_ns: 1,
          sections: 0,
        },
        &[(SectionKind::Record, Contents::Bytes(&inline_msg))],
        &staging,
      )
      .unwrap();
    let r2 = store
      .land(
        Header {
          tool: Tool::Subversion,
          repository: 1,
          sequence: 2,
          judged_over: 1,
          grant,
          work: 2,
          time_ns: 2,
          sections: 0,
        },
        &[(SectionKind::Record, Contents::Bytes(&multi_msg))],
        &staging,
      )
      .unwrap();
    store.checkpoint().unwrap();
    let s1 = store.log().sections(&r1).unwrap()[0];
    let s2 = store.log().sections(&r2).unwrap()[0];
    assert_eq!(store.read_section(&s1).unwrap(), inline_msg);
    assert_eq!(store.read_section(&s2).unwrap(), multi_msg);
    (s1.offset, s2.offset)
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), inline_off + 14, 1);
  flip_bit_in_file(
    &dir.path().join(LOG_FILE),
    multi_off + to_u64(PIECE_BYTES + 77),
    2,
  );

  let mut reopened = open_store(dir.path());
  let rows = reopened.changesets(1, 1, 10).unwrap();
  assert_eq!(rows.len(), 2);
  let s1 = reopened.sections(&rows[0]).unwrap()[0];
  let s2 = reopened.sections(&rows[1]).unwrap()[0];
  assert!(matches!(
    reopened.read_section(&s1),
    Err(StoreError::Log(LogError::Corrupt("a section's bytes")))
  ));
  assert!(matches!(
    reopened.read_section(&s2),
    Err(StoreError::Log(LogError::Corrupt("a section's bytes")))
  ));
}

/// Round-5 Blocker 4 (real `Store::open`): Do: land Git (1) and Hg (2), checkpoint, clear
/// `[BLOCK_DIGESTS]` (or flip `S_LEN` of Git's section head), reopen, and also replace Git seq 1.
/// Expect: Case A (`index_checkpoint`) skips corrupt Git and opens/serves Hg cleanly; Case B
/// (`put_changeset_counted`) skips corrupt replaced Git row and lands the replacement cleanly.
#[test]
fn sections_in_s_len_bitflip_isolates_corrupt_repo_on_index_checkpoint_and_replacement() {
  let dir = ScratchDir::new("rt5-b4-s-len");
  let git_bytes = pattern_bytes(512, 7, 1);
  let hg_bytes = pattern_bytes(512, 11, 2);
  let r1_offset = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &git_bytes);
    let _r2 = land_for(&mut store, Tool::Mercurial, 2, 1, &hg_bytes);
    store.rows_mut().delete(&[super::BLOCK_DIGESTS]).unwrap();
    store.checkpoint().unwrap();
    r1.offset
  };
  // Flip bit 30 of S_LEN in r1's first section head (past file end).
  flip_bit_in_file(
    &dir.path().join(LOG_FILE),
    r1_offset + to_u64(HEADER_BYTES + 4 + 3),
    6,
  );

  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.corrupt_rows_skipped(), 1);
  assert_eq!(
    read_piece_whole(&mut reopened, &hg_bytes).as_deref(),
    Some(hg_bytes.as_slice())
  );

  let replacement = b"fresh git landing replacing corrupt S_LEN row".to_vec();
  let _r1_new = land_for(&mut reopened, Tool::Git, 1, 1, &replacement);
  assert_eq!(reopened.corrupt_rows_skipped(), 2);
  assert_eq!(
    read_piece_whole(&mut reopened, &replacement).as_deref(),
    Some(replacement.as_slice())
  );
}

/// Round-5 Suggestion 2 (real `Store::forget`): Do: land a multi-piece payload, checkpoint, flip
/// 1 bit inside the payload on disk, and call `Store::forget`.
/// Expect: `Store::forget` cleans up both `P` and `B` rows without leaking (`Store::piece` returns
/// `Ok(None)` and all `B` rows are absent).
#[test]
fn forget_damaged_multipiece_payload_cleans_p_and_b_rows_without_leak() {
  let dir = ScratchDir::new("rt5-s2-forget");
  let payload = pattern_bytes(3 * PIECE_BYTES + 29, 23, 5);
  let id = *blake3::hash(&payload).as_bytes();
  let payload_off = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, &payload);
    store.checkpoint().unwrap();
    store.log().sections(&r1).unwrap()[1].offset
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), payload_off + 123, 4);

  let mut store = open_store(dir.path());
  let changed = store.forget(1, 1).unwrap();
  assert!(changed >= 2, "must delete both C row and damaged P row");
  let staging = Staging::new(0);
  assert_eq!(
    store
      .piece(&staging, &id, to_u64(payload.len()), 0)
      .unwrap(),
    None
  );
  let mut scratch = Vec::new();
  for blk in 0..4u64 {
    assert!(
      !store
        .rows_mut()
        .get(&block_key(payload_off, blk), &mut scratch)
        .unwrap(),
      "damaged payload B row {blk} must be deleted by Store::forget"
    );
  }
}

/// Pure `SimFile` unit tests for durable `B`-row piece/span authentication, `SLSE` preamble
/// self-repair & format versioning, truncation refusal, `expected_grant: None` resync, sizing
/// bounds, and corrupt-row accounting (runnable without `StoreRoot::identify`).
mod sim_tests {
  use hyper_block::buf::Alignment;
  use hyper_block::sim::{Crash, Fault, SimFile};
  use mantle_engine::shard_db::ShardDb;
  use mantle_engine::store::{Config, IntoFile, MIN_PAGE};
  use mantle_engine::trunk::TrunkConfig;

  use super::*;

  /// [`super::super::forget_changeset`] over the engine itself, then the checkpoint
  /// [`Store::forget`] takes once a forget changed rows.
  fn forget_and_checkpoint<F: BlockFile>(
    rows: &mut ShardDb<F>,
    log: &crate::log::ChangesetLog<F>,
    ids: (u128, u64),
    page_size: usize,
    (value, buffer, index_state): (
      &mut Vec<u8>,
      &mut Vec<u8>,
      &mut super::super::StoreIndexState,
    ),
  ) -> Result<u64, StoreError> {
    let changed =
      super::super::forget_changeset(rows, log, ids, page_size, (value, buffer, index_state))?;
    if changed > 0 {
      super::super::checkpoint_at_log_end(rows, log, index_state)?;
    }
    Ok(changed)
  }

  fn sim_file(seed: u64) -> SimFile {
    SimFile::new(Alignment::BYTE, Alignment::BYTE, seed).unwrap()
  }

  /// A fresh log shaped as [`Store::open`] makes one: the `SLSE` preamble under a fixed test seal,
  /// with the first record at `SEAL_PREAMBLE_BYTES`, so the lazy per-row bounds every read, forget
  /// and replacement applies hold as they do in production.
  fn sealed_sim_log(seed: u64) -> ChangesetLog<SimFile> {
    let seal = [0x5Au8; SEAL_BYTES];
    let file = sim_file(seed);
    file.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
    file.sync_data().unwrap();
    ChangesetLog::recover_sealed(file, to_u64(SEAL_PREAMBLE_BYTES), seal, |_, _| {}).unwrap()
  }

  fn sim_db_config() -> (Config, TrunkConfig) {
    (
      Config {
        page_size: MIN_PAGE,
        extent_pages: 32,
        max_extents: 256,
      },
      TrunkConfig {
        fanout: 8,
        leaf_entries: 1024,
      },
    )
  }

  fn create_sim_rows(seed: u64) -> ShardDb<SimFile> {
    let (config, trunk) = sim_db_config();
    ShardDb::create(sim_file(seed), config, 1 << 20, trunk).unwrap()
  }

  fn append_sim(log: &mut ChangesetLog<SimFile>, seq: u64, bytes: &[u8]) -> crate::log::Located {
    append_sim_with_grant(log, seq, 7, bytes)
  }

  fn append_sim_with_grant(
    log: &mut ChangesetLog<SimFile>,
    seq: u64,
    grant: u64,
    bytes: &[u8],
  ) -> crate::log::Located {
    let mut rec = log
      .begin(Header {
        tool: Tool::Git,
        repository: 1,
        sequence: seq,
        judged_over: seq.saturating_sub(1),
        grant,
        work: seq,
        time_ns: seq,
        sections: 1,
      })
      .unwrap();
    rec
      .section(SectionKind::Payload, u64::try_from(bytes.len()).unwrap())
      .unwrap();
    rec.piece(bytes).unwrap();
    rec.commit().unwrap()
  }

  /// Appends one payload section to `log`, indexes its `P` and multi-piece `B` rows into `rows`,
  /// and returns its `(offset, len)` section range.
  fn append_and_index(
    log: &mut ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    seq: u64,
    bytes: &[u8],
  ) -> (u64, u64) {
    let located = append_sim(log, seq, bytes);
    let sec = log.sections(&located).unwrap()[0];
    let seal = log.seal();
    let (mut value, mut buffer) = (Vec::new(), Vec::new());
    let known =
      verify_keyed_section_and_block_digests(log.file(), &seal, &sec, &mut buffer).unwrap();
    write_known_keyed_section(rows, &known, &mut value).unwrap();
    (sec.offset, sec.len)
  }

  /// Reads one piece (at most `PIECE_BYTES` from `offset`) via `read_verified_span_with`.
  fn read_sim_piece(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    metrics: &mut PieceMetrics,
    id: &[u8; blake3::OUT_LEN],
    place: (u64, u64),
    offset: u64,
  ) -> Result<Vec<u8>, StoreError> {
    let take = place
      .1
      .checked_sub(offset)
      .ok_or(StoreError::BadRow)?
      .min(to_u64(PIECE_BYTES));
    read_verified_span_with(log, rows, metrics, id, place, (offset, take))
  }

  fn read_sim_all_pieces(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    metrics: &mut PieceMetrics,
    payload: &[u8],
    place: (u64, u64),
    start_offset: u64,
  ) -> Result<(Vec<u8>, usize), StoreError> {
    let id = *blake3::hash(payload).as_bytes();
    let (mut out, mut offset, mut pieces) = (Vec::new(), start_offset, 0usize);
    while offset < place.1 {
      let chunk = read_sim_piece(log, rows, metrics, &id, place, offset)?;
      pieces += 1;
      offset += to_u64(chunk.len());
      out.extend_from_slice(&chunk);
    }
    Ok((out, pieces))
  }

  fn assert_corrupt_piece(res: Result<Vec<u8>, StoreError>, label: &str) {
    assert!(
      matches!(res, Err(StoreError::Log(LogError::Corrupt(_)))),
      "{label}: expected Corrupt, got {res:?}"
    );
  }

  fn assert_sim_flip_refused(
    seed: u64,
    payload_len: usize,
    flip_at: u64,
    start_offset: u64,
    first_call_refused: bool,
  ) {
    let bytes = pattern_bytes(payload_len, 31, 7);
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let place = append_and_index(&mut log, &mut rows, 1, &bytes);
    log
      .file()
      .inject(Fault::BitFlip {
        offset: place.0 + flip_at,
        bit: 4,
        stored: true,
      })
      .unwrap();
    let mut metrics = PieceMetrics::default();
    let id = *blake3::hash(&bytes).as_bytes();
    if first_call_refused {
      let first = read_sim_piece(&log, &mut rows, &mut metrics, &id, place, start_offset);
      assert_corrupt_piece(first, "first piece touching flipped block");
      assert_eq!(metrics.verifications, 0);
    } else {
      let walk = read_sim_all_pieces(&log, &mut rows, &mut metrics, &bytes, place, start_offset);
      assert!(matches!(walk, Err(StoreError::Log(LogError::Corrupt(_)))));
    }
  }

  /// Blocker 3 / Round-4 B-rows A5 (`SimFile` oracle): Do: run `read_verified_span_with` on
  /// (a) 1-piece control (verifying ZERO `B` rows are written for `<= PIECE_BYTES`), (b) suffix
  /// `offset = 1` on exact `PIECE_BYTES`, (c) 200,000-byte payload flipped at +5 and +150,000,
  /// and (d) healthy 131,089-byte 3-piece reads.
  /// Expect: small payloads write zero `B` rows; every read touching a flipped block refuses
  /// `LogError::Corrupt`; healthy 3-piece read hashes exact `131_089` bytes across 3 verified calls.
  #[test]
  fn sim_piece_verification_covers_one_piece_suffix_and_multipiece() {
    assert_sim_flip_refused(90, 1_000, 5, 0, true);
    assert_sim_flip_refused(91, PIECE_BYTES, 5, 1, true);
    assert_sim_flip_refused(92, 200_000, 5, 0, true);
    assert_sim_flip_refused(93, 200_000, 150_000, to_u64(2 * PIECE_BYTES), true);
    assert_sim_flip_refused(98, 200_000, 150_000, 0, false);

    // Small payload <= PIECE_BYTES writes zero B rows.
    let small = pattern_bytes(PIECE_BYTES, 19, 1);
    let mut rows = create_sim_rows(1094);
    let mut log = sealed_sim_log(94);
    let small_place = append_and_index(&mut log, &mut rows, 1, &small);
    let mut scratch = Vec::new();
    assert!(
      !rows
        .get(&block_key(small_place.0, 0), &mut scratch)
        .unwrap(),
      "single-piece payload <= PIECE_BYTES must not write B rows"
    );

    // Healthy 3-piece payload verifies in O(1) bytes per piece.
    let healthy = pattern_bytes(131_089, 17, 3);
    let place = append_and_index(&mut log, &mut rows, 2, &healthy);
    let mut metrics = PieceMetrics::default();
    let (got, pieces) =
      read_sim_all_pieces(&log, &mut rows, &mut metrics, &healthy, place, 0).unwrap();
    assert_eq!(
      (got, pieces, metrics.verifications, metrics.bytes_hashed),
      (healthy.clone(), 3, 3, 131_089)
    );
    let (again, pieces2) =
      read_sim_all_pieces(&log, &mut rows, &mut metrics, &healthy, place, 0).unwrap();
    assert_eq!(
      (again, pieces2, metrics.verifications, metrics.bytes_hashed),
      (healthy, 3, 6, 2 * 131_089)
    );
  }

  /// Suggestion 2 (`SimFile` oracle): Do: corrupt an already-indexed record's header in `SimFile`
  /// and run both `payloads::index_checkpoint` and `put_changeset_counted` replacement.
  /// Expect: neither silently swallows `LogError::Corrupt`; each logs and increments the skipped
  /// counter by 1.
  #[test]
  fn sim_corrupt_rows_in_index_checkpoint_and_put_changeset_are_counted() {
    let (config, trunk) = sim_db_config();
    let mut rows = ShardDb::create(sim_file(95), config, 1 << 20, trunk).unwrap();
    let mut log = sealed_sim_log(96);
    let seal = log.seal();
    let first = append_sim(&mut log, 1, b"first payload");
    let mut value = Vec::new();
    let mut skipped = 0u64;
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &first,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 0);

    // Corrupt first record's header so both `index_checkpoint` and replacement meet `LogError::Corrupt`.
    log
      .file()
      .inject(Fault::BitFlip {
        offset: first.offset + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let ckpt_skipped = payloads::index_checkpoint(
      &mut rows,
      log.file(),
      (log.end(), &seal),
      CHANGESET_ENTRY_BYTES,
    )
    .unwrap();
    assert_eq!(ckpt_skipped, 1);

    let replacement = append_sim(&mut log, 1, b"replacement payload");
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &replacement,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 1);
  }

  /// Rebuilds a fresh `ShardDb` from `log_file` alone and asserts byte-identical log + full replay.
  fn assert_sim_rebuild_from_sealed_log(
    log_file: SimFile,
    seal: [u8; SEAL_BYTES],
    expected: &[crate::log::Located],
    image_before: &[u8],
  ) -> SimFile {
    let (config, trunk) = sim_db_config();
    assert_eq!(
      inspect_log_file(&log_file).unwrap(),
      LogHead::Sealed(crate::log::Seal(seal))
    );
    let fresh_rows = ShardDb::create(sim_file(103), config, 1 << 20, trunk).unwrap();
    let rebuilt = prepare_sealed_log(log_file, seal, (fresh_rows, 0, config.page_size)).unwrap();
    let mut rebuilt_rows = rebuilt.rows;
    assert_eq!(
      (
        rebuilt.replay_from,
        read_seal_row(&mut rebuilt_rows).unwrap()
      ),
      (to_u64(SEAL_PREAMBLE_BYTES), Some(seal))
    );
    let mut found = Vec::new();
    let recovered = ChangesetLog::recover_sealed(
      rebuilt.log_file,
      rebuilt.replay_from,
      rebuilt.seal,
      |_, entry| found.push(*entry),
    )
    .unwrap();
    assert_eq!(
      (found.as_slice(), recovered.end()),
      (expected, expected.last().unwrap().end())
    );
    let log_file = recovered.into_file();
    assert_eq!(log_file.durable_image().unwrap(), image_before);
    log_file
  }

  /// Flips `P_FORMAT` bit 0 (offset 4) on `log_file`, verifies refusal without `rows`, verifies
  /// backup `SEAL_ROW` recovery repairs the 48-byte preamble durably on disk, and verifies a
  /// subsequent rebuild with fresh empty `rows` succeeds.
  fn assert_sim_damaged_preamble_fallback_and_repair(
    log_file: SimFile,
    saved_rows: ShardDb<SimFile>,
    seal: [u8; SEAL_BYTES],
    expected: &[crate::log::Located],
    image_before: &[u8],
  ) {
    let (config, trunk) = sim_db_config();
    log_file
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    assert_eq!(
      inspect_log_file(&log_file).unwrap(),
      LogHead::DamagedPreamble
    );
    let no_rows = prepare_damaged_preamble_log(sim_file(104), None);
    assert!(matches!(
      no_rows,
      Err(StoreError::Log(LogError::Corrupt(_)))
    ));

    let IntoFile::Finished {
      file: saved_rows_file,
      result,
    } = saved_rows.into_file()
    else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    let (backup_rows, applied) = ShardDb::open(saved_rows_file, config, 1 << 20, trunk).unwrap();
    let fallback =
      prepare_damaged_preamble_log(log_file, Some((backup_rows, applied, config.page_size)))
        .unwrap();
    assert!(fallback.repair_preamble);
    assert_eq!(
      inspect_log_file(&fallback.log_file).unwrap(),
      LogHead::DamagedPreamble,
      "preamble repair must wait until log replay succeeds"
    );
    let mut found = Vec::new();
    let recovered = ChangesetLog::recover_sealed(
      fallback.log_file,
      fallback.replay_from,
      fallback.seal,
      |_, entry| found.push(*entry),
    )
    .unwrap();
    super::super::write_seal_preamble(recovered.file(), &fallback.seal).unwrap();
    assert_eq!(
      (
        fallback.seal,
        fallback.replay_from,
        found.as_slice(),
        recovered.end(),
      ),
      (
        seal,
        to_u64(SEAL_PREAMBLE_BYTES),
        expected,
        expected.last().unwrap().end(),
      )
    );
    let repaired_log = recovered.into_file();
    repaired_log.crash(Crash::LoseAll).unwrap();
    assert_eq!(
      inspect_log_file(&repaired_log).unwrap(),
      LogHead::Sealed(crate::log::Seal(seal)),
      "repaired preamble must survive LoseAll crash and classify as Sealed"
    );
    assert_sim_rebuild_from_sealed_log(repaired_log, seal, expected, image_before);
  }

  /// Round-3 Blocker 2 / Round-4 B2+S1 (`SimFile` oracle): Do: initialize a store log via
  /// `prepare_empty_log`, land records, crash `LoseAll`, rebuild with a fresh `ShardDb`, then flip
  /// `P_FORMAT` bit 0, recover via backup `SEAL_ROW`, crash `LoseAll`, and rebuild again from
  /// scratch without `rows`.
  /// Expect: `P_FORMAT` bit-flip classifies as `DamagedPreamble`, recovery durably self-repairs
  /// the 48-byte preamble on disk, and subsequent deletion of `rows` rebuilds 100% cleanly.
  #[test]
  fn sim_seal_preamble_survives_crash_rebuilds_deleted_rows_and_falls_back_to_backup() {
    let (config, trunk) = sim_db_config();
    let fresh_rows = ShardDb::create(sim_file(101), config, 1 << 20, trunk).unwrap();
    let opened = prepare_empty_log(sim_file(102), (fresh_rows, 0, config.page_size)).unwrap();
    let seal = opened.seal;
    assert_ne!(seal, crate::log::UNSEALED);
    assert_eq!(
      (opened.replay_from, opened.seal_written_to_rows),
      (to_u64(SEAL_PREAMBLE_BYTES), true)
    );

    let mut rows = opened.rows;
    rows.checkpoint(opened.replay_from).unwrap();
    let mut log =
      ChangesetLog::recover_sealed(opened.log_file, opened.replay_from, seal, |_, _| {}).unwrap();
    let r1 = append_sim(&mut log, 1, b"first sealed changeset");
    let r2 = append_sim(&mut log, 2, b"second sealed changeset");
    let log_file = log.into_file();
    log_file.crash(Crash::LoseAll).unwrap();
    let log_image_before = log_file.durable_image().unwrap();

    let log_file = assert_sim_rebuild_from_sealed_log(log_file, seal, &[r1, r2], &log_image_before);
    assert_sim_damaged_preamble_fallback_and_repair(
      log_file,
      rows,
      seal,
      &[r1, r2],
      &log_image_before,
    );
  }

  /// Writes `bytes` into a fresh `SimFile`, asserts `inspect_log_file` refuses
  /// `UnsupportedFormat(expected_fmt)`, and verifies zero bytes changed.
  fn assert_sim_foreign_format_refused(seed: u64, bytes: &[u8], expected_fmt: u16) {
    let sim = sim_file(seed);
    sim.write_all_at(bytes, 0).unwrap();
    sim.sync_data().unwrap();
    let before = sim.durable_image().unwrap();
    assert!(matches!(
      inspect_log_file(&sim),
      Err(StoreError::Log(LogError::UnsupportedFormat(found))) if found == expected_fmt
    ));
    assert_eq!(sim.durable_image().unwrap(), before);
  }

  /// Verifies truncated `changesets` logs (`48 < applied` and `20 < 48`) are refused without
  /// mutating `log_file` in both `prepare_sealed_log` and `prepare_damaged_preamble_log`.
  fn assert_sim_truncated_logs_refused_without_mutation() {
    let (config, trunk) = sim_db_config();
    let seal = [0xCCu8; SEAL_BYTES];
    let preamble = encode_seal_preamble(&seal);

    // 48-byte valid preamble with applied = 256 -> refused without mutation.
    let sealed_trunc = sim_file(120);
    sealed_trunc.write_all_at(&preamble, 0).unwrap();
    sealed_trunc.sync_data().unwrap();
    let mut rows_a = ShardDb::create(sim_file(121), config, 1 << 20, trunk).unwrap();
    rows_a.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let err_a = prepare_sealed_log(sealed_trunc, seal, (rows_a, 256, config.page_size));
    assert!(matches!(err_a, Err(StoreError::Log(LogError::Corrupt(_)))));

    // 20-byte truncated preamble with backup SEAL_ROW -> refused before rewriting preamble.
    let short_trunc = sim_file(122);
    short_trunc.write_all_at(&preamble[..20], 0).unwrap();
    short_trunc.sync_data().unwrap();
    let mut rows_b = ShardDb::create(sim_file(123), config, 1 << 20, trunk).unwrap();
    rows_b.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let err_b = prepare_damaged_preamble_log(short_trunc, Some((rows_b, 256, config.page_size)));
    assert!(matches!(err_b, Err(StoreError::Log(LogError::Corrupt(_)))));
  }

  /// Round-3 Blocker 2 / Round-4 Item 4 (`SimFile` format-version, seal-mismatch, and truncation
  /// refusal oracle): Do: run `inspect_log_file` on legacy `FORMAT = 1` `SLCS` and checksummed
  /// future `FORMAT + 1` `SLSE`, run `prepare_sealed_log` with a mismatched `SEAL_ROW`, and test
  /// truncated logs (`48 < applied` and `20 < 48`).
  /// Expect: `UnsupportedFormat(1)`, `UnsupportedFormat(FORMAT + 1)`, and `Corrupt` on mismatch
  /// and truncation, with zero mutation.
  #[test]
  fn sim_inspect_log_refuses_foreign_formats_and_mismatched_seal_row() {
    let mut v1_head = [0u8; HEADER_BYTES];
    v1_head[..4].copy_from_slice(b"SLCS");
    v1_head[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert_sim_foreign_format_refused(105, &v1_head, 1);

    let v2_preamble = encode_future_preamble(2, &[0x22u8; SEAL_BYTES]);
    assert_sim_foreign_format_refused(104, &v2_preamble, 2);

    let v4_preamble = encode_future_preamble(FORMAT + 1, &[0x33u8; SEAL_BYTES]);
    assert_sim_foreign_format_refused(106, &v4_preamble, FORMAT + 1);

    let (config, trunk) = sim_db_config();
    let mut foreign_rows = ShardDb::create(sim_file(107), config, 1 << 20, trunk).unwrap();
    foreign_rows
      .put(&[super::super::SEAL_ROW], &[0xAAu8; SEAL_BYTES])
      .unwrap();
    let sealed_file = sim_file(108);
    sealed_file
      .write_all_at(&encode_seal_preamble(&[0xBBu8; SEAL_BYTES]), 0)
      .unwrap();
    sealed_file.sync_data().unwrap();
    let mismatch = prepare_sealed_log(
      sealed_file,
      [0xBBu8; SEAL_BYTES],
      (foreign_rows, 0, config.page_size),
    );
    assert!(matches!(
      mismatch,
      Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")))
    ));
    assert_sim_truncated_logs_refused_without_mutation();
  }

  /// Reads one verified piece and returns both its result and the exact `SimFile` read call delta.
  fn sim_read_counted(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    metrics: &mut PieceMetrics,
    id: &[u8; blake3::OUT_LEN],
    place: (u64, u64),
    offset: u64,
  ) -> (Result<Vec<u8>, StoreError>, u64) {
    let before = log.file().stats().unwrap().reads;
    let res = read_sim_piece(log, rows, metrics, id, place, offset);
    let delta = log.file().stats().unwrap().reads - before;
    (res, delta)
  }

  /// Round-4 A5 (`SimFile` oracle): Do: read piece 0 of a 3-piece landed payload cleanly, then
  /// flip 1 stored bit on disk in block 1, delete a `B` row, corrupt a `B` row, and also read a
  /// coalesced multi-block span via `read_verified_span_with` before and after a bit-flip.
  /// Expect: every flipped block, missing `B` row, or tampered `B` row refuses `LogError::Corrupt`
  /// immediately, and a clean coalesced span spanning blocks 0..=2 reads in ONE `SimFile` read.
  #[test]
  fn sim_a5_bitflip_and_missing_block_digest_caught_immediately() {
    let payload = pattern_bytes(131_089, 23, 5);
    let id = *blake3::hash(&payload).as_bytes();
    let mut rows = create_sim_rows(1110);
    let mut log = sealed_sim_log(110);
    let place = append_and_index(&mut log, &mut rows, 1, &payload);
    let mut metrics = PieceMetrics::default();

    // Clean coalesced span across all 3 blocks takes exactly 1 disk read call.
    let reads_before = log.file().stats().unwrap().reads;
    let span =
      read_verified_span_with(&log, &mut rows, &mut metrics, &id, place, (100, 130_900)).unwrap();
    assert_eq!(span, payload[100..131_000]);
    assert_eq!(log.file().stats().unwrap().reads - reads_before, 1);
    assert_eq!(metrics.verifications, 1);

    // Missing B row refuses Corrupt("a payload's block digest").
    rows.delete(&block_key(place.0, 1)).unwrap();
    let missing = read_sim_piece(
      &log,
      &mut rows,
      &mut metrics,
      &id,
      place,
      to_u64(PIECE_BYTES),
    );
    assert!(matches!(
      missing,
      Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest"
      )))
    ));

    // Restore block 1's B row, then flip 1 bit in block 1 on disk -> refuses Corrupt.
    let seal = log.seal();
    let tag1 = keyed_block_tag(
      &seal,
      place.0,
      place.1,
      1,
      &payload[PIECE_BYTES..2 * PIECE_BYTES],
    );
    rows.put(&block_key(place.0, 1), &tag1).unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: place.0 + to_u64(PIECE_BYTES) + 17,
        bit: 2,
        stored: true,
      })
      .unwrap();
    assert_corrupt_piece(
      read_sim_piece(
        &log,
        &mut rows,
        &mut metrics,
        &id,
        place,
        to_u64(PIECE_BYTES),
      ),
      "A5 flipped block 1 piece read",
    );
    assert_corrupt_piece(
      read_verified_span_with(&log, &mut rows, &mut metrics, &id, place, (100, 130_900)),
      "A5 flipped block 1 coalesced span read",
    );
    assert_eq!(metrics.verifications, 1);
  }

  /// Asserts one aligned `SimFile` piece read takes exactly 1 read call and hashes `<= PIECE_BYTES`.
  fn assert_sim_one_o1_piece(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    metrics: &mut PieceMetrics,
    (id, place, expected): ([u8; blake3::OUT_LEN], (u64, u64), &[u8]),
    off: u64,
  ) {
    let cap = to_u64(PIECE_BYTES);
    let hashed_before = metrics.bytes_hashed;
    let (res, reads) = sim_read_counted(log, rows, metrics, &id, place, off);
    let hashed_delta = metrics.bytes_hashed - hashed_before;
    let start = usize::try_from(off).unwrap();
    let end = (start + PIECE_BYTES).min(expected.len());
    assert_eq!((res.unwrap().as_slice(), reads), (&expected[start..end], 1));
    assert!(hashed_delta <= cap);
  }

  /// Proves O(1) reads (1 read per piece) and O(1) bytes hashed (`<= 2 * PIECE_BYTES` per call)
  /// on oversized and interleaved payloads, plus unaligned boundary reads.
  fn assert_sim_o1_interleaved_and_unaligned_reads() {
    let payload_a = pattern_bytes(8 * PIECE_BYTES + 19, 11, 1);
    let payload_b = pattern_bytes(8 * PIECE_BYTES + 73, 17, 2);
    let (id_a, id_b) = (
      *blake3::hash(&payload_a).as_bytes(),
      *blake3::hash(&payload_b).as_bytes(),
    );
    let mut rows = create_sim_rows(1114);
    let mut log = sealed_sim_log(114);
    let place_a = append_and_index(&mut log, &mut rows, 1, &payload_a);
    let place_b = append_and_index(&mut log, &mut rows, 2, &payload_b);
    let mut metrics = PieceMetrics::default();
    let cap = to_u64(PIECE_BYTES);

    for block in 0..9u64 {
      let off = block * cap;
      assert_sim_one_o1_piece(
        &log,
        &mut rows,
        &mut metrics,
        (id_a, place_a, &payload_a),
        off,
      );
      assert_sim_one_o1_piece(
        &log,
        &mut rows,
        &mut metrics,
        (id_b, place_b, &payload_b),
        off,
      );
    }

    // Unaligned read spanning blocks 0 and 1: 1 disk read, <= 2 * PIECE_BYTES hashed.
    let unaligned = PIECE_BYTES - 16;
    let hashed_before = metrics.bytes_hashed;
    let (span, reads) = sim_read_counted(
      &log,
      &mut rows,
      &mut metrics,
      &id_a,
      place_a,
      to_u64(unaligned),
    );
    assert_eq!(
      (
        span.unwrap().as_slice(),
        reads,
        metrics.bytes_hashed - hashed_before
      ),
      (&payload_a[unaligned..unaligned + PIECE_BYTES], 1, 2 * cap)
    );
  }

  /// Proves `payloads::forget` deletes `B` rows of the forgotten multi-piece occurrence while
  /// keeping a duplicate occurrence's `B` rows intact so reads continue verifying after promotion.
  fn assert_sim_forget_cleans_block_digests_and_keeps_duplicate() {
    let dup = pattern_bytes(3 * PIECE_BYTES + 17, 41, 9);
    let id = *blake3::hash(&dup).as_bytes();
    let mut rows = create_sim_rows(1115);
    let mut log = sealed_sim_log(115);
    let first = append_and_index(&mut log, &mut rows, 1, &dup);
    let second = append_and_index(&mut log, &mut rows, 2, &dup);

    let mut scratch = Vec::new();
    let seal = log.seal();
    assert!(rows.get(&block_key(first.0, 0), &mut scratch).unwrap());
    assert!(rows.get(&block_key(second.0, 0), &mut scratch).unwrap());
    payloads::forget_in_log(
      &mut rows,
      (log.file(), log.end(), &seal),
      &id,
      (first.0, first.1),
      &mut scratch,
    )
    .unwrap();

    for blk in 0..4u64 {
      assert!(
        !rows.get(&block_key(first.0, blk), &mut scratch).unwrap(),
        "forgotten occurrence block {blk} must be deleted"
      );
      assert!(
        rows.get(&block_key(second.0, blk), &mut scratch).unwrap(),
        "surviving duplicate block {blk} must stay intact"
      );
    }
    let mut metrics = PieceMetrics::default();
    let (got, _) = read_sim_all_pieces(&log, &mut rows, &mut metrics, &dup, second, 0).unwrap();
    assert_eq!(got, dup);
  }

  /// Proves `validate_sizing_bounds` accepts valid sizing bounds and rejects zero/undersized
  /// `memory`, `extent_bytes`, `fanout`, and `disk` values with `StoreError::Sizing`.
  fn assert_sim_sizing_bounds() {
    let valid = Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    };
    assert!(validate_sizing_bounds(valid, MIN_PAGE).is_ok());
    let invalid_cases = [
      ("memory=0", Sizing { memory: 0, ..valid }),
      (
        "extent_bytes=0",
        Sizing {
          extent_bytes: 0,
          ..valid
        },
      ),
      (
        "extent_bytes=1",
        Sizing {
          extent_bytes: 1,
          ..valid
        },
      ),
      (
        "extent_bytes=MIN_PAGE",
        Sizing {
          extent_bytes: to_u64(MIN_PAGE),
          ..valid
        },
      ),
      ("fanout=1", Sizing { fanout: 1, ..valid }),
      (
        "disk=2*extent_bytes",
        Sizing {
          disk: 2 * valid.extent_bytes,
          ..valid
        },
      ),
      (
        "disk=3*extent_bytes",
        Sizing {
          disk: 3 * valid.extent_bytes,
          ..valid
        },
      ),
      (
        "disk=4*extent_bytes",
        Sizing {
          disk: 4 * valid.extent_bytes,
          ..valid
        },
      ),
    ];
    for (label, sizing) in invalid_cases {
      assert!(
        matches!(
          validate_sizing_bounds(sizing, MIN_PAGE),
          Err(StoreError::Sizing(_))
        ),
        "invalid sizing {label} must return Err(StoreError::Sizing(_))"
      );
    }
    assert!(
      validate_sizing_bounds(
        Sizing {
          disk: 5 * valid.extent_bytes,
          ..valid
        },
        MIN_PAGE,
      )
      .is_ok()
    );
  }

  /// Proves `ChangesetLog::recover_sealed` resyncs records carrying another
  /// directory's grant id after a mid-file header bit-flip.
  fn assert_sim_grantless_resync() {
    let seal = [0x77u8; SEAL_BYTES];
    let sim = sim_file(116);
    sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
    sim.sync_data().unwrap();
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
    let r1 = append_sim_with_grant(&mut log, 1, 999, b"old dir record 1");
    let r2 = append_sim_with_grant(&mut log, 2, 999, b"old dir record 2");
    let r3 = append_sim_with_grant(&mut log, 3, 999, b"old dir record 3");
    let sim = log.into_file();
    sim
      .inject(Fault::BitFlip {
        offset: r1.offset + 12,
        bit: 1,
        stored: true,
      })
      .unwrap();
    let mut found = Vec::new();
    let recovered =
      ChangesetLog::recover_sealed(sim, start, seal, |_, entry| found.push(*entry)).unwrap();
    assert_eq!((found, recovered.end()), (vec![r2, r3], r3.end()));
  }

  /// Proves `payloads::index_checkpoint` rebuilds multi-piece `B` rows when a checkpoint carries
  /// `[CONTENTS]` without `[BLOCK_DIGESTS]` so subsequent `read_verified_span_with` calls succeed.
  fn assert_sim_index_checkpoint_rebuilds_missing_block_digests() {
    let mut rows = create_sim_rows(1117);
    let mut log = sealed_sim_log(117);
    let seal = log.seal();
    let multi = pattern_bytes(3 * PIECE_BYTES + 11, 19, 4);
    let located = append_sim(&mut log, 1, &multi);
    let sec = log.sections(&located).unwrap()[0];
    let mut value = Vec::new();
    let mut skipped = 0u64;
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &located,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    // Simulate an older checkpoint that had the `[CONTENTS]` marker but no `B` rows / `[BLOCK_DIGESTS]`.
    rows.put(&[super::super::CONTENTS], &[]).unwrap();
    rows.checkpoint(log.end()).unwrap();
    assert!(!rows.get(&block_key(sec.offset, 0), &mut value).unwrap());

    let ckpt_skipped = payloads::index_checkpoint(
      &mut rows,
      log.file(),
      (log.end(), &seal),
      CHANGESET_ENTRY_BYTES,
    )
    .unwrap();
    assert_eq!(ckpt_skipped, 0);
    let mut metrics = PieceMetrics::default();
    let (got, _) = read_sim_all_pieces(
      &log,
      &mut rows,
      &mut metrics,
      &multi,
      (sec.offset, sec.len),
      0,
    )
    .unwrap();
    assert_eq!((got, metrics.verifications), (multi, 4));
  }

  /// Round-4 (`B`-row O(1) work, `forget` cleanup, `validate_sizing_bounds`, `index_checkpoint`
  /// `B`-row rebuild, and `expected_grant: None` resync `SimFile` oracle): Do: (1) interleave
  /// aligned and unaligned reads across two 512 KiB payloads, (2) forget one of two duplicate
  /// multi-piece occurrences and verify `B`-row cleanup and survivor reads, (3) validate sizing
  /// bounds and resync after directory copy, and (4) rebuild missing `B` rows via
  /// `payloads::index_checkpoint`.
  /// Expect: 1 disk read and `<= 2 * PIECE_BYTES` hashed per call (zero cache cliff), clean `B`-row
  /// deletion without disturbing duplicates, sizing rejection before file creation, full trailing
  /// recovery with `expected_grant: None`, and automatic `B`-row backfill on older checkpoints.
  #[test]
  fn sim_b_rows_o1_work_oversized_interleaved_and_forget_cleanup() {
    assert_sim_o1_interleaved_and_unaligned_reads();
    assert_sim_forget_cleans_block_digests_and_keeps_duplicate();
    assert_sim_sizing_bounds();
    assert_sim_grantless_resync();
    assert_sim_index_checkpoint_rebuilds_missing_block_digests();
  }

  /// Builds a sealed `SimFile` log with `count` records and a matching checkpointed `ShardDb`.
  fn build_sealed_sim_store(
    seed: u64,
    seal: [u8; SEAL_BYTES],
    payloads_in: &[&[u8]],
  ) -> (SimFile, SimFile, u64, Vec<crate::log::Located>) {
    let (config, trunk) = sim_db_config();
    let log_file = sim_file(seed);
    log_file
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_file.sync_data().unwrap();
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let mut rows = ShardDb::create(sim_file(seed + 50), config, 1 << 20, trunk).unwrap();
    rows.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let mut log = ChangesetLog::recover_sealed(log_file, start, seal, |_, _| {}).unwrap();
    let mut value = Vec::new();
    let mut skipped = 0u64;
    let mut records = Vec::new();
    for (idx, body) in payloads_in.iter().enumerate() {
      let located = append_sim(&mut log, to_u64(idx + 1), body);
      put_changeset_counted(
        &mut rows,
        log.file(),
        (log.end(), &seal, MIN_PAGE),
        &located,
        &mut value,
        &mut skipped,
      )
      .unwrap();
      records.push(located);
    }
    if let Some(last) = records.last() {
      let anchor = super::super::encode_anchor(crate::log::LogAnchor::from_located(last));
      rows.put(&[super::super::ANCHOR_ROW], &anchor).unwrap();
    }
    let applied = log.end();
    rows.checkpoint(applied).unwrap();
    let IntoFile::Finished {
      file: rows_file,
      result,
    } = rows.into_file()
    else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    (log.into_file(), rows_file, applied, records)
  }

  /// Round-5 Blocker 2 (`SimFile` oracle): Do: pair Store B's log (1-bit flipped preamble) with
  /// Store A's `rows` (different `S`-row seal), call `prepare_damaged_preamble_log`, then pair
  /// Store B's log back with Store B's `rows` (including when record 0 at offset 48 is also
  /// damaged while record 1 is intact).
  /// Expect: mismatched `rows` refuses `Corrupt("a store seal preamble")` leaving BOTH `changesets`
  /// and `rows` byte-identical; pairing Store B back with Store B's `rows` succeeds and recovers.
  #[test]
  fn sim_damaged_preamble_refuses_mismatched_rows_without_mutation() {
    let (config, trunk) = sim_db_config();
    let seal_a = [0x11u8; SEAL_BYTES];
    let seal_b = [0x22u8; SEAL_BYTES];
    let (_log_a, rows_a_file, applied_a, _) =
      build_sealed_sim_store(200, seal_a, &[b"store A record 1"]);
    let (log_b, rows_b_file, applied_b, recs_b) =
      build_sealed_sim_store(201, seal_b, &[b"store B record 1", b"store B record 2"]);
    log_b
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let log_b_before = log_b.durable_image().unwrap();
    let rows_a_before = rows_a_file.durable_image().unwrap();

    let (rows_a, _) = ShardDb::open(rows_a_file, config, 1 << 20, trunk).unwrap();
    let mismatched =
      prepare_damaged_preamble_log(log_b, Some((rows_a, applied_a, config.page_size)));
    assert!(matches!(
      mismatched,
      Err(StoreError::Log(LogError::Corrupt("a store seal preamble")))
    ));

    // Reopen Store B's untouched log copy from bytes before mismatch and verify byte identity.
    let log_b_after = sim_file(202);
    log_b_after.write_all_at(&log_b_before, 0).unwrap();
    log_b_after.sync_data().unwrap();
    let (rows_b, _) = ShardDb::open(rows_b_file, config, 1 << 20, trunk).unwrap();
    let repaired =
      prepare_damaged_preamble_log(log_b_after, Some((rows_b, applied_b, config.page_size)))
        .unwrap();
    assert_eq!(repaired.seal, seal_b);
    let mut found = Vec::new();
    let recovered = ChangesetLog::recover_sealed(
      repaired.log_file,
      to_u64(SEAL_PREAMBLE_BYTES),
      seal_b,
      |_, entry| found.push(*entry),
    )
    .unwrap();
    assert_eq!((found, recovered.end()), (recs_b, applied_b));
    assert!(!rows_a_before.is_empty());
  }

  /// Verifies one `S_LEN` bit flip (`bit`) returns `LogError::Corrupt` from `sections_in`,
  /// skips corrupt repo 1 during `index_checkpoint` while indexing repo 2, and skips corrupt
  /// replaced row during `put_changeset_counted`.
  fn assert_sim_s_len_bitflip_isolated(seed: u64, bit: u8) {
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let seal = log.seal();
    let r1_body = pattern_bytes(128, 7, 1);
    let r2_body = pattern_bytes(256, 11, 3);
    let r1 = append_sim(&mut log, 1, &r1_body);
    let mut rec2 = log
      .begin(Header {
        tool: Tool::Mercurial,
        repository: 2,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 2,
        time_ns: 2,
        sections: 1,
      })
      .unwrap();
    rec2
      .section(SectionKind::Payload, to_u64(r2_body.len()))
      .unwrap();
    rec2.piece(&r2_body).unwrap();
    let r2 = rec2.commit().unwrap();
    let mut value = Vec::new();
    let mut skipped = 0u64;
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    rows.checkpoint(log.end()).unwrap();

    let s_len_off = r1.offset + to_u64(HEADER_BYTES + 4) + u64::from(bit / 8);
    log
      .file()
      .inject(Fault::BitFlip {
        offset: s_len_off,
        bit: bit % 8,
        stored: true,
      })
      .unwrap();
    assert!(
      matches!(log.sections(&r1), Err(LogError::Corrupt(_))),
      "bit {bit} in S_LEN must refuse Corrupt, got {:?}",
      log.sections(&r1)
    );

    let ckpt_skipped = payloads::index_checkpoint(
      &mut rows,
      log.file(),
      (log.end(), &seal),
      CHANGESET_ENTRY_BYTES,
    )
    .unwrap();
    let r2_id = *blake3::hash(&r2_body).as_bytes();
    let r2_present = rows
      .get(&super::super::content_key(&r2_id), &mut value)
      .unwrap();
    let r1_new = append_sim(&mut log, 1, b"replacement after S_LEN flip");
    let mut replace_skipped = 0u64;
    let applied = put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1_new,
      &mut value,
      &mut replace_skipped,
    )
    .unwrap();
    assert_eq!(
      (ckpt_skipped, r2_present, applied, replace_skipped),
      (1, true, true, 1),
      "bit {bit}"
    );
  }

  /// Round-5 Blocker 4 (`SimFile` oracle): Do: flip a high bit of `S_LEN` in repo 1's section head
  /// (so `offset + len` exceeds `file.len()` and record end) and also test a shortened `S_LEN`
  /// (`at < sections_end`), then run (a) `payloads::index_checkpoint` with healthy sibling repo 2
  /// and (b) `put_changeset_counted` replacement on repo 1.
  /// Expect: `sections_in` returns `LogError::Corrupt` (never `Disk(ShortRead)` or `TooLarge`);
  /// `index_checkpoint` skips repo 1 (`skipped == 1`) and indexes repo 2 cleanly;
  /// `put_changeset_counted` skips corrupt replaced row (`skipped == 1`) and installs the new row.
  #[test]
  fn sim_sections_in_s_len_bitflip_returns_corrupt_and_isolates_siblings() {
    assert_sim_s_len_bitflip_isolated(210, 30);
    assert_sim_s_len_bitflip_isolated(211, 2);
  }

  /// Round-5 Suggestion 1 (`SimFile` oracle): Do: land a 3-piece payload for repo 1 and a healthy
  /// payload for repo 2, simulate an older checkpoint lacking `[BLOCK_DIGESTS]`, flip 1 bit in
  /// block 2 (the last block) of repo 1's payload, and run `payloads::index_checkpoint`.
  /// Expect: `index_checkpoint` skips repo 1 (`skipped == 1`), writes ZERO `B` or `P` rows for
  /// repo 1 (neither blocks 0..2 nor forged identity), and still indexes healthy repo 2.
  #[test]
  fn sim_index_checkpoint_refuses_corrupt_payload_without_minting_p_or_b_rows() {
    let mut rows = create_sim_rows(1220);
    let mut log = sealed_sim_log(220);
    let seal = log.seal();
    let big = pattern_bytes(3 * PIECE_BYTES + 33, 29, 5);
    let healthy = pattern_bytes(2 * PIECE_BYTES + 19, 37, 2);
    let r1 = append_sim(&mut log, 1, &big);
    let r1_sec = log.sections(&r1).unwrap()[0];
    let mut rec2 = log
      .begin(Header {
        tool: Tool::Mercurial,
        repository: 2,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 2,
        time_ns: 2,
        sections: 1,
      })
      .unwrap();
    rec2
      .section(SectionKind::Payload, to_u64(healthy.len()))
      .unwrap();
    rec2.piece(&healthy).unwrap();
    let r2 = rec2.commit().unwrap();
    let r2_sec = log.sections(&r2).unwrap()[0];
    let mut value = Vec::new();
    let mut skipped = 0u64;
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    rows.put(&[super::super::CONTENTS], &[]).unwrap();
    rows.checkpoint(log.end()).unwrap();

    // Flip 1 bit in block 2 (the final block) of repo 1's 3-piece payload.
    log
      .file()
      .inject(Fault::BitFlip {
        offset: r1_sec.offset + to_u64(2 * PIECE_BYTES + 17),
        bit: 5,
        stored: true,
      })
      .unwrap();

    let ckpt_skipped = payloads::index_checkpoint(
      &mut rows,
      log.file(),
      (log.end(), &seal),
      CHANGESET_ENTRY_BYTES,
    )
    .unwrap();
    let any_b = (0..4u64).any(|blk| {
      rows
        .get(&block_key(r1_sec.offset, blk), &mut value)
        .unwrap()
    });
    let orig_id = *blake3::hash(&big).as_bytes();
    let mut flipped_bytes = big.clone();
    flipped_bytes[2 * PIECE_BYTES + 17] ^= 1u8 << 5;
    let forged_id = *blake3::hash(&flipped_bytes).as_bytes();
    let orig_p = rows
      .get(&super::super::content_key(&orig_id), &mut value)
      .unwrap();
    let forged_p = rows
      .get(&super::super::content_key(&forged_id), &mut value)
      .unwrap();
    let mut metrics = PieceMetrics::default();
    let (got, _) = read_sim_all_pieces(
      &log,
      &mut rows,
      &mut metrics,
      &healthy,
      (r2_sec.offset, r2_sec.len),
      0,
    )
    .unwrap();
    assert_eq!(
      (ckpt_skipped, any_b, orig_p, forged_p, got),
      (1, false, false, false, healthy)
    );
  }

  /// Verifies empty-log (`file_len == SEAL_PREAMBLE_BYTES`) preamble repair rules: allowed only
  /// when `applied == SEAL_PREAMBLE_BYTES` and `rows` has zero `C` rows.
  fn assert_sim_damaged_preamble_empty_log_rules() {
    let (config, trunk) = sim_db_config();
    let seal = [0x44u8; SEAL_BYTES];
    let preamble = encode_seal_preamble(&seal);
    let make_damaged = |seed: u64| {
      let f = sim_file(seed);
      f.write_all_at(&preamble, 0).unwrap();
      f.sync_data().unwrap();
      f.inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
      f
    };

    // Valid empty log: applied == 48, 0 C rows -> allowed and repaired.
    let mut ok_rows = ShardDb::create(sim_file(230), config, 1 << 20, trunk).unwrap();
    ok_rows.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let repaired = prepare_damaged_preamble_log(
      make_damaged(231),
      Some((ok_rows, to_u64(SEAL_PREAMBLE_BYTES), config.page_size)),
    );
    assert!(repaired.is_ok());

    // Empty log with applied == 0 -> refused.
    let mut zero_rows = ShardDb::create(sim_file(232), config, 1 << 20, trunk).unwrap();
    zero_rows.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let refused_zero =
      prepare_damaged_preamble_log(make_damaged(233), Some((zero_rows, 0, config.page_size)));
    assert!(matches!(
      refused_zero,
      Err(StoreError::Log(LogError::Corrupt("a store seal preamble")))
    ));

    // Empty log with a C row in rows -> refused.
    let mut with_c = ShardDb::create(sim_file(234), config, 1 << 20, trunk).unwrap();
    with_c.put(&[super::super::SEAL_ROW], &seal).unwrap();
    with_c
      .put(
        &super::super::changeset_key(1, 1),
        &[0u8; super::super::VALUE_BYTES],
      )
      .unwrap();
    let refused_c = prepare_damaged_preamble_log(
      make_damaged(235),
      Some((with_c, to_u64(SEAL_PREAMBLE_BYTES), config.page_size)),
    );
    assert!(matches!(
      refused_c,
      Err(StoreError::Log(LogError::Corrupt("a store seal preamble")))
    ));
  }

  /// Verifies preamble repair succeeds when BOTH the preamble AND record 0 at offset 48 are
  /// damaged while record 1 is intact (via `C` row hint and via `resync_from` when uncheckpointed).
  fn assert_sim_damaged_preamble_recovers_past_damaged_record_zero() {
    let (config, trunk) = sim_db_config();
    let seal = [0x55u8; SEAL_BYTES];
    for (seed, checkpoint_rows) in [(240u64, true), (242, false)] {
      let (log_file, rows_file, applied, recs) =
        build_sealed_sim_store(seed, seal, &[b"record 0 damaged", b"record 1 intact"]);
      log_file
        .inject(Fault::BitFlip {
          offset: 4,
          bit: 0,
          stored: true,
        })
        .unwrap();
      log_file
        .inject(Fault::BitFlip {
          offset: recs[0].offset + 12,
          bit: 2,
          stored: true,
        })
        .unwrap();
      let (rows, use_applied) = if checkpoint_rows {
        let (rows, _) = ShardDb::open(rows_file, config, 1 << 20, trunk).unwrap();
        (rows, applied)
      } else {
        let mut fresh = ShardDb::create(sim_file(seed + 90), config, 1 << 20, trunk).unwrap();
        fresh.put(&[super::super::SEAL_ROW], &seal).unwrap();
        (fresh, to_u64(SEAL_PREAMBLE_BYTES))
      };
      let repaired =
        prepare_damaged_preamble_log(log_file, Some((rows, use_applied, config.page_size)))
          .unwrap();
      assert_eq!(repaired.seal, seal, "checkpoint_rows={checkpoint_rows}");
    }
  }

  /// Round-5 Blocker 2 edge cases (`SimFile` oracle): Do: exercise empty-log preamble repair rules
  /// and simultaneous preamble + record-0 damage with intact trailing record 1.
  /// Expect: empty-log repairs only with `applied == 48` and zero `C` rows; damaged preamble +
  /// damaged record 0 still verifies record 1 and repairs cleanly.
  #[test]
  fn sim_damaged_preamble_empty_log_and_damaged_record_zero_cases() {
    assert_sim_damaged_preamble_empty_log_rules();
    assert_sim_damaged_preamble_recovers_past_damaged_record_zero();
  }

  /// Feeds `bytes` in `PIECE_BYTES` pieces into `section.crc_verifier()` and returns its result.
  fn verify_multipiece_crc(section: &crate::log::Section, bytes: &[u8]) -> Result<(), LogError> {
    let mut crc = section.crc_verifier();
    for piece in bytes.chunks(PIECE_BYTES) {
      crc.update(piece);
    }
    crc.finish()
  }

  /// Round-5 Blocker 3 (`SimFile` oracle): Do: append an inline (`<= 64 KiB`) `SectionKind::Record`,
  /// a multi-piece (`> 64 KiB`) `SectionKind::Record`, and a `SectionKind::Texts`, then flip 1 bit
  /// in each and check `Section::verify_bytes`, streaming `Section::crc_verifier`, and
  /// `section_texts`.
  /// Expect: clean reads pass CRC verification; every 1-bit flip refuses `LogError::Corrupt`.
  #[test]
  fn sim_section_crc_catches_inline_multipiece_and_texts_bitflips() {
    let mut log = sealed_sim_log(250);
    let inline_rec = b"clean-audit-msg";
    let multi_rec = pattern_bytes(2 * PIECE_BYTES + 91, 17, 3);
    let texts_bytes = texts::encode(&[TextEntry {
      path: b"src/lib.rs".to_vec(),
      tool_id: vec![1, 2, 3],
      text: [0xAB; 32],
      len: 10,
      base: None,
      place: Place {
        payload: [0xCD; 32],
        offset: 0,
        len: 10,
      },
      form: texts::Form::Raw,
    }]);
    let mut rec = log
      .begin(Header {
        tool: Tool::Subversion,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 1,
        time_ns: 1,
        sections: 3,
      })
      .unwrap();
    rec
      .section(SectionKind::Record, to_u64(inline_rec.len()))
      .unwrap();
    rec.piece(inline_rec).unwrap();
    rec
      .section(SectionKind::Record, to_u64(multi_rec.len()))
      .unwrap();
    rec.piece(&multi_rec).unwrap();
    rec
      .section(SectionKind::Texts, to_u64(texts_bytes.len()))
      .unwrap();
    rec.piece(&texts_bytes).unwrap();
    let located = rec.commit().unwrap();
    let sections = log.sections(&located).unwrap();

    let mut buf = Vec::new();
    assert_eq!(
      (
        sections[0].verify_bytes(inline_rec).is_ok(),
        verify_multipiece_crc(&sections[1], &multi_rec).is_ok(),
        section_texts(log.file(), &sections[2], &mut buf)
          .unwrap()
          .len(),
      ),
      (true, true, 1)
    );

    let mut bad_inline = inline_rec.to_vec();
    bad_inline[6] ^= 1u8 << 1;
    let mut bad_multi = multi_rec.clone();
    bad_multi[2 * PIECE_BYTES + 10] ^= 1u8 << 3;
    log
      .file()
      .inject(Fault::BitFlip {
        offset: sections[2].offset + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();
    assert!(matches!(
      (
        sections[0].verify_bytes(&bad_inline),
        verify_multipiece_crc(&sections[1], &bad_multi),
        section_texts(log.file(), &sections[2], &mut buf),
      ),
      (
        Err(LogError::Corrupt("a section's bytes")),
        Err(LogError::Corrupt("a section's bytes")),
        Err(StoreError::Log(LogError::Corrupt("a section's bytes"))),
      )
    ));
  }

  /// Forgets a unique damaged multi-piece payload and asserts zero `P` or `B` rows remain.
  fn assert_sim_forget_unique_damaged_payload() {
    let unique = pattern_bytes(3 * PIECE_BYTES + 17, 19, 1);
    let unique_id = *blake3::hash(&unique).as_bytes();
    let mut rows = create_sim_rows(1260);
    let mut log = sealed_sim_log(260);
    let seal = log.seal();
    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let u_loc = append_sim(&mut log, 1, &unique);
    let u_sec = log.sections(&u_loc).unwrap()[0];
    let u_known =
      verify_keyed_section_and_block_digests(log.file(), &seal, &u_sec, &mut buf).unwrap();
    write_known_keyed_section(&mut rows, &u_known, &mut value).unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: u_sec.offset + 77,
        bit: 2,
        stored: true,
      })
      .unwrap();
    let mut deleted = Vec::new();
    let (removed, corrupt) = forget_payload_section(
      &mut rows,
      (log.file(), log.end(), &seal),
      &u_sec,
      MIN_PAGE,
      (&mut value, &mut buf),
      &mut deleted,
    )
    .unwrap();
    assert_eq!(deleted, vec![unique_id]);
    let p_present = rows
      .get(&super::super::content_key(&unique_id), &mut value)
      .unwrap();
    let any_b = (0..4u64).any(|blk| rows.get(&block_key(u_sec.offset, blk), &mut value).unwrap());
    assert_eq!(
      (removed, corrupt, p_present, any_b),
      (1, true, false, false)
    );
  }

  /// Forgets the primary copy of a duplicated multi-piece payload after a 1-bit flip and asserts
  /// its `B` rows vanish while the healthy duplicate is promoted to primary `P` and reads intact.
  fn assert_sim_forget_duplicate_damaged_payload() {
    let dup = pattern_bytes(3 * PIECE_BYTES + 41, 29, 2);
    let dup_id = *blake3::hash(&dup).as_bytes();
    let mut rows = create_sim_rows(1261);
    let mut log = sealed_sim_log(261);
    let seal = log.seal();
    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let d1_loc = append_sim(&mut log, 1, &dup);
    let d1_sec = log.sections(&d1_loc).unwrap()[0];
    let d1_known =
      verify_keyed_section_and_block_digests(log.file(), &seal, &d1_sec, &mut buf).unwrap();
    write_known_keyed_section(&mut rows, &d1_known, &mut value).unwrap();
    let d2_loc = append_sim(&mut log, 2, &dup);
    let d2_sec = log.sections(&d2_loc).unwrap()[0];
    let d2_known =
      verify_keyed_section_and_block_digests(log.file(), &seal, &d2_sec, &mut buf).unwrap();
    write_known_keyed_section(&mut rows, &d2_known, &mut value).unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: d1_sec.offset + 99,
        bit: 2,
        stored: true,
      })
      .unwrap();
    let mut deleted = Vec::new();
    let (removed, corrupt) = forget_payload_section(
      &mut rows,
      (log.file(), log.end(), &seal),
      &d1_sec,
      MIN_PAGE,
      (&mut value, &mut buf),
      &mut deleted,
    )
    .unwrap();
    assert!(deleted.is_empty());
    let any_d1_b = (0..4u64).any(|blk| {
      rows
        .get(&block_key(d1_sec.offset, blk), &mut value)
        .unwrap()
    });
    let all_d2_b = (0..4u64).all(|blk| {
      rows
        .get(&block_key(d2_sec.offset, blk), &mut value)
        .unwrap()
    });
    let p_present = rows
      .get(&super::super::content_key(&dup_id), &mut value)
      .unwrap();
    let promoted = super::super::decode_content(&value);
    let mut metrics = PieceMetrics::default();
    let (got, _) = read_sim_all_pieces(
      &log,
      &mut rows,
      &mut metrics,
      &dup,
      (d2_sec.offset, d2_sec.len),
      0,
    )
    .unwrap();
    assert_eq!(
      (
        removed, corrupt, any_d1_b, all_d2_b, p_present, promoted, got
      ),
      (
        2,
        true,
        false,
        true,
        true,
        Some((d2_sec.offset, d2_sec.len)),
        dup
      )
    );
  }

  /// Round-5 Suggestion 2 (`SimFile` oracle): Do: index (a) a unique multi-piece payload and
  /// (b) two duplicate multi-piece payloads; flip 1 bit in the target payload on disk and call
  /// `forget_payload_section`.
  /// Expect: (a) deletes both `P` and all `B` rows without leaking; (b) deletes all `B` rows for
  /// the damaged copy and promotes the healthy duplicate to primary `P` so reads keep succeeding.
  #[test]
  fn sim_forget_damaged_payload_cleans_p_and_b_rows_without_leak() {
    assert_sim_forget_unique_damaged_payload();
    assert_sim_forget_duplicate_damaged_payload();
  }

  /// Round-6 Suggestion 1 (`SimFile` oracle): Do: pair a valid `FORMAT = 3` sealed `changesets` log
  /// with a non-empty `rows` (`applied > 0`) that has no `S` (`SEAL_ROW`) entry, as a Format-1
  /// `rows` file would, and call `prepare_sealed_log`.
  /// Expect: refuses `Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")))` without
  /// writing `SEAL_ROW` or mutating `rows`.
  #[test]
  fn sim_prepare_sealed_log_refuses_sealless_nonempty_rows_without_mutation() {
    let (config, trunk) = sim_db_config();
    let seal = [0x99u8; SEAL_BYTES];
    let log_file = sim_file(270);
    log_file
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_file.sync_data().unwrap();
    let applied = to_u64(SEAL_PREAMBLE_BYTES);

    let mut sealless = ShardDb::create(sim_file(271), config, 1 << 20, trunk).unwrap();
    sealless.checkpoint(applied).unwrap();
    let IntoFile::Finished {
      file: rows_file,
      result,
    } = sealless.into_file()
    else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    let rows_before = rows_file.durable_image().unwrap();

    let (opened_rows, opened_applied) = ShardDb::open(rows_file, config, 1 << 20, trunk).unwrap();
    assert_eq!(opened_applied, applied);
    let refused = prepare_sealed_log(
      log_file,
      seal,
      (opened_rows, opened_applied, config.page_size),
    );
    assert!(matches!(
      refused,
      Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")))
    ));
    let verify_file = sim_file(272);
    verify_file.write_all_at(&rows_before, 0).unwrap();
    verify_file.sync_data().unwrap();
    let (mut check_rows, _) = ShardDb::open(verify_file, config, 1 << 20, trunk).unwrap();
    assert_eq!(read_seal_row(&mut check_rows).unwrap(), None);
  }

  /// Appends a changeset carrying `[Record, Payload]` for `(repo, seq)` and indexes its `C`, `P`,
  /// and `B` rows via `put_rows_from_log`.
  fn append_and_put_record_and_payload(
    log: &mut ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    (repo, seq): (u128, u64),
    (record_bytes, payload_bytes): (&[u8], &[u8]),
  ) -> crate::log::Located {
    let mut rec = log
      .begin(Header {
        tool: Tool::Git,
        repository: repo,
        sequence: seq,
        judged_over: 0,
        grant: 7,
        work: seq,
        time_ns: seq,
        sections: 2,
      })
      .unwrap();
    rec
      .section(SectionKind::Record, to_u64(record_bytes.len()))
      .unwrap();
    rec.piece(record_bytes).unwrap();
    rec
      .section(SectionKind::Payload, to_u64(payload_bytes.len()))
      .unwrap();
    rec.piece(payload_bytes).unwrap();
    let located = rec.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let mut skipped = 0u64;
    super::super::put_rows_from_log(
      rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &located,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    located
  }

  /// Reopens a checkpointed `ShardDb<SimFile>` from its underlying `SimFile` to verify durable
  /// state survives restart.
  fn reopen_sim_rows(rows: ShardDb<SimFile>) -> (ShardDb<SimFile>, u64) {
    let (config, trunk) = sim_db_config();
    let IntoFile::Finished { file, result } = rows.into_file() else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    ShardDb::open(file, config, 1 << 20, trunk).unwrap()
  }

  /// Verifies that primary `P[shared_id]` points to `expected_off`, all `B` rows for `old_off` are
  /// deleted, and reading piece 0 from `expected_off` verifies intact.
  fn assert_b2_sibling_promoted(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    shared: &[u8],
    (old_off, expected_off): (u64, u64),
    label: &str,
  ) {
    let shared_id = *blake3::hash(shared).as_bytes();
    let mut value = Vec::new();
    assert!(
      rows
        .get(&super::super::content_key(&shared_id), &mut value)
        .unwrap(),
      "{label}: primary P row must survive"
    );
    assert_eq!(
      super::super::decode_content(&value),
      Some((expected_off, to_u64(shared.len()))),
      "{label}: Repo 2 healthy duplicate must be promoted to primary P"
    );
    assert!(
      !(0..2u64).any(|blk| rows.get(&block_key(old_off, blk), &mut value).unwrap()),
      "{label}: corrupt O1 B rows must be deleted"
    );
    let mut metrics = PieceMetrics::default();
    let got = read_sim_piece(
      log,
      rows,
      &mut metrics,
      &shared_id,
      (expected_off, to_u64(shared.len())),
      0,
    )
    .unwrap();
    assert_eq!(got.as_slice(), &shared[..PIECE_BYTES]);
  }

  /// Exercises Blocker 2 (`flip_s_len = false` -> Case A payload bit-flip; `flip_s_len = true` ->
  /// Case B `S_LEN` + payload bit-flip) in pure `SimFile`: Repo 1 and Repo 2 share a multi-piece
  /// payload, Repo 1's copy corrupts, Repo 1 replaces `(1, 1)`, checkpoints, forgets `(1, 1)`, and
  /// reopens; Repo 2's healthy duplicate must stay promoted and readable before and after reopen.
  fn assert_sim_b2_replace_corrupt_promotes_sibling(seed: u64, flip_s_len: bool) {
    let shared = pattern_bytes(PIECE_BYTES + 2_048, 29, 7);
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let r1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"repo1-v1", &shared));
    let r2 =
      append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"repo2-healthy", &shared));
    let r1_secs = log.sections(&r1).unwrap();
    let r2_secs = log.sections(&r2).unwrap();
    let (o1, o2) = (r1_secs[1].offset, r2_secs[1].offset);
    rows.checkpoint(log.end()).unwrap();

    if flip_s_len {
      let s0_head = r1_secs[0].offset - to_u64(SECTION_HEAD_BYTES);
      log
        .file()
        .inject(Fault::BitFlip {
          offset: s0_head + 9,
          bit: 0,
          stored: true,
        })
        .unwrap();
    }
    log
      .file()
      .inject(Fault::BitFlip {
        offset: o1 + 10,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let r1_v2 = append_sim(&mut log, 1, b"replacement");
    let seal = log.seal();
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1_v2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 1);
    rows.checkpoint(log.end()).unwrap();
    let label = if flip_s_len { "Case B" } else { "Case A" };
    assert_b2_sibling_promoted(&log, &mut rows, &shared, (o1, o2), label);

    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened_rows, _) = reopen_sim_rows(rows);
    assert_b2_sibling_promoted(&log, &mut reopened_rows, &shared, (o1, o2), "reopened");
  }

  /// Verifies replacing a corrupt changeset that itself held two identical payload sections cleans
  /// BOTH in-range occurrences and promotes a third surviving copy outside that record.
  fn assert_sim_b2_double_in_record_payload_promotes_outer_sibling() {
    let shared = pattern_bytes(PIECE_BYTES + 1_024, 17, 5);
    let mut rows = create_sim_rows(1282);
    let mut log = sealed_sim_log(282);
    let mut rec1 = log
      .begin(Header {
        tool: Tool::Git,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 1,
        time_ns: 1,
        sections: 2,
      })
      .unwrap();
    for _ in 0..2 {
      rec1
        .section(SectionKind::Payload, to_u64(shared.len()))
        .unwrap();
      rec1.piece(&shared).unwrap();
    }
    let r1 = rec1.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    let r2 =
      append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"repo2-outer", &shared));
    let r1_secs = log.sections(&r1).unwrap();
    let o3 = log.sections(&r2).unwrap()[1].offset;
    log
      .file()
      .inject(Fault::BitFlip {
        offset: r1_secs[0].offset + 12,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let r1_v2 = append_sim(&mut log, 1, b"replacement-2");
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1_v2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 1);
    assert_b2_sibling_promoted(&log, &mut rows, &shared, (r1_secs[0].offset, o3), "dup-0");
    assert_b2_sibling_promoted(&log, &mut rows, &shared, (r1_secs[1].offset, o3), "dup-1");
  }

  /// Round-6 Blocker 2 (`SimFile` oracle): Do: run Case A (payload bit-flip), Case B (`S_LEN` +
  /// payload bit-flip), reopen after replace + forget, and a corrupt record carrying two identical
  /// payload sections alongside a healthy sibling Repo 2.
  /// Expect: `put_changeset_counted` cleans all corrupt in-range `P`/`B` rows and promotes Repo
  /// 2's healthy duplicate so verified reads keep succeeding before and after reopen.
  #[test]
  fn sim_b2_replace_corrupt_changeset_cleans_p_and_b_and_promotes_sibling() {
    assert_sim_b2_replace_corrupt_promotes_sibling(280, false);
    assert_sim_b2_replace_corrupt_promotes_sibling(281, true);
    assert_sim_b2_double_in_record_payload_promotes_outer_sibling();
  }

  /// Appends a changeset carrying `[Payload, Texts]` for `(repo, seq)` and indexes all rows
  /// (`C`, `P`, `B`, `K`, `H`, `T`, `I`) via `put_rows_from_log`.
  fn append_and_put_payload_and_texts(
    log: &mut ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    (repo, seq): (u128, u64),
    (payload, entry): (&[u8], TextEntry),
  ) -> crate::log::Located {
    let texts_bytes = texts::encode(&[entry]);
    let mut rec = log
      .begin(Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: 0,
        grant: 7,
        work: seq,
        time_ns: seq,
        sections: 2,
      })
      .unwrap();
    rec
      .section(SectionKind::Payload, to_u64(payload.len()))
      .unwrap();
    rec.piece(payload).unwrap();
    rec
      .section(SectionKind::Texts, to_u64(texts_bytes.len()))
      .unwrap();
    rec.piece(&texts_bytes).unwrap();
    let located = rec.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let mut skipped = 0u64;
    super::super::put_rows_from_log(
      rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &located,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    located
  }

  /// Builds a payload + `TextEntry` pair for Blocker 1 tests with `txt` at offset 0.
  fn make_text_fixture(
    txt: &[u8],
    payload_len: usize,
    fill: u8,
    tool_id: &[u8],
  ) -> (Vec<u8>, TextEntry) {
    let tid = *blake3::hash(txt).as_bytes();
    let mut payload = vec![fill; payload_len];
    payload[..txt.len()].copy_from_slice(txt);
    let pid = *blake3::hash(&payload).as_bytes();
    let entry = TextEntry {
      path: b"a.txt".to_vec(),
      tool_id: tool_id.to_vec(),
      text: tid,
      len: to_u64(txt.len()),
      base: None,
      place: Place {
        payload: pid,
        offset: 0,
        len: to_u64(txt.len()),
      },
      form: texts::Form::Raw,
    };
    (payload, entry)
  }

  /// Builds raw `T`, `I`, `K`, or `H` lookup keys for assertions in `sim_tests`.
  fn raw_text_row_key(repo: u128, tid: &[u8; 32]) -> Vec<u8> {
    let mut key = vec![b'T'];
    key.extend_from_slice(&repo.to_be_bytes());
    key.extend_from_slice(tid);
    key
  }

  fn raw_tool_row_key(repo: u128, path: &[u8], tool_id: &[u8]) -> Vec<u8> {
    let mut key = vec![b'I'];
    key.extend_from_slice(&repo.to_be_bytes());
    key.extend_from_slice(blake3::hash(path).as_bytes());
    key.extend_from_slice(tool_id);
    key
  }

  fn raw_seq_row_key(tag: u8, repo: u128, hash: &[u8; 32], seq: u64) -> Vec<u8> {
    let mut key = vec![tag];
    key.extend_from_slice(&repo.to_be_bytes());
    key.extend_from_slice(hash);
    key.extend_from_slice(&seq.to_be_bytes());
    key.extend_from_slice(&0u32.to_be_bytes());
    key
  }

  /// Verifies every `C`/`P`/`B`/`K`/`H`/`T`/`I` row for forgotten `(1, 1)` is absent from
  /// `reopened` while sibling repo 2's `C` and `T` rows stay intact.
  fn assert_sim_b1_case_a_rows_cleaned(
    reopened: &mut ShardDb<SimFile>,
    (pid1, pay_off): (&[u8; 32], u64),
    (tid, path_hash, sib_tid): (&[u8; 32], &[u8; 32], &[u8; 32]),
  ) {
    let mut value = Vec::new();
    let c1 = super::super::changeset_key(1, 1);
    let p1 = super::super::content_key(pid1);
    let b0 = block_key(pay_off, 0);
    let b1 = block_key(pay_off, 1);
    let t1 = raw_text_row_key(1, tid);
    let i1 = raw_tool_row_key(1, b"a.txt", b"n1");
    let k1 = raw_seq_row_key(b'K', 1, tid, 1);
    let h1 = raw_seq_row_key(b'H', 1, path_hash, 1);
    let absent_rows: &[(&str, &[u8])] = &[
      ("C(1, 1)", &c1),
      ("P(pid1)", &p1),
      ("B(pay_off, 0)", &b0),
      ("B(pay_off, 1)", &b1),
      ("T(1, tid)", &t1),
      ("I(1, a.txt, n1)", &i1),
      ("K(1, tid, 1)", &k1),
      ("H(1, a.txt, 1)", &h1),
    ];
    for &(label, key) in absent_rows {
      assert!(
        !reopened.get(key, &mut value).unwrap(),
        "forgotten row {label} must be absent after reopen"
      );
    }
    let c2 = super::super::changeset_key(2, 1);
    let t2 = raw_text_row_key(2, sib_tid);
    let present_rows: &[(&str, &[u8])] = &[("C(2, 1)", &c2), ("T(2, sib_tid)", &t2)];
    for &(label, key) in present_rows {
      assert!(
        reopened.get(key, &mut value).unwrap(),
        "sibling row {label} must remain intact after reopen"
      );
    }
  }

  /// Exercises Blocker 1 Case A on `forget_changeset` with either a flipped `Texts` section
  /// (`flip_header = false`) or a flipped record header (`flip_header = true`), verifying every
  /// `C`/`P`/`B`/`K`/`H`/`T`/`I` row for `(1, 1)` disappears, sibling repo 2 stays intact,
  /// reopening keeps the clean state, and a retry returns `Ok(0)`.
  fn assert_sim_b1_case_a_self_corrupt(seed: u64, flip_header: bool) {
    let txt = b"hello-self-corrupt-texts-sim".to_vec();
    let tid = *blake3::hash(&txt).as_bytes();
    let path_hash = *blake3::hash(b"a.txt").as_bytes();
    let (p1, e1) = make_text_fixture(&txt, PIECE_BYTES + 4_096, 0x42, b"n1");
    let pid1 = *blake3::hash(&p1).as_bytes();
    let sib_txt = b"sibling-repo-text-untouched".to_vec();
    let sib_tid = *blake3::hash(&sib_txt).as_bytes();
    let (p_sib, e_sib) = make_text_fixture(&sib_txt, 512, 0x77, b"s1");

    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let _l2 = append_and_put_payload_and_texts(&mut log, &mut rows, (2, 1), (&p_sib, e_sib));
    let secs1 = log.sections(&l1).unwrap();
    let pay_off = secs1[0].offset;
    let flip_off = if flip_header {
      l1.offset + 12
    } else {
      secs1[1].offset + 2
    };
    rows.checkpoint(log.end()).unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: flip_off,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let changed = forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    assert!(changed >= 6, "must clean C, P, K, H, T, I rows");

    let (mut reopened, _) = reopen_sim_rows(rows);
    let retry = forget_and_checkpoint(
      &mut reopened,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    assert_eq!(retry, 0);
    assert_sim_b1_case_a_rows_cleaned(
      &mut reopened,
      (&pid1, pay_off),
      (&tid, &path_hash, &sib_tid),
    );
  }

  /// Round-6 Blocker 1 Case A (`SimFile` oracle): Do: forget `(1, 1)` carrying `[Payload, Texts]`
  /// after (a) flipping 1 bit in `Texts` and (b) flipping 1 bit in its record header, reopen, and
  /// retry `forget_changeset(1, 1)`.
  /// Expect: every `C`/`P`/`B`/`K`/`H`/`T`/`I` row for `(1, 1)` is removed durably, sibling repo
  /// 2 stays intact, and retrying `forget_changeset(1, 1)` returns `Ok(0)`.
  #[test]
  fn sim_b1_case_a_forget_self_corrupt_texts_and_record_cleans_all_rows_and_retries_cleanly() {
    assert_sim_b1_case_a_self_corrupt(285, false);
    assert_sim_b1_case_a_self_corrupt(286, true);
  }

  /// Exercises Blocker 1 Case B1 (healthy `seq=1` + ONLY corrupt keeper `seq=2`): forgetting
  /// `seq=1` succeeds cleanly, deletes `C(1, 1)`, `P1`, `K1`, `H1`, `T`, and `I(k1)` with zero
  /// torn index state.
  fn assert_sim_b1_case_b_only_corrupt_keeper_retires_text_cleanly() {
    let txt = b"shared-text-only-corrupt-keeper".to_vec();
    let tid = *blake3::hash(&txt).as_bytes();
    let (p1, e1) = make_text_fixture(&txt, 1_024, 0x11, b"k1");
    let (p2, e2) = make_text_fixture(&txt, 1_024, 0x22, b"k2");
    let pid1 = *blake3::hash(&p1).as_bytes();

    let mut rows = create_sim_rows(1289);
    let mut log = sealed_sim_log(289);
    let _l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let l2 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p2, e2));
    let t2_off = log.sections(&l2).unwrap()[1].offset;
    log
      .file()
      .inject(Fault::BitFlip {
        offset: t2_off + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert!(
      !reopened
        .get(&super::super::changeset_key(1, 1), &mut value)
        .unwrap()
    );
    assert!(
      !reopened
        .get(&super::super::content_key(&pid1), &mut value)
        .unwrap()
    );
    assert!(
      !reopened
        .get(&raw_text_row_key(1, &tid), &mut value)
        .unwrap()
    );
    assert!(
      !reopened
        .get(&raw_tool_row_key(1, b"a.txt", b"k1"), &mut value)
        .unwrap()
    );
    assert!(
      reopened
        .get(&super::super::changeset_key(1, 2), &mut value)
        .unwrap()
    );
  }

  /// Exercises Blocker 1 Case B2 (healthy `seq=1` + corrupt keeper `seq=2` + healthy keeper
  /// `seq=3`): forgetting `seq=1` skips corrupt `seq=2` and promotes healthy `seq=3` to own BOTH
  /// the `T` row and the `I` row.
  fn assert_sim_b1_case_b_promotes_healthy_seq3_past_corrupt_seq2() {
    let txt = b"shared-text-for-b1-case-b".to_vec();
    let tid = *blake3::hash(&txt).as_bytes();
    let (p1, e1) = make_text_fixture(&txt, 512, 0x11, b"same-node");
    let (p2, e2) = make_text_fixture(&txt, 512, 0x22, b"same-node");
    let (p3, e3) = make_text_fixture(&txt, 512, 0x33, b"same-node");

    let mut rows = create_sim_rows(1290);
    let mut log = sealed_sim_log(290);
    let _l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let l2 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p2, e2));
    let _l3 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 3), (&p3, e3));
    let t2_off = log.sections(&l2).unwrap()[1].offset;
    log
      .file()
      .inject(Fault::BitFlip {
        offset: t2_off + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert!(
      !reopened
        .get(&super::super::changeset_key(1, 1), &mut value)
        .unwrap()
    );
    assert!(
      reopened
        .get(&raw_text_row_key(1, &tid), &mut value)
        .unwrap()
    );
    let t_owner = u64::from_le_bytes(value[..8].try_into().unwrap());
    assert_eq!(t_owner, 3, "T row must promote to healthy keeper seq=3");
    assert!(
      reopened
        .get(&raw_tool_row_key(1, b"a.txt", b"same-node"), &mut value)
        .unwrap()
    );
    let i_owner = u64::from_le_bytes(value[32..40].try_into().unwrap());
    assert_eq!(i_owner, 3, "I row must promote to healthy keeper seq=3");
  }

  /// Round-6 Blocker 1 Case B (`SimFile` oracle): Do: forget healthy `seq=1` when (a) its only
  /// other keeper `seq=2` has a flipped `Texts` section, and (b) corrupt keeper `seq=2` is
  /// followed by healthy keeper `seq=3`.
  /// Expect: (a) succeeds cleanly and retires `T`/`I` without leaving torn rows; (b) skips
  /// corrupt `seq=2` and promotes healthy `seq=3` to own both `T` and `I`.
  #[test]
  fn sim_b1_case_b_forget_healthy_skips_corrupt_keeper_and_promotes_healthy_keeper() {
    assert_sim_b1_case_b_only_corrupt_keeper_retires_text_cleanly();
    assert_sim_b1_case_b_promotes_healthy_seq3_past_corrupt_seq2();
  }

  /// Owned [`BlockFile`] wrapper over [`SimFile`] that counts `write_all_at` calls so tests can
  /// prove a consuming `prepare_*` refusal performed zero writes to either file.
  struct WriteCheckedSim<'a> {
    inner: SimFile,
    writes: &'a std::sync::atomic::AtomicU64,
  }

  impl BlockFile for WriteCheckedSim<'_> {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), hyper_block::DiskError> {
      self.inner.read_exact_at(buf, offset)
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), hyper_block::DiskError> {
      self
        .writes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      self.inner.write_all_at(buf, offset)
    }

    fn sync_data(&self) -> Result<(), hyper_block::DiskError> {
      self.inner.sync_data()
    }

    fn len(&self) -> Result<u64, hyper_block::DiskError> {
      self.inner.len()
    }

    fn layout_block(&self) -> Alignment {
      self.inner.layout_block()
    }

    fn alignment(&self) -> Alignment {
      self.inner.alignment()
    }
  }

  /// Suggestion 3a: intact record 0 at `preamble_len` succeeds inside `verify_damaged_preamble_match`
  /// without scanning `C` rows (even when `rows` carries a malformed `C` entry), while full
  /// `prepare_damaged_preamble_log` refuses `StoreError::BadRow` with zero writes to either file.
  fn assert_s3_fast_path_skips_c_scan(seal: [u8; SEAL_BYTES]) {
    let (config, trunk) = sim_db_config();
    let (log_a, rows_a_file, applied_a, _) =
      build_sealed_sim_store(300, seal, &[b"healthy record 0"]);
    log_a
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let preamble_len = to_u64(SEAL_PREAMBLE_BYTES);
    let file_len = log_a.len().unwrap();
    let log_writes = std::sync::atomic::AtomicU64::new(0);
    let rows_writes = std::sync::atomic::AtomicU64::new(0);
    let log_wrapped = WriteCheckedSim {
      inner: log_a,
      writes: &log_writes,
    };
    let rows_wrapped = WriteCheckedSim {
      inner: rows_a_file,
      writes: &rows_writes,
    };
    let (mut rows_a, _) = ShardDb::open(rows_wrapped, config, 1 << 20, trunk).unwrap();
    rows_a
      .put(&super::super::changeset_key(99, 99), b"bad")
      .unwrap();
    rows_writes.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(
      super::super::verify_damaged_preamble_match(
        &log_wrapped,
        &mut rows_a,
        (file_len, preamble_len, applied_a),
        &seal,
        None,
      )
      .is_ok(),
      "fast path at preamble_len must succeed without scanning C rows"
    );
    let mut opened =
      prepare_damaged_preamble_log(log_wrapped, Some((rows_a, applied_a, config.page_size)))
        .expect("O(1) open skips untouched C rows");
    assert!(matches!(
      super::super::scrub_rows_in(
        &mut opened.rows,
        &opened.log_file,
        (applied_a, &seal, config.page_size),
      ),
      Err(StoreError::BadRow)
    ));
    assert_eq!(
      log_writes.load(std::sync::atomic::Ordering::Relaxed),
      0,
      "prepare_damaged_preamble_log must defer preamble rewrite until after replay"
    );
    assert_eq!(
      rows_writes.load(std::sync::atomic::Ordering::Relaxed),
      0,
      "prepare_damaged_preamble_log + scrub must not write ROWS_FILE"
    );
  }

  /// Suggestion 3b: damaged record 0 + malformed `C` row preceding healthy record 1's `C` row
  /// still resolves record 1's offset in O(1) via persisted `ANCHOR_ROW` (`A`) and passes
  /// `verify_damaged_preamble_match`, while explicit `scrub_rows_in` refuses `StoreError::BadRow`
  /// with zero writes to either file.
  fn assert_s3_resilient_hint_skips_bad_c_row(seal: [u8; SEAL_BYTES]) {
    let (config, trunk) = sim_db_config();
    let (log_b, rows_b_file, applied_b, recs_b) =
      build_sealed_sim_store(301, seal, &[b"damaged record 0", b"healthy record 1"]);
    log_b
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    log_b
      .inject(Fault::BitFlip {
        offset: recs_b[0].offset + 12,
        bit: 1,
        stored: true,
      })
      .unwrap();
    let preamble_len = to_u64(SEAL_PREAMBLE_BYTES);
    let file_len = log_b.len().unwrap();
    let log_writes = std::sync::atomic::AtomicU64::new(0);
    let rows_writes = std::sync::atomic::AtomicU64::new(0);
    let log_wrapped = WriteCheckedSim {
      inner: log_b,
      writes: &log_writes,
    };
    let rows_wrapped = WriteCheckedSim {
      inner: rows_b_file,
      writes: &rows_writes,
    };
    let (mut rows_b, _) = ShardDb::open(rows_wrapped, config, 1 << 20, trunk).unwrap();
    rows_b
      .put(&super::super::changeset_key(0, 0), b"bad")
      .unwrap();
    rows_writes.store(0, std::sync::atomic::Ordering::Relaxed);
    let hint = super::super::read_anchor_row(&mut rows_b)
      .unwrap()
      .map(|anchor| anchor.offset);
    assert_eq!(
      hint,
      Some(recs_b[1].offset),
      "read_anchor_row must resolve healthy record 1's offset in O(1) without scanning C"
    );
    assert!(
      super::super::verify_damaged_preamble_match(
        &log_wrapped,
        &mut rows_b,
        (file_len, preamble_len, applied_b),
        &seal,
        hint,
      )
      .is_ok(),
      "verify_damaged_preamble_match must match healthy record 1 via O(1) anchor hint"
    );
    let mut opened =
      prepare_damaged_preamble_log(log_wrapped, Some((rows_b, applied_b, config.page_size)))
        .expect("O(1) open skips untouched malformed C row");
    assert!(matches!(
      super::super::scrub_rows_in(
        &mut opened.rows,
        &opened.log_file,
        (applied_b, &seal, config.page_size),
      ),
      Err(StoreError::BadRow)
    ));
    assert_eq!(
      log_writes.load(std::sync::atomic::Ordering::Relaxed),
      0,
      "prepare_damaged_preamble_log must not write LOG_FILE before replay"
    );
    assert_eq!(
      rows_writes.load(std::sync::atomic::Ordering::Relaxed),
      0,
      "prepare_damaged_preamble_log + scrub must not write ROWS_FILE"
    );
  }

  /// Negative control for Blocker 4: a different store's `seal` (`wrong_seal`) cannot authenticate
  /// any record in `carrier_file`, even when `rows` shares the same grant id (`7`).
  fn assert_s3_wrong_seal_rejected_on_resync(seal: [u8; SEAL_BYTES]) {
    let (config, trunk) = sim_db_config();
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let log_a = sim_file(302);
    log_a.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
    log_a.sync_data().unwrap();
    let mut carrier_log = ChangesetLog::recover_sealed(log_a, start, seal, |_, _| {}).unwrap();
    let r0 = append_sim_with_grant(&mut carrier_log, 1, 7, b"store A record 0");
    let _r1 = append_sim_with_grant(&mut carrier_log, 2, 7, b"store A record 1");
    let carrier_file = carrier_log.into_file();
    carrier_file
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    carrier_file
      .inject(Fault::BitFlip {
        offset: r0.offset + 12,
        bit: 1,
        stored: true,
      })
      .unwrap();
    let wrong_seal = [0xAAu8; SEAL_BYTES];
    let mut rows_b = ShardDb::create(sim_file(304), config, 1 << 20, trunk).unwrap();
    rows_b.put(&[super::super::SEAL_ROW], &wrong_seal).unwrap();
    let mut gkey = [0u8; super::super::GRANT_KEY_BYTES];
    super::super::put(&mut gkey, 0, &[super::super::GRANTS]);
    super::super::put(&mut gkey, super::super::AFTER_TAG, &7u64.to_be_bytes());
    rows_b
      .put(&gkey, &[0u8; super::super::GRANT_VALUE_BYTES])
      .unwrap();
    let refused =
      prepare_damaged_preamble_log(carrier_file, Some((rows_b, start, config.page_size)));
    assert!(
      matches!(
        refused,
        Err(StoreError::Log(LogError::Corrupt("a store seal preamble")))
      ),
      "mismatched store seal must still be rejected on resync, got {:?}",
      refused.err()
    );
  }

  /// Round-6 Suggestion 3 (`SimFile` oracle): Do: exercise (a) record-0 fast path skipping `C`
  /// scan, (b) resilient `max_row_offset_in_page` skipping malformed `C` rows, and (c) wrong-seal
  /// rejection during `resync_from`.
  /// Expect: (a) and (b) repair cleanly; (c) refuses `Corrupt("a store seal preamble")`.
  #[test]
  fn sim_s3_damaged_preamble_fast_path_resilient_hint_and_wrong_seal_rejection() {
    let seal = [0x66u8; SEAL_BYTES];
    assert_s3_fast_path_skips_c_scan(seal);
    assert_s3_resilient_hint_skips_bad_c_row(seal);
    assert_s3_wrong_seal_rejected_on_resync(seal);
  }

  /// Appends a changeset carrying `[Payload, Texts]` for `(repo, seq)`, returning both the
  /// `Located` record and the `corrupt_rows_skipped` count from `put_rows_from_log`.
  fn append_and_put_payload_and_texts_counted(
    log: &mut ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    (repo, seq): (u128, u64),
    (payload, entry): (&[u8], TextEntry),
  ) -> (crate::log::Located, u64) {
    let texts_bytes = texts::encode(&[entry]);
    let mut rec = log
      .begin(Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: 0,
        grant: 7,
        work: seq,
        time_ns: seq,
        sections: 2,
      })
      .unwrap();
    rec
      .section(SectionKind::Payload, to_u64(payload.len()))
      .unwrap();
    rec.piece(payload).unwrap();
    rec
      .section(SectionKind::Texts, to_u64(texts_bytes.len()))
      .unwrap();
    rec.piece(&texts_bytes).unwrap();
    let located = rec.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &located,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    (located, skipped)
  }

  /// Asserts `T(1, tid)` points to `(expected_seq, expected_pid)` and verified read returns `txt`.
  fn assert_text_row_and_payload_readable(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    txt: &[u8],
    expected_seq: u64,
    expected_pid: &[u8; 32],
    label: &str,
  ) {
    let tid = *blake3::hash(txt).as_bytes();
    let mut value = Vec::new();
    assert!(
      rows.get(&raw_text_row_key(1, &tid), &mut value).unwrap(),
      "{label}: T row must exist"
    );
    let owner = u64::from_le_bytes(value[..8].try_into().unwrap());
    let place_pid: [u8; 32] = value[49..81].try_into().unwrap();
    assert_eq!(
      (owner, place_pid),
      (expected_seq, *expected_pid),
      "{label}: T row must point to surviving keeper and payload"
    );
    assert!(
      rows
        .get(&super::super::content_key(expected_pid), &mut value)
        .unwrap(),
      "{label}: P row for surviving payload must exist"
    );
    let (pay_off, pay_len) = super::super::decode_content(&value).unwrap();
    let mut metrics = PieceMetrics::default();
    let got = read_verified_span_with(
      log,
      rows,
      &mut metrics,
      expected_pid,
      (pay_off, pay_len),
      (0, to_u64(txt.len())),
    )
    .unwrap();
    assert_eq!(got.as_slice(), txt, "{label}: verified text bytes");
  }

  /// Round-7 Blocker 1 (R1 + R2): replacing clean `(1, 1)` removes old `T`/`K`/`H`/`I` rows so
  /// later `(1, 2)` reusing text `X` binds to its live payload both live and after reopen, and
  /// forgetting replaced `(1, 1)` leaves zero ghost `T`/`K`/`H`/`I` rows for either `X` or `Y`.
  fn assert_r7_b1_clean_replace_reuse_and_forget() {
    let txt_x = b"reused-text-X-after-replace".to_vec();
    let txt_y = b"replacement-text-Y".to_vec();
    let tid_x = *blake3::hash(&txt_x).as_bytes();
    let tid_y = *blake3::hash(&txt_y).as_bytes();
    let path_hash = *blake3::hash(b"a.txt").as_bytes();
    let (p1, e1) = make_text_fixture(&txt_x, 512, 0x11, b"n1");
    let (p2, e2) = make_text_fixture(&txt_y, 512, 0x22, b"n2");
    let (p3, e3) = make_text_fixture(&txt_x, 512, 0x33, b"n3");
    let pid3 = *blake3::hash(&p3).as_bytes();

    // R1: land (1,1)=X, replace (1,1)=Y, land (1,2)=X -> live + reopened reads of X succeed.
    let mut rows = create_sim_rows(1310);
    let mut log = sealed_sim_log(310);
    let _ = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1.clone()));
    let (_, skipped) =
      append_and_put_payload_and_texts_counted(&mut log, &mut rows, (1, 1), (&p2, e2.clone()));
    assert_eq!(skipped, 0);
    let mut value = Vec::new();
    assert!(!rows.get(&raw_text_row_key(1, &tid_x), &mut value).unwrap());
    assert!(
      !rows
        .get(&raw_tool_row_key(1, b"a.txt", b"n1"), &mut value)
        .unwrap()
    );
    assert!(
      !rows
        .get(&raw_seq_row_key(b'K', 1, &tid_x, 1), &mut value)
        .unwrap()
    );
    let _ = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p3, e3));
    assert_text_row_and_payload_readable(&log, &mut rows, &txt_x, 2, &pid3, "R1 live");
    rows.checkpoint(log.end()).unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_text_row_and_payload_readable(&log, &mut reopened, &txt_x, 2, &pid3, "R1 reopened");

    // R2: land (1,1)=X, replace (1,1)=Y, forget (1,1) -> zero ghost T/K/H/I rows for X or Y.
    let mut rows2 = create_sim_rows(1311);
    let mut log2 = sealed_sim_log(311);
    let _ = append_and_put_payload_and_texts(&mut log2, &mut rows2, (1, 1), (&p1, e1));
    let _ = append_and_put_payload_and_texts(&mut log2, &mut rows2, (1, 1), (&p2, e2));
    let mut buf = Vec::new();
    forget_and_checkpoint(
      &mut rows2,
      &log2,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened2, _) = reopen_sim_rows(rows2);
    let ghost_keys = [
      raw_text_row_key(1, &tid_x),
      raw_text_row_key(1, &tid_y),
      raw_tool_row_key(1, b"a.txt", b"n1"),
      raw_tool_row_key(1, b"a.txt", b"n2"),
      raw_seq_row_key(b'K', 1, &tid_x, 1),
      raw_seq_row_key(b'K', 1, &tid_y, 1),
      raw_seq_row_key(b'H', 1, &path_hash, 1),
    ];
    for key in ghost_keys {
      assert!(
        !reopened2.get(&key, &mut value).unwrap(),
        "R2: ghost row {key:?} survived forget after replace"
      );
    }
  }

  /// Fault kind injected into a replaced `(1, 1)` record for Blocker 1 R3.
  #[derive(Clone, Copy)]
  enum ReplaceCorruptTarget {
    TextsBody,
    PayloadBody,
    SLen,
  }

  /// Round-7 Blocker 1 (R3): corrupting `(1, 1)`'s `Texts` body, `Payload` body, or `S_LEN` before
  /// replacing `(1, 1)` cleans old `T`/`K`/`H`/`I`/`P` rows cleanly so later reuse of `X` succeeds
  /// live and after reopen.
  fn assert_r7_b1_corrupt_replace_cleans_texts(seed: u64, target: ReplaceCorruptTarget) {
    let txt_x = b"corrupt-replaced-text-X".to_vec();
    let txt_y = b"clean-replacement-text-Y".to_vec();
    let (p1, e1) = make_text_fixture(&txt_x, 512, 0x41, b"old-node");
    let (p2, e2) = make_text_fixture(&txt_y, 512, 0x42, b"new-node");
    let (p3, e3) = make_text_fixture(&txt_x, 512, 0x43, b"reused-node");
    let pid3 = *blake3::hash(&p3).as_bytes();

    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let secs = log.sections(&l1).unwrap();
    let fault_off = match target {
      ReplaceCorruptTarget::PayloadBody => secs[0].offset + 4,
      ReplaceCorruptTarget::TextsBody => secs[1].offset + 2,
      ReplaceCorruptTarget::SLen => secs[0].offset - to_u64(SECTION_HEAD_BYTES) + 9,
    };
    log
      .file()
      .inject(Fault::BitFlip {
        offset: fault_off,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (_, skipped) =
      append_and_put_payload_and_texts_counted(&mut log, &mut rows, (1, 1), (&p2, e2));
    assert_eq!(skipped, 1);
    let _ = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p3, e3));
    assert_text_row_and_payload_readable(&log, &mut rows, &txt_x, 2, &pid3, "R3 live");
    rows.checkpoint(log.end()).unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_text_row_and_payload_readable(&log, &mut reopened, &txt_x, 2, &pid3, "R3 reopened");
  }

  /// Round-7 Blocker 1 (keeper promotion on replace): when both `(1, 1)` and `(1, 2)` keep text
  /// `X`, replacing `(1, 1)` with text `Y` promotes `T[X]` to healthy keeper `seq=2`.
  fn assert_r7_b1_replace_promotes_surviving_keeper() {
    let txt_x = b"shared-text-kept-by-seq1-and-seq2".to_vec();
    let txt_y = b"replacement-text-only-in-seq1".to_vec();
    let (p1, e1) = make_text_fixture(&txt_x, 512, 0x61, b"k-node");
    let (p2, e2) = make_text_fixture(&txt_x, 512, 0x62, b"k-node");
    let (p3, e3) = make_text_fixture(&txt_y, 512, 0x63, b"y-node");
    let pid2 = *blake3::hash(&p2).as_bytes();

    let mut rows = create_sim_rows(1315);
    let mut log = sealed_sim_log(315);
    let _ = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let _ = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p2, e2));
    let (_, skipped) =
      append_and_put_payload_and_texts_counted(&mut log, &mut rows, (1, 1), (&p3, e3));
    assert_eq!(skipped, 0);
    assert_text_row_and_payload_readable(&log, &mut rows, &txt_x, 2, &pid2, "promote live");
    rows.checkpoint(log.end()).unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_text_row_and_payload_readable(&log, &mut reopened, &txt_x, 2, &pid2, "promote reopened");
  }

  /// Round-7 Blocker 1 (`SimFile` oracle): Do: exercise R1 (clean replace + later reuse live &
  /// reopen), R2 (replace + forget leaves zero ghost `T`/`K`/`H`/`I` rows), R3 (corrupt `Texts` /
  /// `Payload` / `S_LEN` replaced record + later reuse), and keeper promotion on replace.
  /// Expect: every replaced record's `T`/`K`/`H`/`I` rows are cleaned before writing the new
  /// record's rows, so subsequent reuse stays bound to live payloads, surviving keepers are
  /// promoted, and `forget` leaves zero ghost rows.
  #[test]
  fn sim_r7_b1_replace_changeset_cleans_texts_rows_live_reopen_forget_and_corrupt() {
    assert_r7_b1_clean_replace_reuse_and_forget();
    assert_r7_b1_replace_promotes_surviving_keeper();
    assert_r7_b1_corrupt_replace_cleans_texts(312, ReplaceCorruptTarget::TextsBody);
    assert_r7_b1_corrupt_replace_cleans_texts(313, ReplaceCorruptTarget::PayloadBody);
    assert_r7_b1_corrupt_replace_cleans_texts(314, ReplaceCorruptTarget::SLen);
  }

  /// Round-7 Blocker 2 Case A: flipping `S_KIND ^ 0x01` on `Texts` causes `sections_of` to refuse
  /// `Corrupt("a section's head")` and `forget_changeset` to remove all `C`/`P`/`B`/`T`/`K`/`H`/`I`
  /// rows cleanly via `forget_corrupt_record`.
  fn assert_r7_b2_case_a_texts_kind_flip() {
    let txt = b"b2-case-a-texts-kind-flip".to_vec();
    let tid = *blake3::hash(&txt).as_bytes();
    let path_hash = *blake3::hash(b"a.txt").as_bytes();
    let (p1, e1) = make_text_fixture(&txt, PIECE_BYTES + 1_024, 0x51, b"n1");
    let pid1 = *blake3::hash(&p1).as_bytes();

    let mut rows = create_sim_rows(1320);
    let mut log = sealed_sim_log(320);
    let l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let secs = log.sections(&l1).unwrap();
    let pay_off = secs[0].offset;
    let texts_head = secs[1].offset - to_u64(SECTION_HEAD_BYTES);
    log
      .file()
      .inject(Fault::BitFlip {
        offset: texts_head,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let row = super::super::changeset_row(&mut rows, &super::super::changeset_key(1, 1))
      .unwrap()
      .unwrap();
    let seal = log.seal();
    assert!(matches!(
      super::super::sections_of(log.file(), log.end(), &seal, &row),
      Err(StoreError::Log(LogError::Corrupt("a section's head")))
    ));

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    let absent = [
      super::super::changeset_key(1, 1).to_vec(),
      super::super::content_key(&pid1).to_vec(),
      block_key(pay_off, 0).to_vec(),
      block_key(pay_off, 1).to_vec(),
      raw_text_row_key(1, &tid),
      raw_tool_row_key(1, b"a.txt", b"n1"),
      raw_seq_row_key(b'K', 1, &tid, 1),
      raw_seq_row_key(b'H', 1, &path_hash, 1),
    ];
    for key in absent {
      assert!(
        !reopened.get(&key, &mut value).unwrap(),
        "Case A: orphaned row {key:?} must not survive S_KIND flip forget"
      );
    }
  }

  /// Round-7 Blocker 2 Case B: flipping `S_KIND ^ 0x01` on `Payload` (+ payload flip) alongside
  /// healthy sibling Repo 2 causes `put_changeset_counted` (replace) and `forget_changeset` to
  /// clean corrupt Repo 1 `P`/`B` rows and promote healthy Repo 2.
  fn assert_r7_b2_case_b_payload_kind_flip() {
    let shared = pattern_bytes(PIECE_BYTES + 1_024, 37, 3);
    let mut rows = create_sim_rows(1321);
    let mut log = sealed_sim_log(321);
    let r1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"r1", &shared));
    let r2 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"r2", &shared));
    let o1 = log.sections(&r1).unwrap()[1].offset;
    let o2 = log.sections(&r2).unwrap()[1].offset;
    log
      .file()
      .inject(Fault::BitFlip {
        offset: o1 - to_u64(SECTION_HEAD_BYTES),
        bit: 0,
        stored: true,
      })
      .unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: o1 + 16,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let r1_v2 = append_sim(&mut log, 1, b"replace-after-payload-kind-flip");
    let seal = log.seal();
    let (mut value, mut skipped) = (Vec::new(), 0u64);
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1_v2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 1);
    assert_b2_sibling_promoted(&log, &mut rows, &shared, (o1, o2), "B2 Case B");
  }

  /// Round-7 Blocker 2 Case C: flipping `S_KIND ^ 0x01` on the second `Record` section of a
  /// two-`Record` changeset (SVN `changeset_records` shape) fails `sections_of` with
  /// `Corrupt("a section's head")` instead of silently dropping revision 2.
  fn assert_r7_b2_case_c_record_kind_flip() {
    let mut rows = create_sim_rows(1322);
    let mut log = sealed_sim_log(322);
    let mut rec = log
      .begin(Header {
        tool: Tool::Subversion,
        repository: 5,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 1,
        time_ns: 1,
        sections: 2,
      })
      .unwrap();
    rec.section(SectionKind::Record, 4).unwrap();
    rec.piece(b"rev1").unwrap();
    rec.section(SectionKind::Record, 4).unwrap();
    rec.piece(b"rev2").unwrap();
    let loc = rec.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &loc,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    let secs = log.sections(&loc).unwrap();
    let second_head = secs[1].offset - to_u64(SECTION_HEAD_BYTES);
    log
      .file()
      .inject(Fault::BitFlip {
        offset: second_head,
        bit: 0,
        stored: true,
      })
      .unwrap();
    let row = super::super::changeset_row(&mut rows, &super::super::changeset_key(5, 1))
      .unwrap()
      .unwrap();
    assert!(matches!(
      super::super::sections_of(log.file(), log.end(), &seal, &row),
      Err(StoreError::Log(LogError::Corrupt("a section's head")))
    ));
  }

  /// Round-7 Blocker 2 (`SimFile` oracle): Do: inject `S_KIND ^ 0x01` flips on (A) `Texts`,
  /// (B) `Payload` with healthy sibling Repo 2, and (C) `Record` on a 2-`Record` changeset.
  /// Expect: `sections_of` immediately returns `Corrupt("a section's head")` in all three cases,
  /// Case A `forget_changeset` leaves zero orphaned `T`/`K`/`H`/`I` rows, and Case B promotes
  /// healthy Repo 2 cleanly.
  #[test]
  fn sim_r7_b2_s_kind_single_bit_flip_caught_by_sections_forget_replace_and_record() {
    assert_r7_b2_case_a_texts_kind_flip();
    assert_r7_b2_case_b_payload_kind_flip();
    assert_r7_b2_case_c_record_kind_flip();
  }

  /// Verifies Repo 1 (forgotten), Repo 2 (corrupt alternate), and Repo 3 (healthy) for either
  /// single-piece (`multi = false`) or multi-piece (`multi = true`) shared payloads: forgetting
  /// Repo 1 skips corrupt Repo 2, cleans Repo 2's alternate `P` (and `B` rows when multi-piece),
  /// promotes Repo 3, and keeps Repo 3 readable live and after reopen.
  fn assert_r7_b3_skips_corrupt_alternate_for_repo3(seed: u64, multi: bool) {
    let shared = if multi {
      pattern_bytes(2 * PIECE_BYTES + 1_024, 43, 5)
    } else {
      pattern_bytes(2_048, 41, 3)
    };
    let shared_id = *blake3::hash(&shared).as_bytes();
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let r1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"r1", &shared));
    let r2 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"r2", &shared));
    let r3 = append_and_put_record_and_payload(&mut log, &mut rows, (3, 1), (b"r3", &shared));
    let o1 = log.sections(&r1).unwrap()[1].offset;
    let o2 = log.sections(&r2).unwrap()[1].offset;
    let o3 = log.sections(&r3).unwrap()[1].offset;
    rows.checkpoint(log.end()).unwrap();

    // Flip 1 bit in Repo 2's payload (in block 1 for multi-piece).
    let flip_off = if multi {
      o2 + to_u64(PIECE_BYTES) + 7
    } else {
      o2 + 17
    };
    log
      .file()
      .inject(Fault::BitFlip {
        offset: flip_off,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    assert_r7_b3_repo3_promoted(&log, &mut rows, &shared, (&shared_id, o1, o2, o3), multi);
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_r7_b3_repo3_promoted(
      &log,
      &mut reopened,
      &shared,
      (&shared_id, o1, o2, o3),
      multi,
    );
  }

  /// Checks primary `P` points to `o3`, corrupt `o2` `B` rows are gone, and full verified read
  /// matches `shared`.
  fn assert_r7_b3_repo3_promoted(
    log: &ChangesetLog<SimFile>,
    rows: &mut ShardDb<SimFile>,
    shared: &[u8],
    (shared_id, o1, o2, o3): (&[u8; 32], u64, u64, u64),
    multi: bool,
  ) {
    let mut value = Vec::new();
    assert!(
      rows
        .get(&super::super::content_key(shared_id), &mut value)
        .unwrap()
    );
    assert_eq!(
      super::super::decode_content(&value),
      Some((o3, to_u64(shared.len()))),
      "healthy Repo 3 must be promoted past corrupt Repo 2"
    );
    if multi {
      for blk in 0..3u64 {
        assert!(!rows.get(&block_key(o1, blk), &mut value).unwrap());
        assert!(!rows.get(&block_key(o2, blk), &mut value).unwrap());
        assert!(rows.get(&block_key(o3, blk), &mut value).unwrap());
      }
    }
    let mut metrics = PieceMetrics::default();
    let (got, _) = read_sim_all_pieces(
      log,
      rows,
      &mut metrics,
      shared,
      (o3, to_u64(shared.len())),
      0,
    )
    .unwrap();
    assert_eq!(got, shared);
  }

  /// Checks `forget_by_offset_range` does not double-count an in-range duplicate alternate already
  /// deleted during primary promotion in the same scan page.
  fn assert_r7_b3_forget_by_offset_range_exact_count() {
    let shared = pattern_bytes(1_024, 59, 2);
    let mut rows = create_sim_rows(1332);
    let mut log = sealed_sim_log(332);
    let mut rec1 = log
      .begin(Header {
        tool: Tool::Git,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 1,
        time_ns: 1,
        sections: 2,
      })
      .unwrap();
    for _ in 0..2 {
      rec1
        .section(SectionKind::Payload, to_u64(shared.len()))
        .unwrap();
      rec1.piece(&shared).unwrap();
    }
    let r1 = rec1.commit().unwrap();
    let seal = log.seal();
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    let _r2 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"outer", &shared));
    let mut deleted = Vec::new();
    let changed = payloads::forget_by_offset_range(
      &mut rows,
      (log.file(), log.end(), &seal),
      (r1.offset, r1.end()),
      MIN_PAGE,
      &mut deleted,
    )
    .unwrap();
    assert!(deleted.is_empty());
    // 1 in-range alternate deleted + 1 primary published + 1 outer alternate retired = 3 (not 4).
    assert_eq!(changed, 3);
  }

  /// Verifies replacing a corrupt Repo 1 changeset via `put_changeset_counted` (`forget_by_offset_range`
  /// path) also skips corrupt Repo 2 alternate and promotes healthy Repo 3 for multi-piece payloads.
  fn assert_r7_b3_replace_corrupt_repo1_skips_corrupt_repo2_for_repo3() {
    let shared = pattern_bytes(2 * PIECE_BYTES + 512, 47, 7);
    let shared_id = *blake3::hash(&shared).as_bytes();
    let mut rows = create_sim_rows(1333);
    let mut log = sealed_sim_log(333);
    let r1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"r1", &shared));
    let r2 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"r2", &shared));
    let r3 = append_and_put_record_and_payload(&mut log, &mut rows, (3, 1), (b"r3", &shared));
    let o1 = log.sections(&r1).unwrap()[1].offset;
    let o2 = log.sections(&r2).unwrap()[1].offset;
    let o3 = log.sections(&r3).unwrap()[1].offset;
    // Flip BOTH Repo 1's payload and Repo 2's payload.
    for flip in [o1 + 5, o2 + to_u64(PIECE_BYTES) + 5] {
      log
        .file()
        .inject(Fault::BitFlip {
          offset: flip,
          bit: 0,
          stored: true,
        })
        .unwrap();
    }
    let r1_v2 = append_sim(&mut log, 1, b"replacement-r1");
    let seal = log.seal();
    let (mut value, mut skipped) = (Vec::new(), 0u64);
    put_changeset_counted(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &r1_v2,
      &mut value,
      &mut skipped,
    )
    .unwrap();
    assert_eq!(skipped, 1);
    assert_r7_b3_repo3_promoted(&log, &mut rows, &shared, (&shared_id, o1, o2, o3), true);
  }

  /// Round-7 Blocker 3 (`SimFile` oracle): Do: share both single-piece and multi-piece payloads
  /// across Repo 1, Repo 2 (bit-flipped), and Repo 3 (healthy), forget Repo 1, replace corrupt
  /// Repo 1, reopen, and also verify exact `forget_by_offset_range` count on an in-record
  /// duplicate payload.
  /// Expect: corrupt Repo 2 alternate `P` (and `B`) rows are skipped and cleaned, healthy Repo 3
  /// is promoted and reads cleanly live and after reopen, and `forget_by_offset_range` returns the
  /// exact modified `P`-row count without double-counting.
  #[test]
  fn sim_r7_b3_corrupt_alternate_payload_skipped_and_range_count_exact() {
    assert_r7_b3_skips_corrupt_alternate_for_repo3(330, false);
    assert_r7_b3_skips_corrupt_alternate_for_repo3(331, true);
    assert_r7_b3_replace_corrupt_repo1_skips_corrupt_repo2_for_repo3();
    assert_r7_b3_forget_by_offset_range_exact_count();
  }

  /// Writes a single standing `G` row for `grant_id` into `rows`.
  fn put_sim_grant_row(rows: &mut ShardDb<SimFile>, grant_id: u64) {
    let mut gkey = [0u8; super::super::GRANT_KEY_BYTES];
    super::super::put(&mut gkey, 0, &[super::super::GRANTS]);
    super::super::put(&mut gkey, super::super::AFTER_TAG, &grant_id.to_be_bytes());
    rows
      .put(&gkey, &[0u8; super::super::GRANT_VALUE_BYTES])
      .unwrap();
  }

  /// Round-7 Blocker 4 Case A & Case B helper: builds a sealed log with `rec0`/`rec1` under
  /// `grant_a` and `rec2` under `rec2_grant`, rebuilds `rows` under single `grant_b`, optionally
  /// forgets `seq=3` (Case A) or corrupts `rec2` (Case B) alongside `preamble + rec0`, and checks
  /// `prepare_damaged_preamble_log` repairs cleanly and recovers `rec1`.
  fn assert_r7_b4_copied_store_recovery(
    seed: u64,
    rec2_grant: u64,
    forget_rec2: bool,
    corrupt_rec2: bool,
  ) {
    let seal = [0x7Du8; SEAL_BYTES];
    let (grant_a, grant_b) = (7u64, 99u64);
    let (config, trunk) = sim_db_config();
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let log_file = sim_file(seed);
    log_file
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_file.sync_data().unwrap();
    let mut log = ChangesetLog::recover_sealed(log_file, start, seal, |_, _| {}).unwrap();
    let r0 = append_sim_with_grant(&mut log, 1, grant_a, b"copied rec0 under grant A");
    let r1 = append_sim_with_grant(&mut log, 2, grant_a, b"copied rec1 under grant A");
    let r2 = append_sim_with_grant(&mut log, 3, rec2_grant, b"copied rec2");
    let end = log.end();

    let mut rows = ShardDb::create(sim_file(seed + 1_000), config, 1 << 20, trunk).unwrap();
    rows.put(&[super::super::SEAL_ROW], &seal).unwrap();
    put_sim_grant_row(&mut rows, grant_b);
    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    for loc in [&r0, &r1, &r2] {
      super::super::put_rows_from_log(
        &mut rows,
        log.file(),
        (end, &seal, config.page_size),
        loc,
        (&mut value, &mut buf),
        None,
        (&mut skipped, &mut super::super::StoreIndexState::default()),
      )
      .unwrap();
    }
    if forget_rec2 {
      forget_and_checkpoint(
        &mut rows,
        &log,
        (1, 3),
        config.page_size,
        (
          &mut value,
          &mut buf,
          &mut super::super::StoreIndexState::default(),
        ),
      )
      .unwrap();
      // Remove `C(1, 2)` hint as well so verification must succeed through `resync_from`.
      rows.delete(&super::super::changeset_key(1, 2)).unwrap();
    }
    rows.checkpoint(end).unwrap();

    let damaged_log = log.into_file();
    damaged_log
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    damaged_log
      .inject(Fault::BitFlip {
        offset: r0.offset + 12,
        bit: 0,
        stored: true,
      })
      .unwrap();
    if corrupt_rec2 {
      damaged_log
        .inject(Fault::BitFlip {
          offset: r2.offset + 12,
          bit: 0,
          stored: true,
        })
        .unwrap();
    }

    let repaired =
      prepare_damaged_preamble_log(damaged_log, Some((rows, end, config.page_size))).unwrap();
    assert_eq!(repaired.seal, seal);
    assert!(repaired.repair_preamble);
    assert_eq!(
      inspect_log_file(&repaired.log_file).unwrap(),
      LogHead::DamagedPreamble,
      "preamble repair must be deferred until after log replay"
    );
    super::super::write_seal_preamble(&repaired.log_file, &repaired.seal).unwrap();
    assert_eq!(
      inspect_log_file(&repaired.log_file).unwrap(),
      LogHead::Sealed(crate::log::Seal(seal))
    );
  }

  /// Round-7 Blocker 4 (`SimFile` oracle): Do: test copied+rebuilt stores with single `G[grant_B]`
  /// in `rows` while `changesets` holds records written under `grant_A`:
  /// - Case A: `seq=3` forgotten and `preamble + rec0` flipped (resyncing onto `rec1` under `grant_A`),
  /// - Case B: `rec0`/`rec1` under `grant_A`, `rec2` under `grant_B`, `preamble + rec0 + rec2` flipped.
  ///
  /// Expect: both cases authenticate `rec1` via the 256-bit keyed BLAKE3 `seal`, repair the
  /// preamble cleanly, and never falsely refuse due to a single-grant filter mismatch.
  #[test]
  fn sim_r7_b4_copied_rebuilt_store_preamble_repair_recovers_prior_grant_records() {
    assert_r7_b4_copied_store_recovery(340, 7, true, false);
    assert_r7_b4_copied_store_recovery(341, 99, false, true);
  }

  /// Round-7 Suggestion 1 (`SimFile` oracle): Do: create a Mantle `ShardDb` with `max_extents = 4`
  /// vs `max_extents = 5`, insert the initial `S`, `P`, `B`, `G` rows written by `Store::open`,
  /// and run the initial `checkpoint`.
  /// Expect: `max_extents = 4` hits Mantle `LimitExceeded` while `max_extents = 5` succeeds
  /// cleanly, matching the derived `MIN_STORE_EXTENTS = 5`.
  #[test]
  fn sim_r7_s1_mantle_create_and_initial_checkpoint_needs_five_extents() {
    let trunk = TrunkConfig {
      fanout: 8,
      leaf_entries: 1024,
    };
    let attempt = |seed: u64, max_extents: u64| {
      let config = Config {
        page_size: MIN_PAGE,
        extent_pages: 32,
        max_extents,
      };
      let mut rows = ShardDb::create(sim_file(seed), config, 1 << 20, trunk)?;
      rows.put(&[super::super::SEAL_ROW], &[0x42u8; SEAL_BYTES])?;
      rows.put(&[super::super::CONTENTS], &[])?;
      rows.put(&[super::super::BLOCK_DIGESTS], &[])?;
      put_sim_grant_row(&mut rows, 7);
      rows.checkpoint(to_u64(SEAL_PREAMBLE_BYTES))
    };
    assert!(matches!(
      attempt(350, 4),
      Err(mantle_engine::error::Error::LimitExceeded { .. })
    ));
    assert!(attempt(351, 5).is_ok());
  }

  /// Builds a checkpointed seal-less `ShardDb` (`applied == 0`, no `S` row) containing a single
  /// ghost `(key, value)` row, and verifies BOTH `prepare_sealed_log` and `prepare_empty_log`
  /// refuse `Corrupt("a store seal mismatch")` without mutating `rows`.
  fn assert_sealless_applied_zero_ghost_refused(seed: u64, ghost_key: &[u8], ghost_val: &[u8]) {
    let (config, trunk) = sim_db_config();
    let seal = [0x88u8; SEAL_BYTES];
    let mut sealless = ShardDb::create(sim_file(seed + 1_000), config, 1 << 20, trunk).unwrap();
    sealless.put(ghost_key, ghost_val).unwrap();
    sealless.checkpoint(0).unwrap();
    let IntoFile::Finished {
      file: rows_file,
      result,
    } = sealless.into_file()
    else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    let image_before = rows_file.durable_image().unwrap();

    // Sealed log + seal-less applied==0 rows with ghost row -> refused without mutation.
    let log_sealed = sim_file(seed);
    log_sealed
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_sealed.sync_data().unwrap();
    let (opened_rows, applied) = ShardDb::open(rows_file, config, 1 << 20, trunk).unwrap();
    assert_eq!(applied, 0);
    let refused_sealed =
      prepare_sealed_log(log_sealed, seal, (opened_rows, applied, config.page_size));
    assert!(matches!(
      refused_sealed,
      Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")))
    ));

    // Empty log + seal-less applied==0 rows with ghost row -> refused without mutation.
    let copy = sim_file(seed + 2_000);
    copy.write_all_at(&image_before, 0).unwrap();
    copy.sync_data().unwrap();
    let (opened_rows_2, applied_2) = ShardDb::open(copy, config, 1 << 20, trunk).unwrap();
    let refused_empty = prepare_empty_log(
      sim_file(seed + 3_000),
      (opened_rows_2, applied_2, config.page_size),
    );
    assert!(matches!(
      refused_empty,
      Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")))
    ));
  }

  /// Round-7 Suggestion 2 (`SimFile` oracle): Do: pair a seal-less `rows` checkpointed at
  /// `applied == 0` carrying a ghost row in each indexed table (`C`, `P`, `B`, `T`, `K`, `H`, `I`)
  /// with both a sealed `FORMAT = 3` log (`prepare_sealed_log`) and an empty log (`prepare_empty_log`).
  /// Expect: every table is refused with `Corrupt("a store seal mismatch")` without mutating disk.
  #[test]
  fn sim_r7_s2_sealless_applied_zero_with_ghost_rows_refused_without_mutation() {
    let tid = [0x11u8; 32];
    let ghosts: &[(&[u8], &[u8])] = &[
      (
        &super::super::changeset_key(1, 1),
        &[0u8; super::super::VALUE_BYTES],
      ),
      (
        &super::super::content_key(&tid),
        &[0u8; super::super::CONTENT_VALUE_BYTES],
      ),
      (&block_key(48, 0), &tid),
      (&raw_text_row_key(1, &tid), &[0u8; 16]),
      (&raw_seq_row_key(b'K', 1, &tid, 1), &[]),
      (&raw_seq_row_key(b'H', 1, &tid, 1), &tid),
      (&raw_tool_row_key(1, b"a.txt", b"n1"), &[0u8; 16]),
    ];
    for (idx, &(key, val)) in ghosts.iter().enumerate() {
      assert_sealless_applied_zero_ghost_refused(360 + to_u64(idx), key, val);
    }
  }

  /// Round-8 Blocker 2 Case A (A-946, `SimFile` oracle): Do: land a changeset carrying `[Payload,
  /// Texts]`, rewrite `Texts`'s `S_KIND` byte with a 4-bit flip from `0x99` (`Texts`) to `0x55`
  /// (`Work`), verify `sections_of` immediately refuses `Corrupt("a section's head")`, then call
  /// `forget_changeset`, reopen, and retry `forget_changeset`.
  /// Expect: `S_TAG` catches the 4-bit `0x99 -> 0x55` rewrite immediately so `forget_changeset`
  /// falls back to `forget_corrupt_record`, leaving ZERO leaked `C`/`P`/`B`/`T`/`H`/`I`/`K` rows
  /// both live and after reopen, and retry returns `Ok(0)`.
  #[test]
  fn sim_r8_b1_case_a_texts_4bit_rewrite_to_work_cleans_all_rows_on_forget() {
    let txt = b"r8-b1-case-a-4bit-texts-to-work".to_vec();
    let tid = *blake3::hash(&txt).as_bytes();
    let path_hash = *blake3::hash(b"a.txt").as_bytes();
    let (p1, e1) = make_text_fixture(&txt, PIECE_BYTES + 1_024, 0x51, b"n1");
    let pid1 = *blake3::hash(&p1).as_bytes();

    let mut rows = create_sim_rows(1370);
    let mut log = sealed_sim_log(370);
    let l1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));
    let secs = log.sections(&l1).unwrap();
    let pay_off = secs[0].offset;
    let texts_head = secs[1].offset - to_u64(SECTION_HEAD_BYTES);
    // 4-bit rewrite: Texts (0x99) -> Work (0x55).
    log.file().write_all_at(&[0x55], texts_head).unwrap();
    log.file().sync_data().unwrap();

    let row = super::super::changeset_row(&mut rows, &super::super::changeset_key(1, 1))
      .unwrap()
      .unwrap();
    let seal = log.seal();
    assert!(matches!(
      super::super::sections_of(log.file(), log.end(), &seal, &row),
      Err(StoreError::Log(LogError::Corrupt("a section's head")))
    ));

    let (mut value, mut buf) = (Vec::new(), Vec::new());
    let forgot = forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    assert!(forgot > 0);
    assert_eq!(
      forget_and_checkpoint(
        &mut rows,
        &log,
        (1, 1),
        MIN_PAGE,
        (
          &mut value,
          &mut buf,
          &mut super::super::StoreIndexState::default()
        ),
      )
      .unwrap(),
      0
    );
    let (mut reopened, _) = reopen_sim_rows(rows);
    let absent = [
      super::super::changeset_key(1, 1).to_vec(),
      super::super::content_key(&pid1).to_vec(),
      block_key(pay_off, 0).to_vec(),
      block_key(pay_off, 1).to_vec(),
      raw_text_row_key(1, &tid),
      raw_tool_row_key(1, b"a.txt", b"n1"),
      raw_seq_row_key(b'K', 1, &tid, 1),
      raw_seq_row_key(b'H', 1, &path_hash, 1),
    ];
    for key in absent {
      assert!(
        !reopened.get(&key, &mut value).unwrap(),
        "R8 B1 Case A: leaked row {key:?} survived forget after 0x99->0x55 rewrite"
      );
    }
  }

  /// Exercises R8 Blocker 2 Case B1 (`replace = false`: `forget`) and Case B2 (`replace = true`:
  /// `put_changeset_counted`): rewrites Repo 1's `Payload` `S_KIND` from `0x33` to `0x55` (`Work`)
  /// alongside a payload bit-flip while healthy sibling Repo 2 shares the same multi-piece payload.
  fn assert_r8_b1_payload_4bit_rewrite_protects_sibling(seed: u64, replace: bool) {
    let shared = pattern_bytes(PIECE_BYTES + 1_024, 37, 3);
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let r1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"r1", &shared));
    let r2 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"r2", &shared));
    let o1 = log.sections(&r1).unwrap()[1].offset;
    let o2 = log.sections(&r2).unwrap()[1].offset;
    // 4-bit rewrite: Payload (0x33) -> Work (0x55), plus payload body flip.
    log
      .file()
      .write_all_at(&[0x55], o1 - to_u64(SECTION_HEAD_BYTES))
      .unwrap();
    log.file().sync_data().unwrap();
    log
      .file()
      .inject(Fault::BitFlip {
        offset: o1 + 16,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    if replace {
      let r1_v2 = append_sim(&mut log, 1, b"r8-b1-case-b2-replacement");
      let seal = log.seal();
      put_changeset_counted(
        &mut rows,
        log.file(),
        (log.end(), &seal, MIN_PAGE),
        &r1_v2,
        &mut value,
        &mut skipped,
      )
      .unwrap();
      assert_eq!(skipped, 1);
      rows.checkpoint(log.end()).unwrap();
    } else {
      forget_and_checkpoint(
        &mut rows,
        &log,
        (1, 1),
        MIN_PAGE,
        (
          &mut value,
          &mut buf,
          &mut super::super::StoreIndexState::default(),
        ),
      )
      .unwrap();
    }
    let label = if replace { "Case B2" } else { "Case B1" };
    assert_b2_sibling_promoted(&log, &mut rows, &shared, (o1, o2), label);
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_b2_sibling_promoted(&log, &mut reopened, &shared, (o1, o2), "reopened");
  }

  /// Round-8 Blocker 2 Cases B1 & B2 (A-946, `SimFile` oracle): Do: rewrite Repo 1's `Payload`
  /// `S_KIND` with a 4-bit flip `0x33 -> 0x55` (`Work`) while healthy sibling Repo 2 shares the
  /// payload, then run `forget_changeset` (B1) and `put_changeset_counted` replace (B2).
  /// Expect: `S_TAG` catches the rewrite immediately; corrupt Repo 1 `P`/`B` rows are cleaned;
  /// healthy sibling Repo 2 is promoted and reads cleanly live and after reopen.
  #[test]
  fn sim_r8_b1_cases_b1_and_b2_payload_4bit_rewrite_to_work_protects_sibling() {
    assert_r8_b1_payload_4bit_rewrite_protects_sibling(371, false);
    assert_r8_b1_payload_4bit_rewrite_protects_sibling(372, true);
  }

  /// Appends a changeset with `[Payload]` for `(repo, seq)` to `log` WITHOUT indexing its rows.
  fn append_unapplied_payload(
    log: &mut ChangesetLog<SimFile>,
    (repo, seq): (u128, u64),
    payload: &[u8],
  ) -> crate::log::Located {
    let mut rec = log
      .begin(Header {
        tool: Tool::Git,
        repository: repo,
        sequence: seq,
        judged_over: 0,
        grant: 7,
        work: seq,
        time_ns: seq,
        sections: 1,
      })
      .unwrap();
    rec
      .section(SectionKind::Payload, to_u64(payload.len()))
      .unwrap();
    rec.piece(payload).unwrap();
    rec.commit().unwrap()
  }

  /// Round-8 Blocker 3 Case A helper (`multi = false` single-piece, `multi = true` multi-piece):
  /// lands `loc1` (Repo 1, seq=1, shared), commits `loc2` (Repo 1, seq=1 replacement) unapplied,
  /// lands `loc3` (Repo 2, seq=1, shared) past `loc2`, then applies `loc2` with `log.end()`.
  fn assert_sim_r8_b2_case_a_preserves_later_sibling_payload(seed: u64, multi: bool) {
    let shared = if multi {
      pattern_bytes(PIECE_BYTES + 4_096, 61, 3)
    } else {
      pattern_bytes(4_096, 53, 7)
    };
    let shared_id = *blake3::hash(&shared).as_bytes();
    let mut rows = create_sim_rows(seed + 1_000);
    let mut log = sealed_sim_log(seed);
    let seal = log.seal();
    let _loc1 = append_and_put_record_and_payload(&mut log, &mut rows, (1, 1), (b"r1-v1", &shared));
    let loc2 = append_unapplied_payload(&mut log, (1, 1), b"r1-v2-replacement");
    let loc3 = append_and_put_record_and_payload(&mut log, &mut rows, (2, 1), (b"r2-ok", &shared));
    assert!(loc3.offset > loc2.offset);
    let o3 = log.sections(&loc3).unwrap()[1].offset;

    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &loc2,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    assert_eq!(
      skipped, 0,
      "healthy Repo 2 at loc3 > loc2 must not look corrupt"
    );
    let verify_repo2 = |rows: &mut ShardDb<SimFile>, stage: &str| {
      let mut val = Vec::new();
      assert!(
        rows
          .get(&super::super::content_key(&shared_id), &mut val)
          .unwrap(),
        "{stage}: Repo 2 primary P row must survive"
      );
      assert_eq!(
        super::super::decode_content(&val),
        Some((o3, to_u64(shared.len()))),
        "{stage}: primary P must point to Repo 2 at loc3"
      );
      let mut metrics = PieceMetrics::default();
      let (got, _) = read_sim_all_pieces(
        &log,
        rows,
        &mut metrics,
        &shared,
        (o3, to_u64(shared.len())),
        0,
      )
      .unwrap();
      assert_eq!(got, shared, "{stage}: Repo 2 verified bytes");
    };
    verify_repo2(&mut rows, "live after replace");
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    verify_repo2(&mut rows, "live after forget");
    let (mut reopened, _) = reopen_sim_rows(rows);
    verify_repo2(&mut reopened, "reopened");
  }

  /// Round-8 Blocker 3 Cases A & B (A-946, `SimFile` oracle): Do: commit `loc1` (repo 1, seq 1),
  /// commit unapplied `loc2` (repo 1, seq 1 replacement), land & index `loc3 > loc2` (Case A:
  /// sibling Repo 2 single-piece & multi-piece payload; Case B: repo 1 seq 2 keeper of text `X`),
  /// then apply `loc2` via `put_rows_from_log` (`put_changeset_counted`) with `log.end()`, forget
  /// `(1, 1)`, and reopen.
  /// Expect: zero false corrupt-row skips; Repo 2's healthy payload and `seq=2`'s healthy `T`/`I`
  /// rows survive replacement, `forget`, and reopen intact.
  #[test]
  fn sim_r8_b2_put_changeset_true_end_preserves_later_sibling_and_keeper() {
    assert_sim_r8_b2_case_a_preserves_later_sibling_payload(380, false);
    assert_sim_r8_b2_case_a_preserves_later_sibling_payload(381, true);

    // Case B: healthy seq=2 keeper at loc3 > loc2 survives replacement of seq=1 at loc2.
    let txt_x = b"r8-b2-case-b-shared-keeper-text".to_vec();
    let txt_y = b"r8-b2-case-b-replacement-text".to_vec();
    let (p1, e1) = make_text_fixture(&txt_x, 512, 0x11, b"tool-x");
    let (p2, e2) = make_text_fixture(&txt_y, 512, 0x22, b"tool-y");
    let (p3, e3) = make_text_fixture(&txt_x, 512, 0x33, b"tool-x");
    let pid3 = *blake3::hash(&p3).as_bytes();
    let mut rows = create_sim_rows(1382);
    let mut log = sealed_sim_log(382);
    let seal = log.seal();
    let _loc1 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 1), (&p1, e1));

    // Commit loc2 (seq=1 replacement) WITHOUT applying its rows yet.
    let t2 = texts::encode(&[e2]);
    let mut rec2 = log
      .begin(Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 7,
        work: 2,
        time_ns: 2,
        sections: 2,
      })
      .unwrap();
    rec2
      .section(SectionKind::Payload, to_u64(p2.len()))
      .unwrap();
    rec2.piece(&p2).unwrap();
    rec2.section(SectionKind::Texts, to_u64(t2.len())).unwrap();
    rec2.piece(&t2).unwrap();
    let loc2 = rec2.commit().unwrap();

    // Land & index loc3 (seq=2 keeper of txt_x) past loc2.
    let loc3 = append_and_put_payload_and_texts(&mut log, &mut rows, (1, 2), (&p3, e3));
    assert!(loc3.offset > loc2.offset);

    let (mut value, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &loc2,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    assert_eq!(skipped, 0);
    assert_text_row_and_payload_readable(&log, &mut rows, &txt_x, 2, &pid3, "B2 Case B live");
    assert!(
      rows
        .get(&raw_tool_row_key(1, b"a.txt", b"tool-x"), &mut value)
        .unwrap(),
      "B2 Case B: tool I row must survive for seq=2"
    );
    forget_and_checkpoint(
      &mut rows,
      &log,
      (1, 1),
      MIN_PAGE,
      (
        &mut value,
        &mut buf,
        &mut super::super::StoreIndexState::default(),
      ),
    )
    .unwrap();
    let (mut reopened, _) = reopen_sim_rows(rows);
    assert_text_row_and_payload_readable(&log, &mut reopened, &txt_x, 2, &pid3, "B2 Case B reopen");
    assert!(
      reopened
        .get(&raw_tool_row_key(1, b"a.txt", b"tool-x"), &mut value)
        .unwrap(),
      "B2 Case B: tool I row must survive reopen"
    );
  }

  /// Builds a checkpointed `ShardDb` at `applied == 0` holding BOTH the matching `SEAL_ROW` (`S`)
  /// AND one ghost `(ghost_key, ghost_val)` row, then checks `prepare_sealed_log`,
  /// `prepare_empty_log`, and `prepare_damaged_preamble_log` all refuse without mutating files.
  fn assert_s_plus_ghost_at_applied_zero_refused(seed: u64, ghost_key: &[u8], ghost_val: &[u8]) {
    let (config, trunk) = sim_db_config();
    let seal = [0x99u8; SEAL_BYTES];
    let mut db = ShardDb::create(sim_file(seed + 1_000), config, 1 << 20, trunk).unwrap();
    db.put(&[super::super::SEAL_ROW], &seal).unwrap();
    db.put(ghost_key, ghost_val).unwrap();
    db.checkpoint(0).unwrap();
    let IntoFile::Finished {
      file: rows_file,
      result,
    } = db.into_file()
    else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    let rows_image = rows_file.durable_image().unwrap();
    let preamble = encode_seal_preamble(&seal);

    // 1. sealed_log: refused without mutation.
    let log_sealed = sim_file(seed);
    log_sealed.write_all_at(&preamble, 0).unwrap();
    log_sealed.sync_data().unwrap();
    let (rows_1, applied_1) = ShardDb::open(rows_file, config, 1 << 20, trunk).unwrap();
    assert_eq!(applied_1, 0);
    assert!(matches!(
      prepare_sealed_log(log_sealed, seal, (rows_1, applied_1, config.page_size)),
      Err(StoreError::Log(LogError::Corrupt(
        "a store with data rows at applied zero"
      )))
    ));

    // 2. empty_log: refused before writing any preamble bytes.
    let copy_2 = sim_file(seed + 2_000);
    copy_2.write_all_at(&rows_image, 0).unwrap();
    copy_2.sync_data().unwrap();
    let (rows_2, applied_2) = ShardDb::open(copy_2, config, 1 << 20, trunk).unwrap();
    let empty_log = sim_file(seed + 3_000);
    assert!(matches!(
      prepare_empty_log(empty_log, (rows_2, applied_2, config.page_size)),
      Err(StoreError::Log(LogError::Corrupt(
        "a store with data rows at applied zero"
      )))
    ));

    // 3. damaged_preamble_log: refused before repairing preamble.
    let copy_3 = sim_file(seed + 4_000);
    copy_3.write_all_at(&rows_image, 0).unwrap();
    copy_3.sync_data().unwrap();
    let (rows_3, applied_3) = ShardDb::open(copy_3, config, 1 << 20, trunk).unwrap();
    let damaged_log = sim_file(seed + 5_000);
    let mut bad_preamble = preamble;
    bad_preamble[4] ^= 0x01;
    damaged_log.write_all_at(&bad_preamble, 0).unwrap();
    damaged_log.sync_data().unwrap();
    assert!(matches!(
      prepare_damaged_preamble_log(damaged_log, Some((rows_3, applied_3, config.page_size))),
      Err(StoreError::Log(LogError::Corrupt(
        "a store with data rows at applied zero"
      )))
    ));
  }

  /// Round-8 Probe #3 (A-946, `SimFile` oracle): Do: pair a `rows` checkpointed at `applied == 0`
  /// holding BOTH the matching `S` (`SEAL_ROW`) AND one ghost row across EVERY data/unknown family
  /// (`C`, `P` primary, `P` alternate, `B`, `T`, `K`, `H`, `I`, `G`, bare `[P]`, bare `[B]`,
  /// unknown `X`) with `sealed_log`, `empty_log`, and `damaged_preamble_log`; also verify a clean
  /// `S`-only `rows` at `applied == 0` still opens cleanly.
  /// Expect: every `S+ghost` combination refuses `Corrupt("a store with data rows at applied zero")`
  /// without mutating disk, while clean `S`-only `rows` opens cleanly.
  #[test]
  fn sim_r8_probe3_s_plus_ghost_at_applied_zero_refused_across_all_families() {
    let tid = [0x22u8; 32];
    let mut p_alt = super::super::content_key(&tid).to_vec();
    p_alt.extend_from_slice(&48u64.to_be_bytes());
    let mut g_key = [0u8; super::super::GRANT_KEY_BYTES];
    super::super::put(&mut g_key, 0, &[super::super::GRANTS]);
    super::super::put(&mut g_key, super::super::AFTER_TAG, &7u64.to_be_bytes());
    let ghosts: &[(&[u8], &[u8])] = &[
      (
        &super::super::changeset_key(1, 1),
        &[0u8; super::super::VALUE_BYTES],
      ),
      (
        &super::super::content_key(&tid),
        &[0u8; super::super::CONTENT_VALUE_BYTES],
      ),
      (&p_alt, &[]),
      (&block_key(48, 0), &tid),
      (&raw_text_row_key(1, &tid), &[0u8; 16]),
      (&raw_seq_row_key(b'K', 1, &tid, 1), &[]),
      (&raw_seq_row_key(b'H', 1, &tid, 1), &tid),
      (&raw_tool_row_key(1, b"a.txt", b"n1"), &[0u8; 16]),
      (&g_key, &[0u8; super::super::GRANT_VALUE_BYTES]),
      (&[super::super::CONTENTS], &[]),
      (&[super::super::BLOCK_DIGESTS], &[]),
      (b"Xunknown-ghost", b"payload"),
    ];
    for (idx, &(key, val)) in ghosts.iter().enumerate() {
      assert_s_plus_ghost_at_applied_zero_refused(400 + to_u64(idx), key, val);
    }

    // Control: matching `S`-only `rows` at `applied == 0` succeeds in both sealed and empty modes.
    let (config, trunk) = sim_db_config();
    let seal = [0x99u8; SEAL_BYTES];
    let mut clean_a = ShardDb::create(sim_file(450), config, 1 << 20, trunk).unwrap();
    clean_a.put(&[super::super::SEAL_ROW], &seal).unwrap();
    let log_a = sim_file(451);
    log_a.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
    log_a.sync_data().unwrap();
    assert!(prepare_sealed_log(log_a, seal, (clean_a, 0, config.page_size)).is_ok());

    let mut clean_b = ShardDb::create(sim_file(452), config, 1 << 20, trunk).unwrap();
    clean_b.put(&[super::super::SEAL_ROW], &seal).unwrap();
    assert!(prepare_empty_log(sim_file(453), (clean_b, 0, config.page_size)).is_ok());
  }

  /// Counting `BlockFile` wrapper proving `commit_open_landing_in` performs ZERO log read-back
  /// during multi-piece `commit_landing`.
  #[derive(Debug)]
  struct CountingBlockFile<F: BlockFile> {
    inner: F,
    reads: std::cell::Cell<u64>,
  }

  impl<F: BlockFile> CountingBlockFile<F> {
    fn new(inner: F) -> Self {
      Self {
        inner,
        reads: std::cell::Cell::new(0),
      }
    }

    fn reads(&self) -> u64 {
      self.reads.get()
    }
  }

  impl<F: BlockFile> BlockFile for CountingBlockFile<F> {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), hyper_block::DiskError> {
      self.reads.set(self.reads.get().saturating_add(1));
      self.inner.read_exact_at(buf, offset)
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), hyper_block::DiskError> {
      self.inner.write_all_at(buf, offset)
    }

    fn sync_data(&self) -> Result<(), hyper_block::DiskError> {
      self.inner.sync_data()
    }

    fn len(&self) -> Result<u64, hyper_block::DiskError> {
      self.inner.len()
    }

    fn layout_block(&self) -> hyper_block::buf::Alignment {
      self.inner.layout_block()
    }

    fn alignment(&self) -> hyper_block::buf::Alignment {
      self.inner.alignment()
    }
  }

  /// Builds a real damaged-preamble `SimFile` log image carrying one committed record under `seal`.
  fn build_sim_damaged_preamble_log(seed: u64, seal: [u8; SEAL_BYTES]) -> Vec<u8> {
    let preamble = encode_seal_preamble(&seal);
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let log_sim = sim_file(seed);
    log_sim.write_all_at(&preamble, 0).unwrap();
    log_sim.sync_data().unwrap();
    let mut log = ChangesetLog::recover_sealed(log_sim, start, seal, |_, _| {}).unwrap();
    let _ = append_sim(&mut log, 1, b"valid-record-0");
    let file = log.into_file();
    file
      .inject(Fault::BitFlip {
        offset: 4,
        bit: 0,
        stored: true,
      })
      .unwrap();
    file.durable_image().unwrap()
  }

  /// Builds a `SimFile` `rows` image checkpointed at `applied` carrying matching `S` + ghost `C`/`P`/`B`.
  fn build_sim_mid_preamble_rows(seed: u64, seal: &[u8; SEAL_BYTES], applied: u64) -> Vec<u8> {
    let (config, trunk) = sim_db_config();
    let mut db = ShardDb::create(sim_file(seed), config, 1 << 20, trunk).unwrap();
    db.put(&[super::super::SEAL_ROW], seal).unwrap();
    db.put(&super::super::changeset_key(999, 1), &[0u8; VALUE_BYTES])
      .unwrap();
    db.put(&[super::super::CONTENTS], &[]).unwrap();
    db.put(&[super::super::BLOCK_DIGESTS], &[]).unwrap();
    db.checkpoint(applied).unwrap();
    let IntoFile::Finished { file, result } = db.into_file() else {
      panic!("rows must close cleanly");
    };
    result.unwrap();
    file.durable_image().unwrap()
  }

  /// Asserts `prepare_sealed_log` or `prepare_damaged_preamble_log` refuses mid-preamble `applied`.
  fn assert_sim_mid_preamble_refused(
    seed: u64,
    seal: [u8; SEAL_BYTES],
    applied: u64,
    is_damaged: bool,
    (log_bytes, rows_image): (&[u8], &[u8]),
  ) {
    let (config, trunk) = sim_db_config();
    let log_sim = sim_file(seed);
    log_sim.write_all_at(log_bytes, 0).unwrap();
    log_sim.sync_data().unwrap();
    let rows_sim = sim_file(seed + 1);
    rows_sim.write_all_at(rows_image, 0).unwrap();
    rows_sim.sync_data().unwrap();
    let (rows_db, opened_applied) = ShardDb::open(rows_sim, config, 1 << 20, trunk).unwrap();
    assert_eq!(opened_applied, applied);
    let res = if is_damaged {
      prepare_damaged_preamble_log(log_sim, Some((rows_db, opened_applied, config.page_size)))
    } else {
      prepare_sealed_log(log_sim, seal, (rows_db, opened_applied, config.page_size))
    };
    assert!(
      matches!(
        res,
        Err(StoreError::Log(LogError::Corrupt(
          "a checkpoint offset inside the store seal preamble"
        )))
      ),
      "applied={applied} damaged={is_damaged}: unexpected {:?}",
      res.err()
    );
  }

  /// Round-1 Blocker (`[P2]`, `SimFile` oracle): Do: construct a `rows` checkpointed at impossible
  /// mid-preamble offsets `applied = 1` and `applied = SEAL_PREAMBLE_BYTES - 1` carrying matching
  /// `SEAL_ROW` + ghost `C`/`P`/`B` rows, and call both `prepare_sealed_log` and
  /// `prepare_damaged_preamble_log`.
  /// Expect: every case refuses `Corrupt("a checkpoint offset inside the store seal preamble")`
  /// with both `changesets` and `rows` durable images byte-identical (zero mutation).
  #[test]
  fn sim_r1_p2_refuses_mid_preamble_applied_on_sealed_and_damaged_preamble() {
    let seal = [0x5Au8; SEAL_BYTES];
    let preamble = encode_seal_preamble(&seal);
    let dmg_log_bytes = build_sim_damaged_preamble_log(460, seal);

    for (idx, applied) in [1u64, to_u64(SEAL_PREAMBLE_BYTES - 1)]
      .into_iter()
      .enumerate()
    {
      let rows_image = build_sim_mid_preamble_rows(461 + to_u64(idx), &seal, applied);
      assert_sim_mid_preamble_refused(
        470 + to_u64(idx * 4),
        seal,
        applied,
        false,
        (&preamble, &rows_image),
      );
      assert_sim_mid_preamble_refused(
        472 + to_u64(idx * 4),
        seal,
        applied,
        true,
        (&dmg_log_bytes, &rows_image),
      );
    }
  }

  /// Streams `payload_bytes` through `log` and `open_payloads` in non-`PIECE_BYTES`-aligned chunks.
  fn stream_misaligned_multipiece<F: BlockFile>(
    log: &mut ChangesetLog<F>,
    open_payloads: &mut super::super::OpenPayloads,
    seal: [u8; SEAL_BYTES],
    payload_bytes: &[u8],
  ) -> u64 {
    log
      .open_record(Header {
        tool: Tool::Git,
        repository: 77,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work: 1,
        time_ns: 1,
        sections: 1,
      })
      .unwrap();
    log
      .open_section(SectionKind::Payload, to_u64(payload_bytes.len()))
      .unwrap();
    let sec_offset = log.open_section_offset().unwrap();
    open_payloads
      .begin_section(
        SectionKind::Payload,
        sec_offset,
        to_u64(payload_bytes.len()),
        seal,
      )
      .unwrap();
    let mut pos = 0usize;
    for step in [0usize, 10_000, 50_000, 65_536, 5_500] {
      let end = (pos + step).min(payload_bytes.len());
      let slice = &payload_bytes[pos..end];
      log.open_piece(slice).unwrap();
      open_payloads.push_bytes(slice).unwrap();
      pos = end;
    }
    let tail = &payload_bytes[pos..];
    log.open_piece(tail).unwrap();
    open_payloads.push_bytes(tail).unwrap();
    sec_offset
  }

  /// Asserts `live_rows` and `replay_rows` carry byte-identical `P` and `B` rows for `payload_bytes`.
  fn assert_live_and_replay_rows_match<F: BlockFile>(
    log: &ChangesetLog<F>,
    live_rows: &mut ShardDb<F>,
    replay_rows: &mut ShardDb<F>,
    sec_offset: u64,
    payload_bytes: &[u8],
  ) {
    let id = *blake3::hash(payload_bytes).as_bytes();
    let (mut live_p, mut replay_p) = (Vec::new(), Vec::new());
    let p_present = (
      live_rows
        .get(&super::super::content_key(&id), &mut live_p)
        .unwrap(),
      replay_rows
        .get(&super::super::content_key(&id), &mut replay_p)
        .unwrap(),
    );
    assert_eq!((p_present, live_p), ((true, true), replay_p));

    for block_idx in 0..3u64 {
      let key = block_key(sec_offset, block_idx);
      let (mut live_b, mut replay_b) = (Vec::new(), Vec::new());
      let present = (
        live_rows.get(&key, &mut live_b).unwrap(),
        replay_rows.get(&key, &mut replay_b).unwrap(),
      );
      assert_eq!(
        (present, live_b),
        ((true, true), replay_b),
        "B row {block_idx} must match replay"
      );
    }

    let mut metrics = PieceMetrics::default();
    let got = super::super::read_verified_span_with(
      log,
      live_rows,
      &mut metrics,
      &id,
      (sec_offset, to_u64(payload_bytes.len())),
      (0, to_u64(payload_bytes.len())),
    )
    .unwrap();
    assert_eq!(got, payload_bytes);
  }

  /// Round-1 Item 2 (`[P3]`, non-vacuity `CountingBlockFile` oracle): Do: stream a multi-piece
  /// `Payload` (`2 * PIECE_BYTES + 137` bytes) in non-`PIECE_BYTES`-aligned pieces through
  /// `open_record` / `open_section` / `open_piece` / `OpenPayloads` and commit via
  /// `commit_open_landing_in`, then index the exact same log record into a second `ShardDb` via
  /// replay (`put_rows_from_log(..., known = None)`).
  /// Expect: `commit_open_landing_in` performs ZERO `BlockFile::read_exact_at` calls (non-vacuous
  /// against replay which reads the log), and EVERY `B` row and `P` row matches replay
  /// byte-for-byte.
  #[test]
  fn sim_r1_p3_commit_landing_multipiece_performs_zero_log_readback_and_matches_replay() {
    let seal = [0x3Cu8; SEAL_BYTES];
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let raw = sim_file(480);
    raw.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
    raw.sync_data().unwrap();
    let (config, trunk) = sim_db_config();
    let mut log =
      ChangesetLog::recover_sealed(CountingBlockFile::new(raw), start, seal, |_, _| {}).unwrap();
    let mut live_rows = ShardDb::create(
      CountingBlockFile::new(sim_file(481)),
      config,
      1 << 20,
      trunk,
    )
    .unwrap();

    let payload_bytes = pattern_bytes(2 * PIECE_BYTES + 137, 43, 7);
    let mut open_payloads = super::super::OpenPayloads::default();
    let sec_offset =
      stream_misaligned_multipiece(&mut log, &mut open_payloads, seal, &payload_bytes);

    let reads_before_commit = log.file().reads();
    let (mut value, mut skipped, mut synced) = (Vec::new(), 0u64, 0u64);
    let mut pending = super::super::PendingBuffered::default();
    let mut applied_spans = super::super::AppliedSpans::new(log.durable_end());
    let located = super::super::commit_open_landing_in(
      &mut log,
      &mut live_rows,
      (&mut open_payloads, &mut pending, &mut applied_spans),
      crate::log::SyncPolicy::Sync,
      (MIN_PAGE, usize::MAX, usize::MAX),
      &mut value,
      (
        &mut skipped,
        &mut super::super::StoreIndexState::default(),
        &mut synced,
      ),
    )
    .unwrap();
    assert_eq!(
      log.file().reads(),
      reads_before_commit,
      "commit_landing of a multi-piece section must perform ZERO log read-back"
    );

    let mut replay_rows = ShardDb::create(
      CountingBlockFile::new(sim_file(482)),
      config,
      1 << 20,
      trunk,
    )
    .unwrap();
    let mut buf = Vec::new();
    let reads_before_replay = log.file().reads();
    super::super::put_rows_from_log(
      &mut replay_rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &located,
      (&mut value, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();
    assert!(
      log.file().reads() > reads_before_replay,
      "replay must non-vacuously read the multi-piece section from the log"
    );
    assert_live_and_replay_rows_match(
      &log,
      &mut live_rows,
      &mut replay_rows,
      sec_offset,
      &payload_bytes,
    );
  }

  /// Helper asserting `loc1`'s `C`, `P`, `B`, `K`, `H`, `I`, `T` rows are intact and readable.
  fn assert_loc1_rows_intact(
    rows: &mut ShardDb<SimFile>,
    log: &ChangesetLog<SimFile>,
    loc1: &crate::log::Located,
    payload1: &[u8],
    payload1_off: u64,
    text1_id: &super::super::Identity,
  ) {
    let mut val = Vec::new();
    let c_key = super::super::changeset_key(1, 1);
    let c_present = rows.get(&c_key, &mut val).unwrap();
    let c_row = super::super::decode_changeset(&c_key, &val).unwrap();
    let p1_id = *blake3::hash(payload1).as_bytes();
    let path1_hash = *blake3::hash(b"file1.txt").as_bytes();
    let all_present = (
      c_present,
      rows
        .get(&super::super::content_key(&p1_id), &mut val)
        .unwrap(),
      rows.get(&block_key(payload1_off, 0), &mut val).unwrap(),
      rows.get(&block_key(payload1_off, 1), &mut val).unwrap(),
      rows.get(&raw_text_row_key(1, text1_id), &mut val).unwrap(),
      rows
        .get(&raw_tool_row_key(1, b"file1.txt", b"tool1"), &mut val)
        .unwrap(),
      rows
        .get(&raw_seq_row_key(b'K', 1, text1_id, 1), &mut val)
        .unwrap(),
      rows
        .get(&raw_seq_row_key(b'H', 1, &path1_hash, 1), &mut val)
        .unwrap(),
    );
    assert_eq!(
      (all_present, c_row.offset, c_row.identity),
      (
        (true, true, true, true, true, true, true, true),
        loc1.offset,
        loc1.identity
      )
    );

    let mut metrics = PieceMetrics::default();
    let read_p1 = super::super::read_verified_span_with(
      log,
      rows,
      &mut metrics,
      &p1_id,
      (payload1_off, to_u64(payload1.len())),
      (0, to_u64(payload1.len())),
    )
    .unwrap();
    assert_eq!(read_p1, payload1);
  }

  /// Appends a changeset carrying one multi-piece `Payload` and one `Texts` entry referencing it.
  fn append_payload_and_text_changeset(
    log: &mut ChangesetLog<SimFile>,
    work: u64,
    payload: &[u8],
    (path, tool_id, text_len): (&[u8], &[u8], usize),
  ) -> (
    crate::log::Located,
    super::super::Identity,
    super::super::Identity,
  ) {
    let payload_id = *blake3::hash(payload).as_bytes();
    let text_id = *blake3::hash(&payload[..text_len]).as_bytes();
    let texts_bytes = crate::texts::encode(&[crate::texts::TextEntry {
      path: path.to_vec(),
      text: text_id,
      len: to_u64(text_len),
      base: None,
      place: crate::texts::Place {
        payload: payload_id,
        offset: 0,
        len: to_u64(text_len),
      },
      tool_id: tool_id.to_vec(),
      form: crate::texts::Form::Raw,
    }]);
    let mut app = log
      .begin(Header {
        tool: Tool::Git,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: 1,
        work,
        time_ns: work,
        sections: 2,
      })
      .unwrap();
    app
      .section(SectionKind::Payload, to_u64(payload.len()))
      .unwrap();
    app.piece(payload).unwrap();
    app
      .section(SectionKind::Texts, to_u64(texts_bytes.len()))
      .unwrap();
    app.piece(&texts_bytes).unwrap();
    (app.commit().unwrap(), payload_id, text_id)
  }

  /// Runs one corruption variant (`head`, `payload`, or `texts`) proving `put_rows_from_log`
  /// refuses corrupt `loc2` while keeping healthy `loc1` and all its rows intact.
  fn assert_sim_corrupt_replacement_preserves_loc1(case_idx: usize, corrupt_kind: &str) {
    let seal = [0x61u8; SEAL_BYTES];
    let start = to_u64(SEAL_PREAMBLE_BYTES);
    let log_sim = sim_file(490 + to_u64(case_idx * 2));
    log_sim
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_sim.sync_data().unwrap();
    let mut log = ChangesetLog::recover_sealed(log_sim, start, seal, |_, _| {}).unwrap();
    let mut rows = create_sim_rows(491 + to_u64(case_idx * 2));

    let payload1 = pattern_bytes(PIECE_BYTES + 1_024, 17, 3);
    let (loc1, _, text1_id) =
      append_payload_and_text_changeset(&mut log, 1, &payload1, (b"file1.txt", b"tool1", 64));
    let secs1 = log.sections(&loc1).unwrap();
    let (mut val, mut buf, mut skipped) = (Vec::new(), Vec::new(), 0u64);
    super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &loc1,
      (&mut val, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    )
    .unwrap();

    let payload2 = pattern_bytes(PIECE_BYTES + 512, 29, 5);
    let (loc2, payload2_id, _) =
      append_payload_and_text_changeset(&mut log, 2, &payload2, (b"file2.txt", b"tool2", 32));
    let secs2 = log.sections(&loc2).unwrap();
    let fault_offset = match corrupt_kind {
      "head" => secs2[0].offset - to_u64(crate::log::SECTION_HEAD_BYTES) + 2,
      "payload" => secs2[0].offset + to_u64(PIECE_BYTES) + 17,
      _ => secs2[1].offset + 4,
    };
    log
      .file()
      .inject(Fault::BitFlip {
        offset: fault_offset,
        bit: 0,
        stored: true,
      })
      .unwrap();

    let res = super::super::put_rows_from_log(
      &mut rows,
      log.file(),
      (log.end(), &seal, MIN_PAGE),
      &loc2,
      (&mut val, &mut buf),
      None,
      (&mut skipped, &mut super::super::StoreIndexState::default()),
    );
    assert!(
      matches!(res, Err(StoreError::Log(LogError::Corrupt(_)))),
      "case {corrupt_kind}: expected Corrupt, got {res:?}"
    );
    assert_loc1_rows_intact(
      &mut rows,
      &log,
      &loc1,
      &payload1,
      secs1[0].offset,
      &text1_id,
    );
    assert!(
      !rows
        .get(&super::super::content_key(&payload2_id), &mut val)
        .unwrap(),
      "case {corrupt_kind}: corrupt loc2 payload row must not be written"
    );
  }

  /// Round-1 Item 3 (`[P3]`, validate-before-mutate `SimFile` oracle): Do: index healthy `loc1`
  /// (Repo 1, seq=1) with a multi-piece `Payload` and a `Texts` section, then commit replacement
  /// `loc2` (Repo 1, seq=1), corrupt `loc2` in three distinct ways — (a) `S_TAG` head flip, (b)
  /// multi-piece `Payload` body flip, and (c) `Texts` body flip — and call `put_rows_from_log`
  /// for `loc2`.
  /// Expect: every case refuses `Err(StoreError::Log(LogError::Corrupt(_)))` while leaving healthy
  /// `loc1` and ALL its `C`/`P`/`B`/`T`/`I`/`K`/`H` rows completely intact and readable.
  #[test]
  fn sim_r1_p3_put_rows_from_log_corrupt_replacement_preserves_healthy_previous() {
    for (case_idx, corrupt_kind) in ["head", "payload", "texts"].into_iter().enumerate() {
      assert_sim_corrupt_replacement_preserves_loc1(case_idx, corrupt_kind);
    }
  }
}

/// Computes the SHA-256 digest of `bytes` via AWS-LC for zero-mutation file verification.
fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
  let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
  digest.as_ref().try_into().unwrap()
}

/// Round-8 Blocker 1 (A-946, real `Store::open` SHA-256 zero-mutation oracle): Do: create stores
/// with legacy `FORMAT = 1` (`SLCS`), prior `FORMAT = 2` (`SLSE`), and future `FORMAT = 4`
/// (`SLSE`), record SHA-256 of `changesets` before `Store::open`, call `Store::open`, and compare
/// SHA-256 and directory contents afterwards.
/// Expect: each foreign format refuses `LogError::UnsupportedFormat(1 | 2 | 3 | 5)` with SHA-256
/// identical `changesets` bytes and ZERO `rows` file created.
#[test]
fn r8_b1_format_4_refuses_v1_v2_v3_and_v5_leaving_sha256_identical() {
  let mut v1 = [0u8; HEADER_BYTES];
  v1[..4].copy_from_slice(b"SLCS");
  v1[4..6].copy_from_slice(&1u16.to_le_bytes());
  let v2 = encode_future_preamble(2, &[0x22u8; SEAL_BYTES]);
  let v3 = encode_future_preamble(3, &[0x33u8; SEAL_BYTES]);
  let v5 = encode_future_preamble(5, &[0x55u8; SEAL_BYTES]);
  for (label, bytes, expected) in [
    ("r8-fmt-v1", v1.as_slice(), 1u16),
    ("r8-fmt-v2", v2.as_slice(), 2u16),
    ("r8-fmt-v3", v3.as_slice(), 3u16),
    ("r8-fmt-v5", v5.as_slice(), 5u16),
  ] {
    let dir = ScratchDir::new(label);
    let log_path = dir.path().join(LOG_FILE);
    create_file_with(&log_path, bytes);
    let sha_before = sha256_bytes(&std::fs::read(&log_path).unwrap());
    let err = try_open_store(dir.path());
    assert!(
      matches!(err, Err(StoreError::Log(LogError::UnsupportedFormat(found))) if found == expected),
      "{label}: expected UnsupportedFormat({expected}), got {err:?}"
    );
    let sha_after = sha256_bytes(&std::fs::read(&log_path).unwrap());
    assert_eq!(sha_after, sha_before, "{label}: SHA-256 must not change");
    assert!(
      !dir.path().join(ROWS_FILE).exists(),
      "{label}: no rows created"
    );
  }
}

/// Round-8 Blocker 3 (A-946, real `Store` API oracle): Do: on a real `Store`, commit `loc1`
/// (Repo 1, seq=1) with a shared payload, commit `loc2` (Repo 1, seq=1 replacement) via `begin`
/// without calling `applied` yet, land `loc3` (Repo 2, seq=1, same payload) past `loc2`, then call
/// `store.applied(&loc2)`, `store.forget(1, 1)`, drop, and reopen; run for both single-piece and
/// multi-piece payloads.
/// Expect: `store.corrupt_rows_skipped() == 0` and Repo 2's payload stays intact and readable live,
/// after `forget`, and after reopen.
#[test]
fn r8_b2_store_applied_out_of_order_preserves_later_sibling_payload() {
  for (label, multi) in [("single", false), ("multi", true)] {
    let dir = ScratchDir::new(&format!("r8-b2-store-{label}"));
    let shared = if multi {
      pattern_bytes(PIECE_BYTES + 4_096, 67, 5)
    } else {
      pattern_bytes(4_096, 59, 3)
    };
    {
      let mut store = open_store(dir.path());
      let _loc1 = land_for(&mut store, Tool::Git, 1, 1, &shared);
      let mut app = store
        .begin(Header {
          tool: Tool::Git,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: 1,
          work: 2,
          time_ns: 2,
          sections: 1,
        })
        .unwrap();
      app.section(SectionKind::Payload, 7).unwrap();
      app.piece(b"replace").unwrap();
      let loc2 = app.commit().unwrap();
      let loc3 = land_for(&mut store, Tool::Git, 2, 1, &shared);
      assert!(loc3.offset > loc2.offset);
      store.applied(&loc2).unwrap();
      assert_eq!(store.corrupt_rows_skipped(), 0);
      assert_eq!(read_all_pieces(&mut store, &shared, 0).unwrap().0, shared);
      store.forget(1, 1).unwrap();
      assert_eq!(read_all_pieces(&mut store, &shared, 0).unwrap().0, shared);
    }
    let mut reopened = open_store(dir.path());
    assert_eq!(
      read_all_pieces(&mut reopened, &shared, 0).unwrap().0,
      shared
    );
  }
}

/// Round-8 Probe #3 (A-946, real `Store::open` oracle): Do: build a real `ROWS_FILE` checkpointed
/// at `applied == 0` containing BOTH `S` (`SEAL_ROW`) and a ghost `C` row, then attempt
/// `Store::open` with (a) no `LOG_FILE`, (b) empty 0-byte `LOG_FILE`, and (c) valid sealed
/// `LOG_FILE` carrying the matching `S` preamble.
/// Expect: all three modes refuse `Corrupt("a store with data rows at applied zero")` with zero
/// files created or mutated.
#[test]
fn r8_probe3_store_open_refuses_s_plus_ghost_at_applied_zero_without_mutation() {
  let seal = [0x77u8; SEAL_BYTES];
  let seed_dir = ScratchDir::new("r8-p3-seed");
  {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(seed_dir.path()).unwrap(),
      issued_ns: 0,
    };
    let root = StoreRoot::open(seed_dir.path(), &grant).unwrap();
    let rows_file = adopt(&root, ROWS_FILE).unwrap();
    let sizing = Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    };
    let (config, mem, trunk) = engine_sizing(&rows_file, sizing).unwrap();
    let mut db = mantle_engine::shard_db::ShardDb::create(rows_file, config, mem, trunk).unwrap();
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&changeset_key(1, 1), &[0u8; VALUE_BYTES]).unwrap();
    db.checkpoint(0).unwrap();
  }
  let ghost_rows = std::fs::read(seed_dir.path().join(ROWS_FILE)).unwrap();
  let preamble = encode_seal_preamble(&seal);

  assert_open_refused_without_mutation("r8-p3-missing-log", &[(ROWS_FILE, &ghost_rows)], None);
  assert_open_refused_without_mutation(
    "r8-p3-empty-log",
    &[(ROWS_FILE, &ghost_rows), (LOG_FILE, b"")],
    None,
  );
  assert_open_refused_without_mutation(
    "r8-p3-sealed-log",
    &[(ROWS_FILE, &ghost_rows), (LOG_FILE, &preamble)],
    None,
  );
}

/// Builds a real `ROWS_FILE` image checkpointed at `applied` with `S` + ghost `C` + `P`/`B` markers.
fn build_real_mid_preamble_rows(seal: &[u8; SEAL_BYTES], applied: u64) -> Vec<u8> {
  let seed_dir = ScratchDir::new(&format!("r1-p2-rows-{applied}"));
  {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(seed_dir.path()).unwrap(),
      issued_ns: 0,
    };
    let root = StoreRoot::open(seed_dir.path(), &grant).unwrap();
    let rows_file = adopt(&root, ROWS_FILE).unwrap();
    let sizing = Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    };
    let (config, mem, trunk) = engine_sizing(&rows_file, sizing).unwrap();
    let mut db = mantle_engine::shard_db::ShardDb::create(rows_file, config, mem, trunk).unwrap();
    db.put(&[SEAL_ROW], seal).unwrap();
    db.put(&changeset_key(999, 1), &[0u8; VALUE_BYTES]).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    db.checkpoint(applied).unwrap();
  }
  std::fs::read(seed_dir.path().join(ROWS_FILE)).unwrap()
}

/// Asserts `Store::open` refuses mid-preamble `applied` without mutating `LOG_FILE` or `ROWS_FILE`.
fn assert_real_mid_preamble_refused(label: &str, log_bytes: &[u8], rows_bytes: &[u8]) {
  let dir = ScratchDir::new(label);
  create_file_with(&dir.path().join(LOG_FILE), log_bytes);
  create_file_with(&dir.path().join(ROWS_FILE), rows_bytes);
  let before = snapshot_dir(dir.path());
  let err = try_open_store(dir.path());
  assert!(
    matches!(
      err,
      Err(StoreError::Log(LogError::Corrupt(
        "a checkpoint offset inside the store seal preamble"
      )))
    ),
    "{label}: unexpected {err:?}"
  );
  assert_eq!(snapshot_dir(dir.path()), before, "{label}: files mutated");
}

/// Round-1 Blocker (`[P2]`, real `Store::open` oracle): Do: build a real `ROWS_FILE` checkpointed
/// at impossible mid-preamble offsets `applied = 1` and `applied = SEAL_PREAMBLE_BYTES - 1`
/// carrying matching `S` + ghost `C` + `P`/`B` markers, and call `Store::open` paired with BOTH a
/// `Sealed` log and a `DamagedPreamble` log (with a real committed record 0 + `P_FORMAT` flip).
/// Expect: every combination refuses `Corrupt("a checkpoint offset inside the store seal preamble")`
/// with zero files created or mutated.
#[test]
fn r1_p2_store_open_refuses_mid_preamble_applied_without_mutation() {
  let seal = [0x5Au8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);

  let dmg_log = {
    let seed = ScratchDir::new("r1-p2-dmg-seed");
    create_file_with(&seed.path().join(LOG_FILE), &preamble);
    {
      let mut store = open_store(seed.path());
      land_for(&mut store, Tool::Git, 1, 1, b"valid-record-0");
    }
    let mut bytes = std::fs::read(seed.path().join(LOG_FILE)).unwrap();
    bytes[4] ^= 0x01;
    bytes
  };

  for applied in [1u64, to_u64(SEAL_PREAMBLE_BYTES - 1)] {
    let rows_bytes = build_real_mid_preamble_rows(&seal, applied);
    assert_real_mid_preamble_refused(&format!("r1-p2-sealed-{applied}"), &preamble, &rows_bytes);
    assert_real_mid_preamble_refused(&format!("r1-p2-damaged-{applied}"), &dmg_log, &rows_bytes);
  }
}

/// Round-1 Item 3 (`[P3]`, real `Store::applied` oracle): Do: land healthy `loc1` (Repo 1, seq=1)
/// with a multi-piece payload on a real `Store`, commit replacement `loc2` (Repo 1, seq=1) via
/// `begin`, corrupt 1 byte inside `loc2`'s payload on disk, and call `store.applied(&loc2)`.
/// Expect: `store.applied(&loc2)` refuses `Corrupt`, while healthy `loc1` remains in `changesets`
/// and its multi-piece payload remains readable with exact bytes.
#[test]
fn r1_p3_store_applied_corrupt_replacement_preserves_healthy_previous() {
  let dir = ScratchDir::new("r1-p3-corrupt-replace");
  let payload1 = pattern_bytes(PIECE_BYTES + 2_048, 31, 5);
  let payload2 = pattern_bytes(PIECE_BYTES + 1_024, 53, 7);
  let mut store = open_store(dir.path());
  let loc1 = land_for(&mut store, Tool::Git, 1, 1, &payload1);
  let mut app2 = store
    .begin(Header {
      tool: Tool::Git,
      repository: 1,
      sequence: 1,
      judged_over: 0,
      grant: store.grant().id,
      work: 2,
      time_ns: 2,
      sections: 1,
    })
    .unwrap();
  app2
    .section(SectionKind::Payload, to_u64(payload2.len()))
    .unwrap();
  app2.piece(&payload2).unwrap();
  let loc2 = app2.commit().unwrap();
  let sec2 = store.log().sections(&loc2).unwrap()[0];

  flip_bit_in_file(
    &dir.path().join(LOG_FILE),
    sec2.offset + to_u64(PIECE_BYTES) + 19,
    0,
  );
  let err = store.applied(&loc2);
  assert!(
    matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
    "corrupt loc2 must refuse Corrupt, got {err:?}"
  );
  let rows = store.changesets(1, 1, 10).unwrap();
  assert_eq!(rows.len(), 1);
  assert_eq!(
    (rows[0].offset, rows[0].identity),
    (loc1.offset, loc1.identity)
  );
  assert_eq!(
    read_all_pieces(&mut store, &payload1, 0).unwrap().0,
    payload1
  );
}

/// Builds a real `ROWS_FILE` image checkpointed at `applied`, executing `populate` on the fresh
/// `ShardDb` before checkpointing (pass `None` for `checkpoint_at` to leave uncheckpointed).
fn build_real_rows_image(
  label: &str,
  checkpoint_at: Option<u64>,
  populate: impl FnOnce(&mut mantle_engine::shard_db::ShardDb<hyper_block::file::DeviceFile>),
) -> Vec<u8> {
  let seed_dir = ScratchDir::new(label);
  {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(seed_dir.path()).unwrap(),
      issued_ns: 0,
    };
    let root = StoreRoot::open(seed_dir.path(), &grant).unwrap();
    let rows_file = adopt(&root, ROWS_FILE).unwrap();
    let sizing = Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    };
    let (config, mem, trunk) = engine_sizing(&rows_file, sizing).unwrap();
    let mut db = mantle_engine::shard_db::ShardDb::create(rows_file, config, mem, trunk).unwrap();
    populate(&mut db);
    if let Some(applied) = checkpoint_at {
      db.checkpoint(applied).unwrap();
    }
  }
  std::fs::read(seed_dir.path().join(ROWS_FILE)).unwrap()
}

/// Asserts `Store::open` on `(log_bytes, rows_bytes)` refuses `LogError::Corrupt` without mutating
/// any file in the store directory.
fn assert_real_open_corrupt_unmutated(label: &str, log_bytes: &[u8], rows_bytes: &[u8]) {
  let dir = ScratchDir::new(label);
  create_file_with(&dir.path().join(LOG_FILE), log_bytes);
  create_file_with(&dir.path().join(ROWS_FILE), rows_bytes);
  let before = snapshot_dir(dir.path());
  let err = try_open_store(dir.path());
  assert!(
    matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
    "{label}: expected Corrupt, got {err:?}"
  );
  assert_eq!(snapshot_dir(dir.path()), before, "{label}: files mutated");
}

/// The `A` (`ANCHOR_ROW`) value naming the record frame and `FORMAT = 4` chain facts of `rec`.
fn encoded_anchor_value(rec: &crate::log::Located) -> [u8; super::ANCHOR_VALUE_BYTES] {
  super::encode_anchor(crate::log::LogAnchor::from_located(rec))
}

/// Builds a valid `C` row value pointing to `[offset, offset + len)` with tool `Git`.
fn encoded_c_row_value(offset: u64, len: u64) -> [u8; VALUE_BYTES] {
  let mut val = [0u8; VALUE_BYTES];
  val[0..8].copy_from_slice(&offset.to_le_bytes());
  val[8..16].copy_from_slice(&len.to_le_bytes());
  val[48] = Tool::Git.byte();
  val
}

/// Round-2 `[P2]` (`repro_applied_48_ghost_changeset`): Do: pair a 48-byte `Sealed` log and a
/// 48-byte `DamagedPreamble` log with `ROWS_FILE` checkpointed at `applied == 48` carrying matching
/// `S` + bare `P`/`B` markers plus one ghost key from each data/malformed family (`C`, `P` primary,
/// `P` alternate, `B`, `T`, `K`, `H`, `I`, malformed `G`, unknown `X`); also verify legitimate
/// `{S, bare P, bare B, valid G}` at `applied == 48` opens cleanly on both log heads.
/// Expect: every ghost row refuses `Corrupt` with zero file mutation, while clean empty-store
/// metadata rows at `applied == 48` open cleanly.
#[test]
fn r2_p2_applied_48_ghost_rows_refused_without_mutation_and_meta_rows_allowed() {
  let seal = [0x5Au8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);
  let mut damaged = preamble;
  damaged[4] ^= 0x01;
  let applied = to_u64(SEAL_PREAMBLE_BYTES);

  let mut p_alt = super::content_key(&[0x33u8; 32]).to_vec();
  p_alt.extend_from_slice(&applied.to_be_bytes());
  let c_val = encoded_c_row_value(applied, 170);
  let ghosts: &[(&str, &[u8], &[u8])] = &[
    ("c-row", &changeset_key(999, 1), &c_val),
    ("p-primary", &super::content_key(&[0x11u8; 32]), &[0u8; 16]),
    ("p-alt", &p_alt, &[]),
    ("b-row", &block_key(applied, 0), &[0x44u8; 32]),
    ("t-row", b"T\x01ghost", b"v"),
    ("k-row", b"K\x01ghost", b"v"),
    ("h-row", b"H\x01ghost", b"v"),
    ("i-row", b"I\x01ghost", b"v"),
    ("g-short", b"G\x01", b"v"),
    ("x-unknown", b"Xghost", b"v"),
  ];
  for (name, key, val) in ghosts {
    let rows_bytes = build_real_rows_image(&format!("r2-a48-{name}"), Some(applied), |db| {
      db.put(&[SEAL_ROW], &seal).unwrap();
      db.put(&[super::CONTENTS], &[]).unwrap();
      db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
      db.put(key, val).unwrap();
    });
    assert_real_open_corrupt_unmutated(&format!("r2-a48-s-{name}"), &preamble, &rows_bytes);
    assert_real_open_corrupt_unmutated(&format!("r2-a48-d-{name}"), &damaged, &rows_bytes);
  }

  let mut valid_grant = [0u8; super::GRANT_KEY_BYTES];
  super::put(&mut valid_grant, 0, &[super::GRANTS]);
  super::put(&mut valid_grant, super::AFTER_TAG, &42u64.to_be_bytes());
  let clean_rows = build_real_rows_image("r2-a48-clean", Some(applied), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    db.put(&valid_grant, &[0u8; super::GRANT_VALUE_BYTES])
      .unwrap();
  });
  for (label, log_bytes) in [
    ("r2-a48-ok-s", &preamble[..]),
    ("r2-a48-ok-d", &damaged[..]),
  ] {
    let dir = ScratchDir::new(label);
    create_file_with(&dir.path().join(LOG_FILE), log_bytes);
    create_file_with(&dir.path().join(ROWS_FILE), &clean_rows);
    let store = try_open_store(dir.path()).unwrap();
    assert_eq!(store.log().end(), applied);
  }
}

/// Round-2 `[P2]` (`applied_mid_record`): Do: test (a) `applied` in `49..=167` (`49` and `167`),
/// (b) `applied >= 168` placed mid-record inside a >200-byte committed record (`offset + len > applied`),
/// and (c) `C` rows with `offset < 48` or `len < MIN_RECORD_BYTES` at `applied >= 168`.
/// Expect: every case refuses `LogError::Corrupt` on both `Sealed` and `DamagedPreamble` logs with
/// zero file mutation.
#[test]
fn r2_p2_applied_inside_first_record_and_mid_record_c_row_refused_without_mutation() {
  let seal = [0x6Bu8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);
  let seed = ScratchDir::new("r2-midrec-seed");
  create_file_with(&seed.path().join(LOG_FILE), &preamble);
  let rec = {
    let mut store = open_store(seed.path());
    let body = vec![0x42u8; 256];
    let loc = land_for(&mut store, Tool::Git, 1, 1, &body);
    store.checkpoint().unwrap();
    loc
  };
  let log_sealed = std::fs::read(seed.path().join(LOG_FILE)).unwrap();
  let mut log_damaged = log_sealed.clone();
  log_damaged[4] ^= 0x01;
  let first_rec_end = to_u64(SEAL_PREAMBLE_BYTES) + crate::log::MIN_RECORD_BYTES;
  assert!(rec.end() > first_rec_end + 64);

  // (a) applied in 49..=167.
  for applied in [to_u64(SEAL_PREAMBLE_BYTES) + 1, first_rec_end - 1] {
    let rows_bytes = build_real_rows_image(&format!("r2-a{applied}"), Some(applied), |db| {
      db.put(&[SEAL_ROW], &seal).unwrap();
    });
    assert_real_open_corrupt_unmutated(&format!("r2-s-a{applied}"), &log_sealed, &rows_bytes);
    assert_real_open_corrupt_unmutated(&format!("r2-d-a{applied}"), &log_damaged, &rows_bytes);
  }

  // (b) applied >= 168 mid-record, plus (c) offset < 48 and len < MIN_RECORD_BYTES.
  let mid_applied = first_rec_end + 16;
  let bad_c_cases: &[(&str, u64, u64)] = &[
    ("mid-record", rec.offset, rec.len),
    ("pre-preamble-off", 0, crate::log::MIN_RECORD_BYTES),
    ("short-len", rec.offset, crate::log::MIN_RECORD_BYTES - 1),
  ];
  for (name, off, len) in bad_c_cases {
    let c_val = encoded_c_row_value(*off, *len);
    let rows_bytes = build_real_rows_image(&format!("r2-c-{name}"), Some(mid_applied), |db| {
      db.put(&[SEAL_ROW], &seal).unwrap();
      db.put(&[super::CONTENTS], &[]).unwrap();
      db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
      db.put(&changeset_key(1, 1), &c_val).unwrap();
    });
    assert_real_open_corrupt_unmutated(&format!("r2-s-{name}"), &log_sealed, &rows_bytes);
    assert_real_open_corrupt_unmutated(&format!("r2-d-{name}"), &log_damaged, &rows_bytes);
  }
}

/// Round-2 `[P2]` (`sections_of` header key check): Do: land a changeset for `(repo=1, seq=1)`,
/// then pass forged `Changeset` rows pointing to the same `(offset, len)` with mismatched
/// `repository = 999` and mismatched `sequence = 2` to `Store::sections`.
/// Expect: both mismatched rows refuse `LogError::Corrupt("a changeset's header")`, while the
/// authentic row succeeds.
#[test]
fn r2_p2_sections_of_refuses_header_repository_and_sequence_mismatch() {
  let dir = ScratchDir::new("r2-sections-header-key");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"repo-1-private-payload");
  let real = store.changesets(1, 1, 1).unwrap().remove(0);
  assert!(store.sections(&real).is_ok());

  let wrong_repo = super::Changeset {
    repository: 999,
    ..real
  };
  assert!(matches!(
    store.sections(&wrong_repo),
    Err(StoreError::Log(LogError::Corrupt("a changeset's header")))
  ));
  let wrong_seq = super::Changeset {
    sequence: 2,
    ..real
  };
  assert!(matches!(
    store.sections(&wrong_seq),
    Err(StoreError::Log(LogError::Corrupt("a changeset's header")))
  ));
}

/// Asserts that a torn first-open store `(log_bytes, rows_bytes)` converges cleanly on open,
/// accepts a new landing, and survives reopen with that landing intact.
fn assert_torn_first_open_recovers(label: &str, log_bytes: &[u8], rows_bytes: &[u8]) {
  let dir = ScratchDir::new(label);
  create_file_with(&dir.path().join(LOG_FILE), log_bytes);
  create_file_with(&dir.path().join(ROWS_FILE), rows_bytes);
  let mut store = try_open_store(dir.path()).unwrap();
  assert_eq!(store.log().end(), to_u64(SEAL_PREAMBLE_BYTES));
  let loc = land_for(&mut store, Tool::Git, 1, 1, b"after-torn-recovery");
  drop(store);
  let mut reopened = open_store(dir.path());
  assert_single_changeset_intact(&mut reopened, 1, loc.identity, b"after-torn-recovery");
}

/// Round-2 `[P3-1]` (`repro_torn_first_open_preamble`): Do: test torn first-open logs
/// (`zero-filled-48`, `torn-first-half`, `torn-first-byte`) paired with uninitialized empty `rows`
/// (both `ShardDb::create` with 0 rows and 0-byte `ROWS_FILE`), AND test all safety guards
/// (`log_len > 48`, `applied > 0`, or `rows` holding `S`, `G`, or `C` rows).
/// Expect: uninitialized torn first-open stores converge cleanly (`log.end() == 48` and accept new
/// landings), while every safety-guard case refuses `Corrupt` without mutating files.
#[test]
fn r2_p3_torn_first_open_preamble_recovers_only_when_uninitialized() {
  let seal = [0x33u8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);
  let empty_db_rows = build_real_rows_image("r2-torn-empty-db", None, |_| {});

  let torn_cases: &[(&str, Vec<u8>)] = &[
    ("zero-48", vec![0u8; SEAL_PREAMBLE_BYTES]),
    ("half-24", preamble[..SEAL_PREAMBLE_BYTES / 2].to_vec()),
    ("byte-1", preamble[..1].to_vec()),
  ];
  for (label, log_bytes) in torn_cases {
    assert_torn_first_open_recovers(&format!("r2-torn-ok-{label}-db"), log_bytes, &empty_db_rows);
    assert_torn_first_open_recovers(&format!("r2-torn-ok-{label}-zero"), log_bytes, b"");
  }

  // Safety guards: never reset when log > 48 bytes, applied > 0, or rows holds S/G/C.
  let over_48 = vec![0u8; SEAL_PREAMBLE_BYTES + 1];
  assert_real_open_corrupt_unmutated("r2-torn-over48", &over_48, &empty_db_rows);
  let applied_48_rows = build_real_rows_image("r2-torn-a48", Some(48), |_| {});
  assert_real_open_corrupt_unmutated("r2-torn-applied48", &torn_cases[0].1, &applied_48_rows);
  let with_s = build_real_rows_image("r2-torn-s", Some(0), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
  });
  assert_real_open_corrupt_unmutated("r2-torn-with-s", &torn_cases[0].1, &with_s);
  let mut g_key = [0u8; super::GRANT_KEY_BYTES];
  super::put(&mut g_key, 0, &[super::GRANTS]);
  super::put(&mut g_key, super::AFTER_TAG, &9u64.to_be_bytes());
  let with_g = build_real_rows_image("r2-torn-g", Some(0), |db| {
    db.put(&g_key, &[0u8; super::GRANT_VALUE_BYTES]).unwrap();
  });
  assert_real_open_corrupt_unmutated("r2-torn-with-g", &torn_cases[0].1, &with_g);
  let with_c = build_real_rows_image("r2-torn-c", Some(0), |db| {
    db.put(&changeset_key(1, 1), &encoded_c_row_value(48, 170))
      .unwrap();
  });
  assert_real_open_corrupt_unmutated("r2-torn-with-c", &torn_cases[0].1, &with_c);
}

/// Round-2 `[P3-3]` (`prepare_record_rows_from_log` header match): Do: land healthy `(repo=1, seq=1)`
/// as `loc1`, commit `(repo=1, seq=2)` via `begin` as `loc2`, then call `store.applied` with a
/// `Located` whose `header` disagrees with the on-disk header (both forged `repository = 999` and
/// forged `sequence = 1`).
/// Expect: both refuse `LogError::Corrupt("a header")` without mutating `rows` (repo 999 stays
/// empty and `(repo=1, seq=1)` stays `loc1`).
#[test]
fn r2_p3_store_applied_refuses_mismatched_located_header_without_mutating_rows() {
  let dir = ScratchDir::new("r2-p3-applied-hdr-match");
  let mut store = open_store(dir.path());
  let loc1 = land_for(&mut store, Tool::Git, 1, 1, b"original-repo-1-seq-1");
  let mut app = store
    .begin(Header {
      tool: Tool::Git,
      repository: 1,
      sequence: 2,
      judged_over: 1,
      grant: store.grant().id,
      work: 2,
      time_ns: 2,
      sections: 1,
    })
    .unwrap();
  app.section(SectionKind::Payload, 8).unwrap();
  app.piece(b"payload2").unwrap();
  let loc2 = app.commit().unwrap();

  let forged_repo = crate::log::Located {
    header: Header {
      repository: 999,
      ..loc2.header
    },
    ..loc2
  };
  assert!(matches!(
    store.applied(&forged_repo),
    Err(StoreError::Log(LogError::Corrupt("a header")))
  ));
  let forged_seq = crate::log::Located {
    header: Header {
      sequence: 1,
      ..loc2.header
    },
    ..loc2
  };
  assert!(matches!(
    store.applied(&forged_seq),
    Err(StoreError::Log(LogError::Corrupt("a header")))
  ));
  assert!(store.changesets(999, 0, 10).unwrap().is_empty());
  let rows = store.changesets(1, 0, 10).unwrap();
  assert_eq!(rows.len(), 1);
  assert_eq!(
    (rows[0].offset, rows[0].identity),
    (loc1.offset, loc1.identity)
  );
}

/// Round-2 `[P5-1]`: Do: format `LogHead::Sealed` via `Debug` (`{:?}`, `{:x?}`, `{:X?}`) with a
/// distinctive non-zero seal `0xAB`.
/// Expect: raw decimal (`171`) and hex (`ab`/`AB`) seal bytes never appear in formatted output.
#[test]
fn r2_p5_log_head_sealed_debug_redacts_seal_bytes() {
  let head = LogHead::Sealed(crate::log::Seal([0xABu8; SEAL_BYTES]));
  for rendered in [
    format!("{head:?}"),
    format!("{head:x?}"),
    format!("{head:X?}"),
  ] {
    assert!(!rendered.contains("171"), "decimal seal leaked: {rendered}");
    assert!(
      !rendered.to_ascii_lowercase().contains("ab"),
      "hex seal leaked: {rendered}"
    );
  }
}

/// Returns the standing grant id of `dir`.
fn dir_grant_id(dir: &Path) -> u64 {
  let target = StoreRoot::identify(dir).unwrap();
  super::grant_id(target.device, target.inode)
}

/// Builds a 9-byte `G` key for `id`.
fn grant_key(id: u64) -> [u8; super::GRANT_KEY_BYTES] {
  let mut key = [0u8; super::GRANT_KEY_BYTES];
  super::put(&mut key, 0, &[super::GRANTS]);
  super::put(&mut key, super::AFTER_TAG, &id.to_be_bytes());
  key
}

/// Summarizes a directory snapshot by file name, byte length, and BLAKE3 digest so assertion
/// failures stay concise rather than dumping megabytes of raw `rows` pages.
fn snapshot_digests(
  snap: &std::collections::BTreeMap<String, Vec<u8>>,
) -> std::collections::BTreeMap<&str, (usize, String)> {
  snap
    .iter()
    .map(|(name, bytes)| {
      (
        name.as_str(),
        (bytes.len(), blake3::hash(bytes).to_hex().to_string()),
      )
    })
    .collect()
}

/// Asserts that `Store::open` on `dir` returns `Err` matching `check_err` while leaving every file
/// in `dir` byte-for-byte identical.
fn assert_dir_open_refused_unmutated(
  label: &str,
  dir: &Path,
  check_err: impl FnOnce(&StoreError) -> bool,
) {
  let before = snapshot_dir(dir);
  let res = try_open_store(dir);
  let after = snapshot_dir(dir);
  assert!(
    res.as_ref().is_err_and(check_err),
    "{label}: unexpected Store::open result: {:?}",
    res.err()
  );
  assert!(
    after == before,
    "{label}: Store::open mutated files on refusal: before={:?} after={:?}",
    snapshot_digests(&before),
    snapshot_digests(&after)
  );
}

/// Seeds a real store with one committed record `(repo=1, seq=1)` and returns
/// `(log_bytes, seal, located)`.
fn seed_single_record_log(label: &str) -> (Vec<u8>, [u8; SEAL_BYTES], crate::log::Located) {
  let seed = ScratchDir::new(label);
  let mut store = open_store(seed.path());
  let body = vec![0x42u8; 400];
  let loc = land_for(&mut store, Tool::Git, 1, 1, &body);
  store.checkpoint().unwrap();
  let seal = store.seal();
  drop(store);
  let log_bytes = std::fs::read(seed.path().join(LOG_FILE)).unwrap();
  (log_bytes, seal, loc)
}

/// Input matrix row for `applied == SEAL_PREAMBLE_BYTES` grant/marker refusal cases.
struct Applied48Case<'a> {
  name: &'a str,
  use_damaged: bool,
  write_pb: bool,
  own_grant: bool,
  g_len: usize,
  nonempty_pb: bool,
}

/// Runs one malformed `applied == 48` grant or marker case and asserts refusal without mutation.
fn check_applied_48_case(
  case: &Applied48Case<'_>,
  seal: &[u8; SEAL_BYTES],
  preamble: &[u8; SEAL_PREAMBLE_BYTES],
  damaged: &[u8; SEAL_PREAMBLE_BYTES],
) {
  let applied = to_u64(SEAL_PREAMBLE_BYTES);
  let dir = ScratchDir::new(case.name);
  let base_gid = dir_grant_id(dir.path());
  let gid = if case.own_grant {
    base_gid
  } else {
    base_gid.wrapping_add(1)
  };
  let marker = if case.nonempty_pb {
    b"ghost".as_slice()
  } else {
    b""
  };
  let rows = build_real_rows_image(&format!("{}-rows", case.name), Some(applied), |db| {
    db.put(&[SEAL_ROW], seal).unwrap();
    if case.write_pb {
      db.put(&[super::CONTENTS], marker).unwrap();
      db.put(&[super::BLOCK_DIGESTS], marker).unwrap();
    }
    db.put(&grant_key(gid), &vec![0xEEu8; case.g_len]).unwrap();
  });
  let log = if case.use_damaged {
    &damaged[..]
  } else {
    &preamble[..]
  };
  create_file_with(&dir.path().join(LOG_FILE), log);
  create_file_with(&dir.path().join(ROWS_FILE), &rows);
  assert_dir_open_refused_unmutated(case.name, dir.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(_)) | StoreError::BadRow
    )
  });
}

/// Checks `applied == 48` grant/meta cases (positive control + cases 1, 2, 5, 6, 7).
fn assert_applied_48_grant_and_meta_cases() {
  let applied = to_u64(SEAL_PREAMBLE_BYTES);
  let seal = [0x41u8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);
  let mut damaged = preamble;
  damaged[4] ^= 0x01;

  // Positive control: damaged preamble at applied==48 with valid 24B G and empty P/B repairs cleanly.
  let pos = ScratchDir::new("a946-r3-b1-pos");
  let pos_gid = dir_grant_id(pos.path());
  let pos_rows = build_real_rows_image("a946-r3-b1-pos-rows", Some(applied), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    db.put(&grant_key(pos_gid), &[0u8; super::GRANT_VALUE_BYTES])
      .unwrap();
  });
  create_file_with(&pos.path().join(LOG_FILE), &damaged);
  create_file_with(&pos.path().join(ROWS_FILE), &pos_rows);
  let opened = try_open_store(pos.path()).unwrap();
  assert_eq!(opened.log().end(), applied);

  // Cases 1, 2, 5, 6, 7: malformed own/other/trailing G and non-empty bare P/B markers at applied==48.
  let specs = [
    Applied48Case {
      name: "c1-dmg-own-short-g",
      use_damaged: true,
      write_pb: true,
      own_grant: true,
      g_len: 3,
      nonempty_pb: false,
    },
    Applied48Case {
      name: "c2-sealed-nomark-short-g",
      use_damaged: false,
      write_pb: false,
      own_grant: true,
      g_len: 3,
      nonempty_pb: false,
    },
    Applied48Case {
      name: "c5-sealed-other-short-g",
      use_damaged: false,
      write_pb: true,
      own_grant: false,
      g_len: 3,
      nonempty_pb: false,
    },
    Applied48Case {
      name: "c6-sealed-own-long-g",
      use_damaged: false,
      write_pb: true,
      own_grant: true,
      g_len: 64,
      nonempty_pb: false,
    },
    Applied48Case {
      name: "c7-sealed-nonempty-pb",
      use_damaged: false,
      write_pb: true,
      own_grant: true,
      g_len: 24,
      nonempty_pb: true,
    },
  ];
  for case in &specs {
    check_applied_48_case(case, &seal, &preamble, &damaged);
  }
}

/// Input matrix row for populated (`applied >= 168`) grant/marker refusal cases.
struct PopulatedCase<'a> {
  name: &'a str,
  use_damaged: bool,
  write_pb: bool,
  custom_g_key: &'a [u8],
  pb_val: &'a [u8],
  g_val: &'a [u8],
}

/// Runs one malformed populated-checkpoint grant or marker case and asserts `BadRow` without mutation.
fn check_populated_case(
  case: &PopulatedCase<'_>,
  seal: &[u8; SEAL_BYTES],
  (applied, c_val, rec): (u64, &[u8; VALUE_BYTES], &crate::log::Located),
  (log_sealed, log_damaged): (&[u8], &[u8]),
) {
  let dir = ScratchDir::new(case.name);
  let gid = dir_grant_id(dir.path());
  let g_key_owned = if case.custom_g_key.is_empty() {
    grant_key(gid).to_vec()
  } else {
    case.custom_g_key.to_vec()
  };
  let rows = build_real_rows_image(&format!("{}-rows", case.name), Some(applied), |db| {
    db.put(&[SEAL_ROW], seal).unwrap();
    if case.write_pb {
      db.put(&[super::CONTENTS], case.pb_val).unwrap();
      db.put(&[super::BLOCK_DIGESTS], case.pb_val).unwrap();
    }
    db.put(&[super::ANCHOR_ROW], &encoded_anchor_value(rec))
      .unwrap();
    db.put(&changeset_key(1, 1), c_val).unwrap();
    db.put(&g_key_owned, case.g_val).unwrap();
  });
  let log = if case.use_damaged {
    log_damaged
  } else {
    log_sealed
  };
  create_file_with(&dir.path().join(LOG_FILE), log);
  create_file_with(&dir.path().join(ROWS_FILE), &rows);
  assert_dir_open_refused_unmutated(case.name, dir.path(), |err| {
    matches!(err, StoreError::BadRow)
  });
}

/// Checks `applied >= 168` malformed grant and non-empty bare marker cases (cases 3, 4 + siblings).
fn assert_populated_grant_and_meta_cases() {
  let (log_sealed, seal, rec) = seed_single_record_log("a946-r3-b1-seed");
  let mut log_damaged = log_sealed.clone();
  log_damaged[4] ^= 0x01;
  let c_val = encoded_c_row_value(rec.offset, rec.len);

  let specs = [
    PopulatedCase {
      name: "c3-dmg-a168-short-g",
      use_damaged: true,
      write_pb: true,
      custom_g_key: &[],
      pb_val: b"",
      g_val: b"bad",
    },
    PopulatedCase {
      name: "c4-sealed-a168-nomark-short-g",
      use_damaged: false,
      write_pb: false,
      custom_g_key: &[],
      pb_val: b"",
      g_val: b"bad",
    },
    PopulatedCase {
      name: "c8-sealed-a168-long-g",
      use_damaged: false,
      write_pb: true,
      custom_g_key: &[],
      pb_val: b"",
      g_val: &[0xEEu8; 64],
    },
    PopulatedCase {
      name: "c9-dmg-a168-short-g-key",
      use_damaged: true,
      write_pb: true,
      custom_g_key: b"G\x01",
      pb_val: b"",
      g_val: b"bad",
    },
    PopulatedCase {
      name: "c10-sealed-a168-nonempty-pb",
      use_damaged: false,
      write_pb: true,
      custom_g_key: &[],
      pb_val: b"ghost",
      g_val: &[0u8; 24],
    },
  ];
  for case in &specs {
    check_populated_case(
      case,
      &seal,
      (rec.end(), &c_val, &rec),
      (&log_sealed, &log_damaged),
    );
  }
}

/// A-946 (`repro_open_malformed_grant_and_meta_mutation`): Do: exercise `Store::open` across both
/// `applied == 48` and `applied >= 168`, `Sealed` and `DamagedPreamble`, with truncated/trailing-
/// garbage/short-key `G` rows and non-empty bare `P`/`B` markers, plus a positive control.
///
/// Expect: valid metadata repairs and opens cleanly; every malformed `G` row or non-empty bare
/// `P`/`B` marker is refused before preamble repair or `index_checkpoint` with zero file mutation.
#[test]
fn malformed_grant_and_meta_rows_refused_without_mutation() {
  assert_applied_48_grant_and_meta_cases();
  assert_populated_grant_and_meta_cases();
}

/// A-946 (`repro_open_malformed_c_row_skip_and_mutation` & `repro_malformed_c_row_mid_record_applied`):
/// Do: open stores carrying an undecodable `C` row under (1) `DamagedPreamble` without `P`/`B`
/// markers, (2) `Sealed` with `P`/`B` markers present, and (3) `Sealed` with `applied` placed inside
/// committed record 1 (`offset + len - 10`) while record 1's `C` row is malformed.
///
/// Expect: every case refuses `StoreError::BadRow` with zero mutation of `LOG_FILE` or `ROWS_FILE`.
#[test]
fn malformed_c_rows_refused_without_mutation_at_checkpoint_open() {
  let (log_sealed, seal, rec) = seed_single_record_log("a946-r3-b2-seed");
  let mut log_damaged = log_sealed.clone();
  log_damaged[4] ^= 0x01;
  let c_val = encoded_c_row_value(rec.offset, rec.len);

  // Case 1: DamagedPreamble + missing P/B + malformed C row.
  let dir1 = ScratchDir::new("a946-r3-b2-c1");
  let rows1 = build_real_rows_image("a946-r3-b2-c1-rows", Some(rec.end()), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::ANCHOR_ROW], &encoded_anchor_value(&rec))
      .unwrap();
    db.put(&changeset_key(1, 1), &c_val).unwrap();
    db.put(&changeset_key(99, 1), b"bad").unwrap();
  });
  create_file_with(&dir1.path().join(LOG_FILE), &log_damaged);
  create_file_with(&dir1.path().join(ROWS_FILE), &rows1);
  // Missing `[P]`/`[B]` markers send open down the cold rebuild, which walks every `C` row.
  assert_dir_open_refused_unmutated("b2-c1", dir1.path(), |err| {
    matches!(err, StoreError::BadRow)
  });

  // Case 2: Sealed + P/B present + malformed C row.
  let dir2 = ScratchDir::new("a946-r3-b2-c2");
  let rows2 = build_real_rows_image("a946-r3-b2-c2-rows", Some(rec.end()), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    db.put(&[super::ANCHOR_ROW], &encoded_anchor_value(&rec))
      .unwrap();
    db.put(&changeset_key(1, 1), &c_val).unwrap();
    db.put(&changeset_key(99, 1), b"bad").unwrap();
  });
  create_file_with(&dir2.path().join(LOG_FILE), &log_sealed);
  create_file_with(&dir2.path().join(ROWS_FILE), &rows2);
  let mut opened2 = assert_opens_then_scrub_refuses("b2-c2", dir2.path(), |err| {
    matches!(err, StoreError::BadRow)
  });
  assert!(matches!(
    opened2.changesets(99, 0, 10),
    Err(StoreError::BadRow)
  ));

  // Case 3: Sealed + mid-record applied straddling a malformed C row.
  let dir3 = ScratchDir::new("a946-r3-b2-c3");
  let mid_applied = rec.end().saturating_sub(10);
  let rows3 = build_real_rows_image("a946-r3-b2-c3-rows", Some(mid_applied), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    db.put(&[super::ANCHOR_ROW], &encoded_anchor_value(&rec))
      .unwrap();
    db.put(&changeset_key(1, 1), &[0u8]).unwrap();
  });
  create_file_with(&dir3.path().join(LOG_FILE), &log_sealed);
  create_file_with(&dir3.path().join(ROWS_FILE), &rows3);
  assert_dir_open_refused_unmutated("b2-c3", dir3.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
}

/// A-946 (`prepare_record_rows_from_log` `SLCC` trailer verification): Do: commit record 2 via
/// `begin` and pass a `Located` carrying a forged `identity` to `Store::applied`.
///
/// Expect: `Store::applied` refuses `LogError::Corrupt("a record's trailer")` without mutating
/// `rows` (only record 1 remains indexed).
#[test]
fn store_applied_refuses_forged_located_identity_without_mutating_rows() {
  let dir = ScratchDir::new("a946-r3-p3-trailer");
  let mut store = open_store(dir.path());
  let loc1 = land_for(&mut store, Tool::Git, 1, 1, b"original-record");
  let mut app = store
    .begin(Header {
      tool: Tool::Git,
      repository: 1,
      sequence: 2,
      judged_over: 1,
      grant: store.grant().id,
      work: 2,
      time_ns: 2,
      sections: 1,
    })
    .unwrap();
  app.section(SectionKind::Payload, 8).unwrap();
  app.piece(b"payload2").unwrap();
  let mut forged = app.commit().unwrap();
  forged.identity[0] ^= 0x01;
  assert!(matches!(
    store.applied(&forged),
    Err(StoreError::Log(LogError::Corrupt("a record's trailer")))
  ));
  let rows = store.changesets(1, 0, 10).unwrap();
  assert_eq!(rows.len(), 1);
  assert_eq!(
    (rows[0].offset, rows[0].identity),
    (loc1.offset, loc1.identity)
  );
}

/// A-946 (`sections_of` `header.work` check + `decode_changeset` `V_TOOL` validation): Do: pass a
/// `Changeset` with mismatched `work` to `Store::sections`, and feed invalid `V_TOOL` bytes (`0`,
/// `4`, `0xFF`) vs valid tool bytes (`Git`, `Mercurial`, `Subversion`) to `decode_changeset`.
///
/// Expect: mismatched `work` refuses `LogError::Corrupt("a changeset's header")`; invalid `V_TOOL`
/// bytes refuse `StoreError::BadRow` while all three valid tools decode cleanly.
#[test]
fn sections_of_refuses_work_mismatch_and_decode_changeset_validates_tool() {
  let dir = ScratchDir::new("a946-r3-p4-work-tool");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"work-check");
  let real = store.changesets(1, 1, 1).unwrap().remove(0);
  let wrong_work = super::Changeset {
    work: real.work.wrapping_add(1),
    ..real
  };
  assert!(matches!(
    store.sections(&wrong_work),
    Err(StoreError::Log(LogError::Corrupt("a changeset's header")))
  ));
  let wrong_tool = super::Changeset {
    tool: Tool::Mercurial,
    ..real
  };
  assert!(matches!(
    store.sections(&wrong_tool),
    Err(StoreError::Log(LogError::Corrupt("a changeset's header")))
  ));

  let key = changeset_key(1, 1);
  for bad_tool in [0u8, 4, u8::MAX] {
    let mut val = encoded_c_row_value(48, 170);
    val[super::V_TOOL] = bad_tool;
    assert!(
      matches!(super::decode_changeset(&key, &val), Err(StoreError::BadRow)),
      "V_TOOL={bad_tool} must refuse BadRow"
    );
  }
  for good_tool in [Tool::Git, Tool::Mercurial, Tool::Subversion] {
    let mut val = encoded_c_row_value(48, 170);
    val[super::V_TOOL] = good_tool.byte();
    assert!(super::decode_changeset(&key, &val).is_ok());
  }
}

/// Returns compact `(byte_len, blake3_hash)` per file in `dir` so mutation assertions never dump
/// raw file buffers on failure.
fn snapshot_dir_digests(dir: &Path) -> std::collections::BTreeMap<String, (usize, [u8; 32])> {
  let mut out = std::collections::BTreeMap::new();
  for entry in std::fs::read_dir(dir).unwrap() {
    let entry = entry.unwrap();
    let name = entry.file_name().to_string_lossy().into_owned();
    let bytes = std::fs::read(entry.path()).unwrap();
    out.insert(name, (bytes.len(), *blake3::hash(&bytes).as_bytes()));
  }
  out
}

/// Asserts `try_open_store(dir)` refuses with an error matching `check_err` and leaves every file
/// digest in `dir` unchanged.
fn assert_open_refused_digests_unchanged(
  label: &str,
  dir: &Path,
  check_err: impl FnOnce(&StoreError) -> bool,
) {
  let before = snapshot_dir_digests(dir);
  let res = try_open_store(dir);
  let after = snapshot_dir_digests(dir);
  assert!(
    res.as_ref().is_err_and(check_err),
    "{label}: unexpected Store::open result: {:?}",
    res.err()
  );
  assert_eq!(
    after, before,
    "{label}: Store::open mutated disk on refusal"
  );
}

/// Rev 21 (A-946 O(1) open): `Store::open` reads only the `S`, `G`, `A`, `D` and `W` rows before
/// replay, so a row tampered at rest in a table it never walks (`C`, `P`, `B`, unknown tags) opens;
/// asserts the explicit [`Store::scrub`] audit refuses it with `check_err`, and returns the open
/// store for the caller's lazy-access refusals.
fn assert_opens_then_scrub_refuses(
  label: &str,
  dir: &Path,
  check_err: impl FnOnce(&StoreError) -> bool,
) -> Store {
  let mut store = open_store(dir);
  let scrubbed = store.scrub();
  assert!(
    scrubbed.as_ref().is_err_and(check_err),
    "{label}: unexpected Store::scrub result: {:?}",
    scrubbed.err()
  );
  store
}

/// Asserts that a forged `C` row for `repository` (sequence 1) naming another repository's record
/// is refused where it is read: `Store::sections` checks the record header against the row.
fn assert_forged_c_row_refused_on_read(label: &str, store: &mut Store, repository: u128) {
  let forged = store.changesets(repository, 0, 10).unwrap();
  let [row] = forged.as_slice() else {
    panic!("{label}: expected the one forged row, got {forged:?}");
  };
  assert!(
    matches!(
      store.sections(row),
      Err(StoreError::Log(LogError::Corrupt("a changeset's header")))
    ),
    "{label}: lazy read accepted a forged C row"
  );
}

/// Opens `ROWS_FILE` inside `dir`, runs `edit(&mut db, current_applied)`, and checkpoints at
/// `new_applied.unwrap_or(current_applied)`.
fn edit_dir_rows_with_applied(
  dir: &Path,
  new_applied: Option<u64>,
  edit: impl FnOnce(&mut mantle_engine::shard_db::ShardDb<hyper_block::file::DeviceFile>, u64),
) {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  let dev = adopt(&root, ROWS_FILE).unwrap();
  let (config, mem, trunk) = engine_sizing(
    &dev,
    Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    },
  )
  .unwrap();
  let (mut db, applied) = mantle_engine::shard_db::ShardDb::open(dev, config, mem, trunk).unwrap();
  edit(&mut db, applied);
  db.checkpoint(new_applied.unwrap_or(applied)).unwrap();
}

/// Builds a seeded store with one checkpointed record `rec1` and one uncheckpointed `rec2`,
/// returning `(dir, rec1_end, rec2_offset, rec2_len)`.
fn seed_two_record_mid_applied_store(name: &str) -> (ScratchDir, u64, u64, u64) {
  let dir = ScratchDir::new(name);
  let rec2_body = pattern_bytes(400, 17, 3);
  let (r1_end, r2_off, r2_len) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"rec1");
    store.checkpoint().unwrap();
    let r2 = land_for(&mut store, Tool::Git, 1, 2, &rec2_body);
    (r1.end(), r2.offset, r2.len)
  };
  (dir, r1_end, r2_off, r2_len)
}

/// A-946 R4 STATE B1 (`repro_mid_record_applied_overwrites_committed_log`): Do: test positive
/// control (`applied == rec1.end()`), plus all three mid-record `applied >= 168` cases
/// (`mid-rec2-sealed`, `mid-rec1-no-c`, `mid-rec2-damaged`) with 100% well-formed rows.
///
/// Expect: positive control replays `rec2` and appends `rec3` after `rec2`; all three mid-record
/// cases refuse `LogError::Corrupt("a checkpoint offset not at a record boundary")` with zero
/// mutation of `LOG_FILE` or `ROWS_FILE`.
#[test]
fn mid_record_applied_refused_without_mutation_across_sealed_and_damaged_logs() {
  let (pos, _, r2_off, r2_len) = seed_two_record_mid_applied_store("r4-b1-pos");
  let mut reopened = open_store(pos.path());
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 2);
  let r3 = land_for(&mut reopened, Tool::Git, 1, 3, b"rec3");
  assert_eq!(r3.offset, r2_off + r2_len);

  let (c1, r1_end, _, _) = seed_two_record_mid_applied_store("r4-b1-c1");
  edit_dir_rows_with_applied(c1.path(), Some(r1_end + 100), |_, _| {});
  assert_open_refused_digests_unchanged("mid-rec2-sealed", c1.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });

  let c2 = ScratchDir::new("r4-b1-c2");
  let body2 = pattern_bytes(400, 17, 3);
  let r1 = {
    let mut store = open_store(c2.path());
    let loc = land_for(&mut store, Tool::Git, 1, 1, &body2);
    store.checkpoint().unwrap();
    loc
  };
  edit_dir_rows_with_applied(c2.path(), Some(r1.end() - 10), |db, _| {
    db.delete(&changeset_key(1, 1)).unwrap();
  });
  // The persisted `A` anchor still names rec1's frame, which ends past the mid-record `applied`.
  assert_open_refused_digests_unchanged("mid-rec1-no-c-with-p", c2.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
  // Also delete rec1's P rows so rows holds only S/G/[P]/[B]: verify_record_boundary_at still catches it.
  let c2b = ScratchDir::new("r4-b1-c2b");
  let r1b = {
    let mut store = open_store(c2b.path());
    let loc = land_for(&mut store, Tool::Git, 1, 1, &body2);
    store.forget(1, 1).unwrap();
    loc
  };
  edit_dir_rows_with_applied(c2b.path(), Some(r1b.end() - 10), |_, _| {});
  assert_open_refused_digests_unchanged("mid-rec1-no-c-or-p", c2b.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });

  let (c3, r1_end, _, _) = seed_two_record_mid_applied_store("r4-b1-c3");
  edit_dir_rows_with_applied(c3.path(), Some(r1_end + 100), |_, _| {});
  flip_bit_in_file(&c3.path().join(LOG_FILE), 4, 0);
  assert_open_refused_digests_unchanged("mid-rec2-damaged", c3.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
}

/// Encodes a primary `P` row value `(offset, len)` in little-endian wire order.
fn encoded_p_row_value(offset: u64, len: u64) -> [u8; super::CONTENT_VALUE_BYTES] {
  let mut out = [0u8; super::CONTENT_VALUE_BYTES];
  out[..8].copy_from_slice(&offset.to_le_bytes());
  out[8..16].copy_from_slice(&len.to_le_bytes());
  out
}

/// Exercises Cases 1–4 of `repro_open_unvalidated_pb_rows_and_pre_replay_mutation` plus multi-byte
/// `S*` and unknown-prefix rows at `applied >= 168`.
fn assert_r4_b2_unvalidated_pb_cases() {
  let payload_x = b"shared-payload-x-bytes";
  let id_x = *blake3::hash(payload_x).as_bytes();
  let id_y = *blake3::hash(b"second-payload-y-bytes").as_bytes();

  // Case 1: DamagedPreamble + malformed P row + uncheckpointed Rec 2 sharing id_x.
  let c1 = ScratchDir::new("r4-b2-c1");
  {
    let mut store = open_store(c1.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
    store.checkpoint().unwrap();
    let _ = land_for(&mut store, Tool::Git, 2, 1, payload_x);
  }
  edit_dir_rows_with_applied(c1.path(), None, |db, _| {
    db.put(&super::content_key(&id_x), b"bad").unwrap();
  });
  flip_bit_in_file(&c1.path().join(LOG_FILE), 4, 0);
  assert_open_refused_digests_unchanged("dmg-bad-p-replay", c1.path(), |err| {
    matches!(err, StoreError::BadRow)
  });

  // Case 2: Sealed + malformed P row for id_y -> opens in O(1); scrub, read and landing refuse it.
  let c2 = ScratchDir::new("r4-b2-c2");
  {
    let mut store = open_store(c2.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
    store.checkpoint().unwrap();
  }
  edit_dir_rows_with_applied(c2.path(), None, |db, _| {
    db.put(&super::content_key(&id_y), b"bad").unwrap();
  });
  let mut bad_p = assert_opens_then_scrub_refuses("sealed-bad-p-bricks-land", c2.path(), |err| {
    matches!(err, StoreError::BadRow)
  });
  assert!(matches!(
    bad_p.content_place(&id_y),
    Err(StoreError::BadRow)
  ));
  let end_before = bad_p.log().end();
  let landed_y = bad_p.land(
    Header {
      tool: Tool::Git,
      repository: 3,
      sequence: 1,
      judged_over: 0,
      grant: bad_p.grant().id,
      work: 1,
      time_ns: 3,
      sections: 1,
    },
    &[(
      SectionKind::Payload,
      Contents::Bytes(b"second-payload-y-bytes"),
    )],
    &Staging::new(0),
  );
  assert!(matches!(landed_y, Err(StoreError::BadRow)));
  assert_eq!(bad_p.log().end(), end_before);

  // Case 3: Sealed + out-of-bounds P row pointing at offset=0..48 (SLSE seal preamble).
  let c3 = ScratchDir::new("r4-b2-c3");
  let preamble_id = {
    let mut store = open_store(c3.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
    store.checkpoint().unwrap();
    drop(store);
    let log = std::fs::read(c3.path().join(LOG_FILE)).unwrap();
    *blake3::hash(&log[..SEAL_PREAMBLE_BYTES]).as_bytes()
  };
  edit_dir_rows_with_applied(c3.path(), None, |db, _| {
    db.put(
      &super::content_key(&preamble_id),
      &encoded_p_row_value(0, to_u64(SEAL_PREAMBLE_BYTES)),
    )
    .unwrap();
  });
  let mut preamble_p = assert_opens_then_scrub_refuses("p-row-seal-preamble", c3.path(), |err| {
    matches!(err, StoreError::BadRow)
  });
  assert!(matches!(
    preamble_p.content_place(&preamble_id),
    Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble"
    )))
  ));

  assert_r4_b2_untouched_table_cases(payload_x, &id_x, &id_y);
}

/// Cases 4a/4b of A-946 R4 STATE B2 under Rev 21: a malformed `P` alternate key, a ghost `P`/`B`
/// pair past the log's end and an unknown table prefix open in O(1) and are refused by
/// `Store::scrub` (the ghost `P` also where it is read), while a multi-byte `S*` key is still refused
/// by the open's own seal-row lookup with zero mutation.
fn assert_r4_b2_untouched_table_cases(payload_x: &[u8], id_x: &[u8; 32], id_y: &[u8; 32]) {
  for (name, inject) in [
    ("malformed-p-alt-key", 0u8),
    ("ghost-p-and-bad-b", 1),
    ("multibyte-s-key", 2),
    ("unknown-table-prefix", 3),
  ] {
    let dir = ScratchDir::new(&format!("r4-b2-{name}"));
    {
      let mut store = open_store(dir.path());
      let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
      store.checkpoint().unwrap();
    }
    edit_dir_rows_with_applied(dir.path(), None, |db, applied| match inject {
      0 => {
        let mut bad_alt = super::content_key(id_x).to_vec();
        bad_alt.extend_from_slice(&[0x01, 0x02]);
        db.put(&bad_alt, b"").unwrap();
      }
      1 => {
        db.put(
          &super::content_key(id_y),
          &encoded_p_row_value(applied + 88, 34),
        )
        .unwrap();
        db.put(&block_key(applied + 88, 0), b"bad").unwrap();
      }
      2 => db.put(&[SEAL_ROW, 0x01], &[0xAAu8; SEAL_BYTES]).unwrap(),
      _ => db.put(b"Zghost", b"val").unwrap(),
    });
    if inject == 2 {
      assert_open_refused_digests_unchanged(name, dir.path(), |err| {
        matches!(err, StoreError::BadRow)
      });
      continue;
    }
    let mut opened =
      assert_opens_then_scrub_refuses(name, dir.path(), |err| matches!(err, StoreError::BadRow));
    if inject == 1 {
      assert!(matches!(
        opened.content_place(id_y),
        Err(StoreError::Log(LogError::Corrupt(
          "a read past the committed records"
        )))
      ));
    }
  }
}

/// Verifies `texts::read_place` (via `Store::text_whole`) enforces the `SEAL_PREAMBLE_BYTES` floor
/// and the committed `log.end()` ceiling on persisted `P` spans.
fn assert_r4_b2_text_whole_read_bounds(reopened: &mut Store, staging: &Staging) {
  let bad_text_id = [0x44u8; 32];
  let bad_payload_id = [0x55u8; 32];
  let mut t_key = [0u8; 49];
  t_key[0] = b'T';
  t_key[1..17].copy_from_slice(&9u128.to_be_bytes());
  t_key[17..49].copy_from_slice(&bad_text_id);
  let mut t_val = Vec::new();
  t_val.extend_from_slice(&1u64.to_le_bytes());
  t_val.extend_from_slice(&8u64.to_le_bytes());
  t_val.push(0);
  t_val.extend_from_slice(&[0u8; 32]);
  t_val.extend_from_slice(&bad_payload_id);
  t_val.extend_from_slice(&0u64.to_le_bytes());
  t_val.extend_from_slice(&8u64.to_le_bytes());
  reopened.rows_mut().put(&t_key, &t_val).unwrap();
  reopened
    .rows_mut()
    .put(
      &super::content_key(&bad_payload_id),
      &encoded_p_row_value(0, to_u64(SEAL_PREAMBLE_BYTES)),
    )
    .unwrap();
  let mut cache = TextCache::new(1 << 20);
  assert!(matches!(
    reopened.text_whole(staging, 9, &bad_text_id, &mut cache),
    Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble"
    )))
  ));
  let past_end = reopened.log().end() + 16;
  reopened
    .rows_mut()
    .put(
      &super::content_key(&bad_payload_id),
      &encoded_p_row_value(past_end, 16),
    )
    .unwrap();
  assert!(matches!(
    reopened.text_whole(staging, 9, &bad_text_id, &mut cache),
    Err(StoreError::Log(LogError::Corrupt(
      "a read past the committed records"
    )))
  ));
}

/// Exercises Cases 5a & 5b of A-946 R4 STATE B2 with the S5 fix: `Store::begin` plus
/// `Appending::commit` refuses an undecodable `Texts` section before its `SLCC` trailer, leaving
/// `log.end()` unchanged, so a store that then loses its `[B]` marker under both `Sealed` and
/// `DamagedPreamble` reopens cleanly, scrubs clean, and holds only the healthy repository.
fn assert_r4_b2_missing_b_marker_replay_refusal(payload_x: &[u8]) {
  for (label, damage_preamble) in [
    ("sealed-nomark-replay-fail", false),
    ("damaged-nomark-replay-fail", true),
  ] {
    let dir = ScratchDir::new(&format!("r4-b2-{label}"));
    {
      let mut store = open_store(dir.path());
      let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
      store.checkpoint().unwrap();
      let end_before = store.log().end();
      let mut app = store
        .begin(Header {
          tool: Tool::Git,
          repository: 2,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 2,
          sections: 1,
        })
        .unwrap();
      app.section(SectionKind::Texts, 7).unwrap();
      app.piece(b"garbage").unwrap();
      assert!(
        matches!(
          app.commit(),
          Err(LogError::Corrupt("an invalid texts section"))
        ),
        "{label}: Appending::commit accepted an undecodable Texts section"
      );
      assert_eq!(
        store.log().end(),
        end_before,
        "{label}: a refused commit moved the log's end"
      );
    }
    edit_dir_rows_with_applied(dir.path(), None, |db, _| {
      db.delete(&[super::BLOCK_DIGESTS]).unwrap();
    });
    if damage_preamble {
      flip_bit_in_file(&dir.path().join(LOG_FILE), 4, 0);
    }
    let mut reopened = open_store(dir.path());
    assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 1, "{label}");
    assert!(reopened.changesets(2, 0, 10).unwrap().is_empty(), "{label}");
    reopened.scrub().unwrap();
  }
}

/// Exercises Cases 5a & 5b (missing `[B]` marker + uncheckpointed undecodable `Texts` record
/// under `Sealed` and `DamagedPreamble`), direct `read_verified_span_with` and `text_whole`
/// bounds, and the positive control (valid `DamagedPreamble` store repairs after replay).
fn assert_r4_b2_deferred_mutation_and_preamble_read_cases() {
  let payload_x = b"shared-payload-x-bytes";
  let id_x = *blake3::hash(payload_x).as_bytes();
  let staging = Staging::new(0);

  let pos = ScratchDir::new("r4-b2-pos");
  {
    let mut store = open_store(pos.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, payload_x);
    store.checkpoint().unwrap();
  }
  flip_bit_in_file(&pos.path().join(LOG_FILE), 4, 0);
  let mut reopened = open_store(pos.path());
  let got = reopened
    .piece(&staging, &id_x, to_u64(payload_x.len()), 0)
    .unwrap()
    .unwrap();
  assert_eq!(got.as_ref(), payload_x);
  assert!(matches!(
    reopened.read_verified_span(&id_x, (0, to_u64(SEAL_PREAMBLE_BYTES)), (0, 8)),
    Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble"
    )))
  ));
  assert_r4_b2_text_whole_read_bounds(&mut reopened, &staging);
  assert_r4_b2_missing_b_marker_replay_refusal(payload_x);
}

/// A-946 R4 STATE B2 (`repro_open_unvalidated_pb_rows_and_pre_replay_mutation`): Do: exercise
/// malformed/out-of-bounds `P`/`B`/`S*`/unknown rows at `applied >= 168`, `SLSE` preamble reads via
/// `read_verified_span`, and failed replay with missing `[B]` marker across `Sealed` and
/// `DamagedPreamble`, plus positive control.
///
/// Expect: every invalid case refuses cleanly with zero mutation of `LOG_FILE` or `ROWS_FILE`;
/// direct reads below `SEAL_PREAMBLE_BYTES` refuse `LogError::Corrupt`; valid `DamagedPreamble`
/// stores self-repair after replay and serve payloads intact.
#[test]
fn unvalidated_pb_rows_preamble_reads_and_pre_replay_mutations_refused() {
  assert_r4_b2_unvalidated_pb_cases();
  assert_r4_b2_deferred_mutation_and_preamble_read_cases();
}

/// Exercises Case 1 of A-946 R4 STATE B3: `Store::land` with undecodable `Texts` refuses `BadRow`
/// before `SLCC`, leaving `log.end()` unchanged so a subsequent healthy landing and `Store::open`
/// restart succeed.
fn assert_r4_b3_land_invalid_texts_case(staging: &Staging) {
  let c1 = ScratchDir::new("r4-b3-c1");
  {
    let mut store = open_store(c1.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"healthy-repo-1");
    let end_before = store.log().end();
    let refused = store.land(
      Header {
        tool: Tool::Mercurial,
        repository: 2,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 2,
        sections: 1,
      },
      &[(SectionKind::Texts, Contents::Bytes(b"not-valid-texts"))],
      staging,
    );
    assert!(matches!(
      refused,
      Err(StoreError::Log(LogError::Corrupt(
        "an invalid texts section"
      )))
    ));
    assert_eq!(store.log().end(), end_before);
    let _ = land_for(&mut store, Tool::Git, 1, 2, b"healthy-repo-1-seq2");
  }
  let mut reopened1 = open_store(c1.path());
  assert_eq!(reopened1.changesets(1, 0, 10).unwrap().len(), 2);
  assert!(reopened1.changesets(2, 0, 10).unwrap().is_empty());
}

/// Exercises Case 2 of A-946 R4 STATE B3: a sliced landing with undecodable `Texts` refuses
/// `BadRow` before `SLCC`, leaving `log.end()` unchanged so `checkpoint()` and `Store::open`
/// restart cleanly without further landings.
fn assert_r4_b3_sliced_invalid_texts_case() {
  let c2 = ScratchDir::new("r4-b3-c2");
  {
    let mut store = open_store(c2.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"healthy-repo-1");
    let end_before = store.log().end();
    store
      .open_landing(Header {
        tool: Tool::Git,
        repository: 2,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 2,
        sections: 1,
      })
      .unwrap();
    store.landing_section(SectionKind::Texts, 15).unwrap();
    store.landing_part(b"not-valid-texts").unwrap();
    assert!(matches!(
      store.commit_landing(),
      Err(StoreError::Log(LogError::Corrupt(
        "an invalid texts section"
      )))
    ));
    assert_eq!(store.log().end(), end_before);
    store.checkpoint().unwrap();
  }
  let mut reopened2 = open_store(c2.path());
  assert_eq!(reopened2.changesets(1, 0, 10).unwrap().len(), 1);
  assert!(reopened2.changesets(2, 0, 10).unwrap().is_empty());
}

/// A-946 R4 STATE B3 (`repro_land_invalid_texts_bricks_store` &
/// `repro_refused_texts_landing_wedges_open`): Do: land a valid `Texts` changeset (positive
/// control), then land invalid `Texts` via (1) `Store::land` (with and without subsequent
/// `Store::checkpoint()`) and (2) sliced `open_landing` / `landing_section` / `landing_part` /
/// `commit_landing`.
///
/// Expect: valid `Texts` survives restart; every invalid `Texts` landing refuses `BadRow` BEFORE
/// writing an `SLCC` trailer (leaving `log.end()` unchanged) so subsequent landings, checkpoints,
/// and `Store::open` restarts succeed cleanly with all healthy repositories intact.
#[test]
fn invalid_texts_landing_refused_before_commit_without_bricking_reopen() {
  let staging = Staging::new(0);
  let pos = ScratchDir::new("r4-b3-pos");
  let body = b"hello-valid-text";
  let body_id = *blake3::hash(body).as_bytes();
  let encoded = texts::encode(&[TextEntry {
    path: b"file.txt".to_vec(),
    tool_id: vec![1, 2, 3],
    text: body_id,
    len: to_u64(body.len()),
    base: None,
    place: Place {
      payload: body_id,
      offset: 0,
      len: to_u64(body.len()),
    },
    form: texts::Form::Raw,
  }]);
  {
    let mut store = open_store(pos.path());
    store
      .land(
        Header {
          tool: Tool::Git,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 2,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(body)),
          (SectionKind::Texts, Contents::Bytes(&encoded)),
        ],
        &staging,
      )
      .unwrap();
  }
  let mut reopened_pos = open_store(pos.path());
  let mut cache = TextCache::new(1 << 20);
  assert_eq!(
    reopened_pos
      .text_whole(&staging, 1, &body_id, &mut cache)
      .unwrap(),
    Some(body.as_slice())
  );
  assert_r4_b3_land_invalid_texts_case(&staging);
  assert_r4_b3_sliced_invalid_texts_case();
}

/// Encodes an unsealed `SLCC` trailer (`identity || SLCC || record_len || crc32c`) for hostile
/// mid-payload boundary tests.
fn encoded_unsealed_slcc_trailer(identity: &[u8; 32], record_len: u64) -> [u8; TRAILER_BYTES] {
  let mut out = [0u8; TRAILER_BYTES];
  out[..32].copy_from_slice(identity);
  out[32..36].copy_from_slice(b"SLCC");
  out[36..44].copy_from_slice(&record_len.to_le_bytes());
  let crc = mantle_crc::crc32c(&out[..44]);
  out[44..48].copy_from_slice(&crc.to_le_bytes());
  out
}

/// Encodes a `C` row value with explicit `(offset, len, identity)`.
fn encoded_c_row_with_identity(offset: u64, len: u64, identity: &[u8; 32]) -> [u8; VALUE_BYTES] {
  let mut val = encoded_c_row_value(offset, len);
  val[super::V_IDENTITY..super::V_TOOL].copy_from_slice(identity);
  val
}

/// Seeds a two-record checkpointed store, optionally lands an uncheckpointed third record, flips
/// one bit in record 2's `SLCC` trailer at `trailer_delta`, and asserts `Store::open` succeeds.
fn assert_r5_boundary_trailer_flip_case(name: &str, with_tail: bool, trailer_delta: u64) {
  let dir = ScratchDir::new(name);
  let r2_end = {
    let mut store = open_store(dir.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"rec1-healthy-payload");
    let r2 = land_for(&mut store, Tool::Git, 1, 2, b"rec2-boundary-payload");
    store.checkpoint().unwrap();
    if with_tail {
      let _ = land_for(&mut store, Tool::Git, 1, 3, b"rec3-uncheckpointed-tail");
    }
    r2.end()
  };
  let trailer_start = r2_end - to_u64(TRAILER_BYTES);
  flip_bit_in_file(&dir.path().join(LOG_FILE), trailer_start + trailer_delta, 0);
  let mut reopened = open_store(dir.path());
  let expected_rows = if with_tail { 3 } else { 2 };
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), expected_rows);
  let staging = Staging::new(0);
  let r1_bytes = b"rec1-healthy-payload";
  let r1_id = *blake3::hash(r1_bytes).as_bytes();
  let got = reopened
    .piece(&staging, &r1_id, to_u64(r1_bytes.len()), 0)
    .unwrap()
    .unwrap();
  assert_eq!(got.as_ref(), r1_bytes);
}

/// A-946 R5 WIRE/STATE (`repro-boundary-trailer`, `repro_boundary_trailer_bitflip_bricks_open`,
/// `case-1d`): Do: flip 1 bit in the last checkpointed record's `SLCC` trailer (magic and CRC)
/// both with an uncheckpointed trailing record and after clean shutdown.
///
/// Expect: `Store::open` verifies the sealed `SLCS` header and closed `S_TAG` section heads from
/// the unique boundary `C` row and opens cleanly, keeping prior changesets and replaying any tail.
#[test]
fn r5_boundary_trailer_flip_recovers_with_tail_and_clean_shutdown() {
  assert_r5_boundary_trailer_flip_case("r5-trl-tail-magic", true, 32);
  assert_r5_boundary_trailer_flip_case("r5-trl-clean-crc", false, 46);
}

/// Fault injection timing for [`assert_r5_forget_tail_case`].
#[derive(Clone, Copy)]
enum R5ForgetTailFlip {
  /// Flip byte at `r2.offset + rel` before `Store::forget`.
  BeforeForget(u64),
  /// Flip byte at `r2.offset + rel` after healthy `Store::forget` and drop.
  AfterForgetHeader(u64),
  /// Flip last byte of `r2`'s `SLCC` trailer after healthy `Store::forget` and drop.
  AfterForgetTrailer,
}

/// Exercises one forgotten-tail media-fault scenario and asserts Repo 1 reopens intact.
fn assert_r5_forget_tail_case(name: &str, flip: R5ForgetTailFlip) {
  let dir = ScratchDir::new(name);
  let repo1_bytes = b"repo1-precious-data";
  let (r2_off, r2_end) = {
    let mut store = open_store(dir.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, repo1_bytes);
    let r2 = land_for(&mut store, Tool::Git, 2, 1, b"repo2-tail-data");
    if let R5ForgetTailFlip::BeforeForget(rel) = flip {
      flip_bit_in_file(&dir.path().join(LOG_FILE), r2.offset + rel, 0);
    }
    assert!(store.forget(2, 1).unwrap() > 0);
    (r2.offset, r2.end())
  };
  match flip {
    R5ForgetTailFlip::BeforeForget(_) => {}
    R5ForgetTailFlip::AfterForgetHeader(rel) => {
      flip_bit_in_file(&dir.path().join(LOG_FILE), r2_off + rel, 0);
    }
    R5ForgetTailFlip::AfterForgetTrailer => {
      flip_bit_in_file(&dir.path().join(LOG_FILE), r2_end - 1, 0);
    }
  }
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 1);
  assert!(reopened.changesets(2, 0, 10).unwrap().is_empty());
  let staging = Staging::new(0);
  let r1_id = *blake3::hash(repo1_bytes).as_bytes();
  let got = reopened
    .piece(&staging, &r1_id, to_u64(repo1_bytes.len()), 0)
    .unwrap()
    .unwrap();
  assert_eq!(got.as_ref(), repo1_bytes);
}

/// A-946 R5 STATE B1 (`repro_forget_damaged_tail_and_trailer_flip_bricks_open`): Do: exercise
/// forgetting a tail record with a damaged header (1A), damaged `S_TAG` (1B), healthy forget then
/// dead-tail header flip (1C), healthy forget then dead-tail trailer flip via `max_prior_end`
/// (1E), and forgetting the sole record then flipping its trailer via `preamble_len` (1F).
///
/// Expect: every legitimate forgotten-tail store reopens cleanly with healthy sibling repos intact.
#[test]
fn r5_forget_damaged_tail_and_dead_tail_flips_recover() {
  assert_r5_forget_tail_case("r5-forget-1a-hdr", R5ForgetTailFlip::BeforeForget(8));
  assert_r5_forget_tail_case(
    "r5-forget-1b-stag",
    R5ForgetTailFlip::BeforeForget(to_u64(HEADER_BYTES) + 2),
  );
  assert_r5_forget_tail_case(
    "r5-forget-1c-dead-hdr",
    R5ForgetTailFlip::AfterForgetHeader(8),
  );
  assert_r5_forget_tail_case(
    "r5-forget-1e-dead-trl",
    R5ForgetTailFlip::AfterForgetTrailer,
  );

  let solo = ScratchDir::new("r5-forget-1f-solo-trl");
  let r1_end = {
    let mut store = open_store(solo.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"sole-forgotten-record");
    assert!(store.forget(1, 1).unwrap() > 0);
    r1.end()
  };
  flip_bit_in_file(&solo.path().join(LOG_FILE), r1_end - 1, 0);
  let mut reopened = open_store(solo.path());
  assert!(reopened.changesets(1, 0, 10).unwrap().is_empty());
  assert_eq!(reopened.log().end(), r1_end);
}

/// Embeds an unsealed `SLCC` trailer inside a committed record's payload and rewrites `ROWS_FILE`
/// to checkpoint mid-record with a matching crafted `C` row (`fake_start > 48` when
/// `start_at_preamble` is false, `fake_start == 48` when true).
fn assert_r5_unsealed_slcc_bypass_refused(name: &str, start_at_preamble: bool) {
  let dir = ScratchDir::new(name);
  let fake_id = [0xAAu8; 32];
  let embed_at = 150usize;
  let preamble = to_u64(SEAL_PREAMBLE_BYTES);
  let first_payload_off = preamble + to_u64(HEADER_BYTES) + to_u64(SECTION_HEAD_BYTES);
  let mid_applied = first_payload_off + to_u64(embed_at) + to_u64(TRAILER_BYTES);
  let fake_record_len = if start_at_preamble {
    mid_applied - preamble
  } else {
    crate::log::MIN_RECORD_BYTES
  };
  let fake_start = mid_applied - fake_record_len;
  let fake_trailer = encoded_unsealed_slcc_trailer(&fake_id, fake_record_len);
  let mut payload = vec![0x55u8; 400];
  payload[embed_at..embed_at + TRAILER_BYTES].copy_from_slice(&fake_trailer);
  let payload_id = *blake3::hash(&payload).as_bytes();
  let rec1_payload_off = {
    let mut store = open_store(dir.path());
    let staging = Staging::new(0);
    let rec1 = store
      .land(
        Header {
          tool: Tool::Git,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 1,
        },
        &[(SectionKind::Payload, Contents::Bytes(&payload))],
        &staging,
      )
      .unwrap();
    let sec_off = store.log().sections(&rec1).unwrap()[0].offset;
    store.checkpoint().unwrap();
    sec_off
  };
  assert_eq!(rec1_payload_off, first_payload_off);
  edit_dir_rows_with_applied(dir.path(), Some(mid_applied), |db, _| {
    db.delete(&changeset_key(1, 1)).unwrap();
    db.delete(&super::content_key(&payload_id)).unwrap();
    db.put(
      &changeset_key(99, 1),
      &encoded_c_row_with_identity(fake_start, fake_record_len, &fake_id),
    )
    .unwrap();
  });
  assert_open_refused_digests_unchanged(name, dir.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
}

/// A-946 R5 STATE B2 (`repro_unsealed_slcc_in_payload_bypasses_record_boundary`): Do: embed an
/// unsealed `SLCC` trailer inside user payload bytes with a matching crafted `C` row at both
/// `fake_start > SEAL_PREAMBLE_BYTES` and `fake_start == SEAL_PREAMBLE_BYTES`.
///
/// Expect: both cases refuse `LogError::Corrupt("a checkpoint offset not at a record boundary")`
/// with zero mutation of `LOG_FILE` or `ROWS_FILE`.
#[test]
fn r5_unsealed_slcc_in_payload_with_crafted_c_row_refused() {
  assert_r5_unsealed_slcc_bypass_refused("r5-slcc-mid-payload", false);
  assert_r5_unsealed_slcc_bypass_refused("r5-slcc-at-preamble", true);
}

/// A-946 R5 WIRE P3 (`BoundaryMatch::Conflict` and `boundary_row` disagreement): Do: inject
/// (1) a second `C` row also ending at `applied` (`BoundaryMatch::Conflict`) and (2) a single `C`
/// row ending at `applied` whose identity disagrees with the intact `SLCC` trailer.
///
/// Expect: both refuse `LogError::Corrupt("a checkpoint offset not at a record boundary")` with
/// zero mutation of `LOG_FILE` or `ROWS_FILE`.
#[test]
fn r5_boundary_conflict_and_disagreement_refused() {
  let conflict = ScratchDir::new("r5-boundary-conflict");
  let r1 = {
    let mut store = open_store(conflict.path());
    let loc = land_for(&mut store, Tool::Git, 1, 1, b"conflict-payload");
    store.checkpoint().unwrap();
    loc
  };
  edit_dir_rows_with_applied(conflict.path(), None, |db, _| {
    db.put(
      &changeset_key(99, 1),
      &encoded_c_row_with_identity(r1.offset, r1.len, &r1.identity),
    )
    .unwrap();
  });
  let mut conflicted =
    assert_opens_then_scrub_refuses("boundary-conflict", conflict.path(), |err| {
      matches!(
        err,
        StoreError::Log(LogError::Corrupt(
          "a checkpoint offset not at a record boundary"
        ))
      )
    });
  assert_forged_c_row_refused_on_read("boundary-conflict", &mut conflicted, 99);

  let disagree = ScratchDir::new("r5-boundary-disagree");
  let r1_d = {
    let mut store = open_store(disagree.path());
    let loc = land_for(&mut store, Tool::Git, 1, 1, b"disagree-payload");
    store.checkpoint().unwrap();
    loc
  };
  let mut wrong_id = r1_d.identity;
  wrong_id[0] ^= 0xFF;
  edit_dir_rows_with_applied(disagree.path(), None, |db, _| {
    db.put(
      &changeset_key(1, 1),
      &encoded_c_row_with_identity(r1_d.offset, r1_d.len, &wrong_id),
    )
    .unwrap();
  });
  let _ = assert_opens_then_scrub_refuses("boundary-disagree", disagree.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
}

/// A-946 R5 STATE (`run_seal_read`): Do: call `Store::read` and `ChangesetLog::read_at` with
/// offsets inside `[0, SEAL_PREAMBLE_BYTES)`.
///
/// Expect: every read below `SEAL_PREAMBLE_BYTES` refuses
/// `LogError::Corrupt("a read inside the store seal preamble")`.
#[test]
fn r5_store_read_refuses_seal_preamble() {
  let dir = ScratchDir::new("r5-seal-read");
  let store = open_store(dir.path());
  for (offset, len) in [(0u64, to_u64(SEAL_PREAMBLE_BYTES)), (47, 1), (0, 0)] {
    assert!(
      matches!(
        store.read(offset, len),
        Err(StoreError::Log(LogError::Corrupt(
          "a read inside the store seal preamble"
        )))
      ),
      "Store::read({offset}, {len}) must refuse preamble read"
    );
  }
  let mut buf = [0u8; 8];
  assert!(matches!(
    store.log().read_at(&mut buf, 0),
    Err(LogError::Corrupt("a read inside the store seal preamble"))
  ));
}

/// Builds a `Raw` `TextEntry` for `r5_multi_texts_record_forget_preserves_keeper_and_cleans_all_sections`.
fn r5_text_entry(path: &[u8], whole: &[u8], payload: &[u8], offset: u64) -> TextEntry {
  TextEntry {
    path: path.to_vec(),
    tool_id: Vec::new(),
    text: *blake3::hash(whole).as_bytes(),
    len: to_u64(whole.len()),
    base: None,
    place: Place {
      payload: *blake3::hash(payload).as_bytes(),
      offset,
      len: to_u64(whole.len()),
    },
    form: texts::Form::Raw,
  }
}

/// Seeds a store where changeset 1 lands `"world"` in one `Texts` section and changeset 2 lands
/// `"hello"` in a first `Texts` section and `"world"` in a second `Texts` section.
fn seed_r5_multi_texts_store(dir: &Path) -> ([u8; 32], [u8; 32]) {
  let staging = Staging::new(0);
  let mut store = open_store(dir);
  let pay1 = b"world";
  let t1 = texts::encode(&[r5_text_entry(b"b", b"world", pay1, 0)]);
  store
    .land(
      Header {
        tool: Tool::Git,
        repository: 7,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 2,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(pay1)),
        (SectionKind::Texts, Contents::Bytes(&t1)),
      ],
      &staging,
    )
    .unwrap();
  let pay2 = b"hello-world";
  let first = texts::encode(&[r5_text_entry(b"a", b"hello", pay2, 0)]);
  let second = texts::encode(&[r5_text_entry(b"c", b"world", pay2, 6)]);
  store
    .land(
      Header {
        tool: Tool::Git,
        repository: 7,
        sequence: 2,
        judged_over: 1,
        grant: store.grant().id,
        work: 2,
        time_ns: 2,
        sections: 3,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(pay2)),
        (SectionKind::Texts, Contents::Bytes(&first)),
        (SectionKind::Texts, Contents::Bytes(&second)),
      ],
      &staging,
    )
    .unwrap();
  store.checkpoint().unwrap();
  (
    *blake3::hash(b"hello").as_bytes(),
    *blake3::hash(b"world").as_bytes(),
  )
}

/// Verifies forgetting changeset 1 moves `T("world")` to changeset 2 durably on disk.
fn assert_r5_multi_texts_forget_first_owner(dir: &Path, world: &[u8; 32]) {
  let mut store = open_store(dir);
  assert_eq!(
    store.text_row(7, world).unwrap().map(|r| r.sequence),
    Some(1)
  );
  assert!(store.forget(7, 1).unwrap() > 0);
  assert_eq!(
    store.text_row(7, world).unwrap().map(|r| r.sequence),
    Some(2)
  );
  store.checkpoint().unwrap();
}

/// Verifies reopening sees `T("world")` on changeset 2 and forgetting changeset 2 removes both
/// `"hello"` and `"world"` across its two `Texts` sections.
fn assert_r5_multi_texts_forget_second_owner(dir: &Path, hello: &[u8; 32], world: &[u8; 32]) {
  let mut reopened = open_store(dir);
  assert_eq!(
    reopened.text_row(7, world).unwrap().map(|r| r.sequence),
    Some(2)
  );
  assert!(reopened.forget(7, 2).unwrap() > 0);
  assert!(reopened.text_row(7, hello).unwrap().is_none());
  assert!(reopened.text_row(7, world).unwrap().is_none());
}

/// A-946 R5 STATE (`multi_texts_keeper`): Do: land a changeset with two `Texts` sections (both
/// live and rebuilt from `LOG_FILE`), forget the earlier owner of a shared text in the second
/// `Texts` section, then forget the multi-`Texts` changeset itself.
///
/// Expect: forgetting changeset 1 moves `T("world")` to keeper 2 across checkpoint + reopen (and
/// identically after `ROWS_FILE` rebuild), and forgetting changeset 2 removes both `"hello"` and
/// `"world"` cleanly with zero leaked `T` rows.
#[test]
fn r5_multi_texts_record_forget_preserves_keeper_and_cleans_all_sections() {
  let live = ScratchDir::new("r5-multi-texts-live");
  let (hello, world) = seed_r5_multi_texts_store(live.path());
  assert_r5_multi_texts_forget_first_owner(live.path(), &world);
  assert_r5_multi_texts_forget_second_owner(live.path(), &hello, &world);

  let rebuilt = ScratchDir::new("r5-multi-texts-rebuilt");
  let (_, world_r) = seed_r5_multi_texts_store(rebuilt.path());
  let rebuilt_only = ScratchDir::new("r5-multi-texts-rebuilt-only");
  create_file_with(
    &rebuilt_only.path().join(LOG_FILE),
    &std::fs::read(rebuilt.path().join(LOG_FILE)).unwrap(),
  );
  let mut store = open_store(rebuilt_only.path());
  assert!(store.forget(7, 1).unwrap() > 0);
  assert_eq!(
    store.text_row(7, &world_r).unwrap().map(|r| r.sequence),
    Some(2)
  );
}

/// Encodes a valid zero-section committed record at `offset` for the budget-exhaustion storm tail.
fn encode_r5_zero_section_record(
  seq: u64,
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> [u8; HEADER_BYTES + TRAILER_BYTES] {
  let mut hdr = [0u8; HEADER_BYTES];
  encode_r5_storm_header(seq, 0, offset, seal, &mut hdr);
  let mut hasher = blake3::Hasher::new_keyed(seal);
  hasher.update(&offset.to_le_bytes());
  hasher.update(&hdr);
  let id = *hasher.finalize().as_bytes();
  let trl = encoded_unsealed_slcc_trailer(&id, crate::log::MIN_RECORD_BYTES);
  let mut out = [0u8; HEADER_BYTES + TRAILER_BYTES];
  out[..HEADER_BYTES].copy_from_slice(&hdr);
  out[HEADER_BYTES..].copy_from_slice(&trl);
  out
}

/// Appends a known-seal `Verify::Broken` cursor-storm tail past `base` that exhausts
/// `ResyncBudget` during `ChangesetLog::recover_sealed`.
fn append_r5_budget_exhaustion_tail(log_path: &Path, seal: &[u8; SEAL_BYTES], base: u64) {
  let zero_len = HEADER_BYTES + TRAILER_BYTES;
  let count = 16usize;
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES + zero_len;
  let shared_body = 65_536usize;
  let open_pos = count * stride + shared_body;
  let total = open_pos + SECTION_HEAD_BYTES;
  let mut tail = vec![0xA5u8; total];
  for idx in 0..count {
    let rel = idx * stride;
    let hdr_off = base + to_u64(rel);
    let head_off = hdr_off + to_u64(HEADER_BYTES);
    let body_off = head_off + to_u64(SECTION_HEAD_BYTES);
    let sec_len = base + to_u64(open_pos) - body_off;
    let mut hdr = [0u8; HEADER_BYTES];
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_r5_storm_header(to_u64(idx + 10), 2, hdr_off, seal, &mut hdr);
    encode_r5_storm_closed_head(sec_len, head_off, seal, &mut head);
    tail[rel..rel + HEADER_BYTES].copy_from_slice(&hdr);
    tail[rel + HEADER_BYTES..rel + HEADER_BYTES + SECTION_HEAD_BYTES].copy_from_slice(&head);
    let v_rel = rel + HEADER_BYTES + SECTION_HEAD_BYTES;
    let v_rec = encode_r5_zero_section_record(to_u64(idx + 10), base + to_u64(v_rel), seal);
    tail[v_rel..v_rel + zero_len].copy_from_slice(&v_rec);
  }
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  encode_r5_storm_open_head(to_u64(total), base + to_u64(open_pos), seal, &mut open_head);
  tail[open_pos..open_pos + SECTION_HEAD_BYTES].copy_from_slice(&open_head);
  let mut file = std::fs::OpenOptions::new()
    .write(true)
    .open(log_path)
    .unwrap();
  file.seek(SeekFrom::Start(base)).unwrap();
  file.write_all(&tail).unwrap();
  file.sync_data().unwrap();
}

/// Encodes a valid `FORMAT = 4` header with `sections` sections at `offset` for the
/// `r5_store_open_refuses_budget_exhausted_log` storm tail.
fn encode_r5_storm_header(
  seq: u64,
  sections: u16,
  offset: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; HEADER_BYTES],
) {
  out[0..4].copy_from_slice(b"SLCS");
  out[4..6].copy_from_slice(&FORMAT.to_le_bytes());
  out[6] = Tool::Git.byte();
  out[7] = 0;
  out[8..24].copy_from_slice(&1u128.to_le_bytes());
  out[24..32].copy_from_slice(&seq.to_le_bytes());
  out[32..40].copy_from_slice(&seq.saturating_sub(1).to_le_bytes());
  out[40..48].copy_from_slice(&1u64.to_le_bytes());
  out[48..56].copy_from_slice(&seq.to_le_bytes());
  out[56..64].copy_from_slice(&seq.to_le_bytes());
  out[64..66].copy_from_slice(&sections.to_le_bytes());
  out[66..68].copy_from_slice(&0u16.to_le_bytes());
  out[68..76].copy_from_slice(&offset.to_le_bytes());
  out[76..84].copy_from_slice(&[0u8; 8]);
  let crc = mantle_crc::crc32c_extend(
    mantle_crc::crc32c_extend(mantle_crc::crc32c(seal), &offset.to_le_bytes()),
    &out[..84],
  );
  out[84..88].copy_from_slice(&crc.to_le_bytes());
}

/// Encodes a closed `S_TAG`-authenticated section head (with intentionally wrong body CRC `0`) for
/// the budget-exhaustion storm tail.
fn encode_r5_storm_closed_head(
  len: u64,
  head_off: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; SECTION_HEAD_BYTES],
) {
  let kind = 0x33u8; // KIND_PAYLOAD
  let mut hasher = blake3::Hasher::new_keyed(seal);
  hasher.update(b"slates-log-section-head-v3\0");
  hasher.update(&head_off.to_le_bytes());
  hasher.update(&[kind, 0]);
  hasher.update(&len.to_le_bytes());
  hasher.update(&0u32.to_le_bytes());
  let digest = hasher.finalize();
  out[0] = kind;
  out[1] = 0;
  out[2..4].copy_from_slice(&digest.as_bytes()[..2]);
  out[4..12].copy_from_slice(&len.to_le_bytes());
  out[12..16].copy_from_slice(&0u32.to_le_bytes());
}

/// Encodes an authenticated open-section head at `head_off` exceeding EOF for the storm tail.
fn encode_r5_storm_open_head(
  declared_len: u64,
  head_off: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; SECTION_HEAD_BYTES],
) {
  out[0] = 0x33u8; // KIND_PAYLOAD
  out[1] = 0x80u8; // SECTION_OPEN_FLAG
  out[2..4].copy_from_slice(&0u16.to_le_bytes());
  out[4..12].copy_from_slice(&declared_len.to_le_bytes());
  let crc = mantle_crc::crc32c_extend(
    mantle_crc::crc32c_extend(mantle_crc::crc32c(seal), &head_off.to_le_bytes()),
    &out[..12],
  );
  out[12..16].copy_from_slice(&crc.to_le_bytes());
}

/// A-946 R5 WIRE P4: Do: append an uncheckpointed cursor-storm tail past a healthy checkpointed
/// record that exhausts `ResyncBudget` during replay, then call `Store::open`.
///
/// Expect: `Store::open` refuses `LogError::Corrupt("resync read budget exhausted")` without
/// mutating `LOG_FILE` or `ROWS_FILE` (preventing writable open from overwriting skipped records).
#[test]
fn r5_store_open_refuses_budget_exhausted_log() {
  let dir = ScratchDir::new("r5-budget-exhausted-open");
  let (seal, r1_end) = {
    let mut store = open_store(dir.path());
    let r1 = land_for(&mut store, Tool::Git, 1, 1, b"healthy-checkpointed-record");
    store.checkpoint().unwrap();
    (store.seal(), r1.end())
  };
  append_r5_budget_exhaustion_tail(&dir.path().join(LOG_FILE), &seal, r1_end);
  assert_open_refused_digests_unchanged("budget-exhausted-open", dir.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt("resync read budget exhausted"))
    )
  });
}

/// A-946 R5 STATE nit (`validate_block_row`): Do: inject a ghost `B` row at `(136, 0)` into a
/// small checkpoint whose total payload is under `PIECE_BYTES`, and compare against a legitimate
/// `PIECE_BYTES + 1` multi-piece checkpoint.
///
/// Expect: the ghost `B` row refuses `StoreError::BadRow` with zero mutation of disk, while the
/// legitimate multi-piece checkpoint opens cleanly.
#[test]
fn r5_ghost_block_row_in_small_checkpoint_refused() {
  let small = ScratchDir::new("r5-ghost-b-small");
  {
    let mut store = open_store(small.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"tiny-20-byte-payload");
    store.checkpoint().unwrap();
  }
  let first_payload_off =
    to_u64(SEAL_PREAMBLE_BYTES) + to_u64(HEADER_BYTES) + to_u64(SECTION_HEAD_BYTES);
  edit_dir_rows_with_applied(small.path(), None, |db, _| {
    db.put(&block_key(first_payload_off, 0), &[0x7Au8; 32])
      .unwrap();
  });
  let mut ghost =
    assert_opens_then_scrub_refuses("ghost-b-small-checkpoint", small.path(), |err| {
      matches!(err, StoreError::BadRow)
    });
  let tiny = b"tiny-20-byte-payload";
  let staging = Staging::new(0);
  let served = ghost
    .piece(
      &staging,
      blake3::hash(tiny).as_bytes(),
      to_u64(tiny.len()),
      0,
    )
    .unwrap()
    .unwrap();
  assert_eq!(
    served.as_ref(),
    tiny,
    "a ghost B row a single-piece read never consults leaves the payload served intact"
  );

  let multi = ScratchDir::new("r5-valid-b-multi");
  let large = pattern_bytes(PIECE_BYTES + 1, 29, 7);
  {
    let mut store = open_store(multi.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, &large);
    store.checkpoint().unwrap();
  }
  let mut reopened = open_store(multi.path());
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 1);
}

/// Polls an immediately-ready future with `Waker::noop()` for unit-testing `read_section_with`.
fn poll_ready<T>(fut: impl core::future::Future<Output = T>) -> T {
  let mut pinned = std::pin::pin!(fut);
  let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
  match pinned.as_mut().poll(&mut cx) {
    std::task::Poll::Ready(val) => val,
    std::task::Poll::Pending => panic!("expected immediately ready future"),
  }
}

/// A-946 R5 WIRE P4 (`StoreHandle::read_section_with` oversized piece guard): Do: call
/// `StoreHandle::read_section_with` with `read_piece` callbacks returning (1) a single piece past
/// `section.len`, (2) a second piece past `rest`, and (3) an empty piece.
///
/// Expect: every case refuses `OwnerError::Store(StoreError::Log(LogError::Corrupt("a section's
/// bytes")))` before appending past the pre-reserved section length.
#[test]
fn r5_read_section_with_refuses_oversized_piece_before_append() {
  let section = crate::log::Section {
    kind: SectionKind::Record,
    offset: to_u64(SEAL_PREAMBLE_BYTES + HEADER_BYTES + SECTION_HEAD_BYTES),
    len: 16,
    crc: 0,
  };
  let mk = || crate::owner::SectionAt {
    section,
    inline: None,
  };
  let is_corrupt = |res: Result<Vec<u8>, crate::owner::OwnerError>| {
    matches!(
      res,
      Err(crate::owner::OwnerError::Store(StoreError::Log(
        LogError::Corrupt("a section's bytes")
      )))
    )
  };
  assert!(is_corrupt(poll_ready(
    crate::owner::StoreHandle::read_section_with(mk(), |_, _| {
      core::future::ready(Ok([0x42u8; 17].to_vec()))
    })
  )));
  let mut calls = 0u8;
  assert!(is_corrupt(poll_ready(
    crate::owner::StoreHandle::read_section_with(mk(), |_, _| {
      calls = calls.saturating_add(1);
      let chunk = if calls == 1 {
        [0x42u8; 8].to_vec()
      } else {
        [0x42u8; 9].to_vec()
      };
      core::future::ready(Ok(chunk))
    })
  )));
  assert!(is_corrupt(poll_ready(
    crate::owner::StoreHandle::read_section_with(mk(), |_, _| {
      core::future::ready(Ok(Vec::new()))
    })
  )));
}

/// Overwrites `bytes` at `offset` in `path` and flushes durably for R6 fault-injection tests.
fn overwrite_bytes_in_file(path: &Path, offset: u64, bytes: &[u8]) {
  let mut file = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open(path)
    .unwrap();
  file.seek(SeekFrom::Start(offset)).unwrap();
  file.write_all(bytes).unwrap();
  file.sync_all().unwrap();
}

/// Asserts `dir` reopens cleanly with `(repo, 1)` carrying `expected_payload`.
fn assert_r6_reopen_keeps_repo_payload(dir: &Path, repo: u128, expected_payload: &[u8]) {
  let mut reopened = open_store(dir);
  let rows = reopened.changesets(repo, 0, 10).unwrap();
  assert_eq!(rows.len(), 1);
  let got = read_piece_whole(&mut reopened, expected_payload);
  assert_eq!(got.as_deref(), Some(expected_payload));
}

/// R6 Blocker 1 Case 1A: two consecutive forgotten tail records + 1-bit flip in tail trailer.
fn assert_r6_case_1a_two_forgotten_tails() {
  let dir = ScratchDir::new("r6-1a-two-forgotten");
  let body1 = b"r6-healthy-repo1-1a";
  let r3_end = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, body1);
    let _r2 = land_for(&mut store, Tool::Git, 2, 1, b"abandoned-1");
    assert!(store.forget(2, 1).unwrap() > 0);
    let r3 = land_for(&mut store, Tool::Git, 2, 2, b"abandoned-2");
    assert!(store.forget(2, 2).unwrap() > 0);
    r3.end()
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r3_end - 1, 0);
  assert_r6_reopen_keeps_repo_payload(dir.path(), 1, body1);
}

/// R6 Blocker 1 Case 1B: replaced changeset then forgotten + 1-bit flip in tail trailer.
fn assert_r6_case_1b_replaced_then_forgotten() {
  let dir = ScratchDir::new("r6-1b-replaced-forgotten");
  let body1 = b"r6-healthy-repo1-1b";
  let r3_end = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, body1);
    let _r2 = land_for(&mut store, Tool::Git, 2, 1, b"first-attempt");
    let r3 = land_for(&mut store, Tool::Git, 2, 1, b"replaced-attempt");
    assert!(store.forget(2, 1).unwrap() > 0);
    r3.end()
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r3_end - 1, 0);
  assert_r6_reopen_keeps_repo_payload(dir.path(), 1, body1);
}

/// R6 Blocker 1 Case 1C: all two records forgotten (0 surviving `C` rows) + 1-bit tail flip.
fn assert_r6_case_1c_all_two_forgotten() {
  let dir = ScratchDir::new("r6-1c-all-forgotten");
  let r2_end = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, b"sole-abandoned-1");
    assert!(store.forget(1, 1).unwrap() > 0);
    let r2 = land_for(&mut store, Tool::Git, 1, 2, b"sole-abandoned-2");
    assert!(store.forget(1, 2).unwrap() > 0);
    r2.end()
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r2_end - 1, 0);
  let mut reopened = open_store(dir.path());
  assert!(reopened.changesets(1, 0, 10).unwrap().is_empty());
  assert_eq!(reopened.log().end(), r2_end);
}

/// R6 Blocker 1 Case 1D: two payload-damaged tail records skipped on recovery + checkpoint +
/// 1-bit flip in the dead tail trailer.
fn assert_r6_case_1d_two_damaged_skipped_then_trailer_flip() {
  let dir = ScratchDir::new("r6-1d-damaged-skipped");
  let body1 = b"r6-healthy-repo1-1d";
  let (s2_off, s3_off, r3_end) = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, body1);
    let r2 = land_for(&mut store, Tool::Git, 1, 2, b"payload-two-damaged");
    let r3 = land_for(&mut store, Tool::Git, 1, 3, b"payload-three-damaged");
    let s2 = store.log().sections(&r2).unwrap()[0].offset;
    let s3 = store.log().sections(&r3).unwrap()[0].offset;
    (s2, s3, r3.end())
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), s2_off + 2, 0);
  flip_bit_in_file(&dir.path().join(LOG_FILE), s3_off + 2, 0);
  {
    let mut recovered = open_store(dir.path());
    assert_eq!(recovered.log().end(), r3_end);
    assert_eq!(recovered.log().skipped(), 2);
    recovered.checkpoint().unwrap();
  }
  flip_bit_in_file(&dir.path().join(LOG_FILE), r3_end - 1, 0);
  assert_r6_reopen_keeps_repo_payload(dir.path(), 1, body1);
}

/// A-946 R6 BLOCKER 1 (`repro_multi_forgotten_tail_trailer_flip` / Cases 1A–1D): Do: inject a
/// single-bit `SLCC` trailer flip at `applied - 1` when `>= 2` dead tail records sit past the last
/// surviving `C` row (consecutive forgets, replaced-then-forgotten, all-forgotten, and two prior
/// `Verify::Damaged` skipped records).
///
/// Expect: every case reopens cleanly via bounded multi-record frame walking (`walk_sealed_frames_to`)
/// with healthy sibling repositories intact.
#[test]
fn r6_multi_dead_tail_trailer_flip_recovers_across_forgotten_replaced_and_damaged_cases() {
  assert_r6_case_1a_two_forgotten_tails();
  assert_r6_case_1b_replaced_then_forgotten();
  assert_r6_case_1c_all_two_forgotten();
  assert_r6_case_1d_two_damaged_skipped_then_trailer_flip();
}

/// A-946 R6 BLOCKER 1 negative check: Do: forget two tail records (`r2`, `r3`) past healthy `r1`,
/// then tamper `ROWS_FILE` so `applied` lands mid-record inside `r3` (hitting the multi-record
/// damaged-trailer walk).
///
/// Expect: `Store::open` refuses `LogError::Corrupt("a checkpoint offset not at a record boundary")`
/// with zero mutation of `LOG_FILE` or `ROWS_FILE`.
#[test]
fn r6_mid_record_applied_after_multiple_dead_tail_records_refused() {
  let dir = ScratchDir::new("r6-neg-mid-after-dead");
  let mid_r3 = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, b"healthy-r1");
    let _r2 = land_for(&mut store, Tool::Git, 2, 1, b"forgotten-r2");
    assert!(store.forget(2, 1).unwrap() > 0);
    let r3 = land_for(&mut store, Tool::Git, 2, 2, &[0x5Au8; 256]);
    assert!(store.forget(2, 2).unwrap() > 0);
    r3.offset + to_u64(HEADER_BYTES + SECTION_HEAD_BYTES) + 128
  };
  edit_dir_rows_with_applied(dir.path(), Some(mid_r3), |_, _| {});
  assert_open_refused_digests_unchanged("r6-neg-mid-after-dead", dir.path(), |err| {
    matches!(
      err,
      StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary"
      ))
    )
  });
}

/// R6 Blocker 2 Case 2A: single contiguous 16-byte media burst spanning `r1.end() == r2.offset`.
fn assert_r6_case_2a_boundary_spanning_fault() {
  let dir = ScratchDir::new("r6-2a-boundary-span");
  let r2_offset = {
    let mut store = open_store(dir.path());
    let _r1 = land_for(&mut store, Tool::Git, 1, 1, b"healthy-r1-2a");
    let r2 = land_for(&mut store, Tool::Git, 1, 2, b"healthy-r2-2a-intact-s-tag");
    store.checkpoint().unwrap();
    r2.offset
  };
  overwrite_bytes_in_file(&dir.path().join(LOG_FILE), r2_offset - 8, &[0u8; 16]);
  let reopened = open_store(dir.path());
  assert!(reopened.log().end() > r2_offset);
}

/// R6 Blocker 2 Cases 2B & 2C: prior recovery resynced past header-damaged `r1` and checkpointed
/// at `r2.end()`, then a single-bit flip hits `r2`'s header (`flip_offset_from_r2 = 2`) or closed
/// section head (`flip_offset_from_r2 = HEADER_BYTES + 2`).
fn assert_r6_prior_header_fault_case(name: &str, flip_offset_from_r2: u64) {
  let dir = ScratchDir::new(name);
  let body0 = b"r6-healthy-r0-survives";
  let (r1_off, r2_off) = {
    let mut store = open_store(dir.path());
    let _r0 = land_for(&mut store, Tool::Git, 1, 1, body0);
    let r1 = land_for(&mut store, Tool::Git, 1, 2, b"r1-prior-header-fault");
    let r2 = land_for(&mut store, Tool::Git, 1, 3, b"r2-checkpoint-boundary");
    (r1.offset, r2.offset)
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), r1_off + 2, 0);
  {
    let mut recovered = open_store(dir.path());
    assert_eq!(recovered.changesets(1, 0, 10).unwrap().len(), 2);
    recovered.checkpoint().unwrap();
  }
  flip_bit_in_file(&dir.path().join(LOG_FILE), r2_off + flip_offset_from_r2, 0);
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 2);
  let got = read_piece_whole(&mut reopened, body0);
  assert_eq!(got.as_deref(), Some(body0.as_slice()));
}

/// A-946 R6 BLOCKER 2 (`repro_boundary_fault_and_prior_header_fault_bricks_open` / Cases 2A–2C):
/// Do: inject (2A) a single contiguous 16-byte fault spanning `r1.end() == r2.offset`, (2B) a
/// post-resync prior header fault in `r1` followed by a 1-bit flip in `r2`'s header, and (2C) a
/// post-resync prior header fault in `r1` followed by a 1-bit flip in `r2`'s section 0 head.
///
/// Expect: every case reopens cleanly without bricking healthy sibling records.
#[test]
fn r6_boundary_spanning_and_post_resync_prior_header_faults_recover() {
  assert_r6_case_2a_boundary_spanning_fault();
  assert_r6_prior_header_fault_case("r6-2b-prior-hdr-r2-hdr", 2);
  assert_r6_prior_header_fault_case("r6-2c-prior-hdr-r2-sechead", to_u64(HEADER_BYTES) + 2);
}

/// Encodes one Mercurial-style `Texts` delta hunk replacing `start..end` with `word`.
fn r7_delta_hunk(start: u32, end: u32, word: &[u8]) -> Vec<u8> {
  [
    start.to_be_bytes().as_slice(),
    &end.to_be_bytes(),
    &u32::try_from(word.len()).unwrap().to_be_bytes(),
    word,
  ]
  .concat()
}

/// Lands one `Texts` + `Payload` changeset for the R7 cyclic keeper test.
fn r7_land_text_rev(
  store: &mut Store,
  sequence: u64,
  whole: &[u8],
  base: Option<[u8; 32]>,
  payload: &[u8],
) {
  let entry = TextEntry {
    path: b"file.txt".to_vec(),
    tool_id: vec![u8::try_from(sequence).unwrap(); 20],
    text: *blake3::hash(whole).as_bytes(),
    len: to_u64(whole.len()),
    base,
    form: texts::Form::Raw,
    place: Place {
      payload: *blake3::hash(payload).as_bytes(),
      offset: 0,
      len: to_u64(payload.len()),
    },
  };
  let manifest = texts::encode(&[entry]);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: store.grant().id,
        work: sequence,
        time_ns: sequence,
        sections: 2,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(payload)),
        (SectionKind::Texts, Contents::Bytes(&manifest)),
      ],
      &Staging::new(0),
    )
    .unwrap();
}

/// Runs the cyclic delta revert (`1: a`, `2: b(a)`, `3: a(b)`, `4: a`) scenario under either
/// `Store::forget(1, 1)` (`replace == false`) or `Store::land` replacement of seq 1 (`replace ==
/// true`), then reopens cold and asserts both `a` and `b` reconstruct cleanly via `text_whole`.
fn assert_r7_cyclic_keeper_case(name: &str, replace: bool) {
  let dir = ScratchDir::new(name);
  let (a, b) = (b"the first text", b"the other text");
  let (a_id, b_id) = (*blake3::hash(a).as_bytes(), *blake3::hash(b).as_bytes());
  {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, a, None, a);
    r7_land_text_rev(&mut store, 2, b, Some(a_id), &r7_delta_hunk(4, 9, b"other"));
    r7_land_text_rev(&mut store, 3, a, Some(b_id), &r7_delta_hunk(4, 9, b"first"));
    r7_land_text_rev(&mut store, 4, a, None, a);
    if replace {
      store
        .land(
          Header {
            tool: Tool::Mercurial,
            repository: 1,
            sequence: 1,
            judged_over: 0,
            grant: store.grant().id,
            work: 1,
            time_ns: 1,
            sections: 1,
          },
          &[(SectionKind::Record, Contents::Bytes(b"retried creation"))],
          &Staging::new(0),
        )
        .unwrap();
      store.checkpoint().unwrap();
    } else {
      assert!(store.forget(1, 1).unwrap() > 0);
    }
  }
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.text_row(1, &a_id).unwrap().unwrap().sequence, 4);
  let mut cold = TextCache::new(0);
  let staging = Staging::new(0);
  assert_eq!(
    reopened.text_whole(&staging, 1, &a_id, &mut cold).unwrap(),
    Some(a.as_slice())
  );
  assert_eq!(
    reopened.text_whole(&staging, 1, &b_id, &mut cold).unwrap(),
    Some(b.as_slice())
  );
}

/// A-946 R7 BLOCKER 4 (`texts::replace_or_delete_text` acyclic keeper promotion): Do: land
/// `1: a (whole)`, `2: b (delta on a)`, `3: a (delta on b)`, `4: a (whole)`; retire seq 1 via both
/// `Store::forget(1, 1)` and `Store::land` replacement, then reopen cold and read both `a` and `b`.
///
/// Expect: `T[a]` promotes the acyclic whole keeper `seq=4` (never cyclic `seq=3`), and both `a`
/// and `b` reconstruct cleanly after cold reopen.
#[test]
fn r7_cyclic_keeper_promotes_acyclic_whole_on_forget_and_replace() {
  assert_r7_cyclic_keeper_case("r7-cyclic-keeper-forget", false);
  assert_r7_cyclic_keeper_case("r7-cyclic-keeper-replace", true);
}

/// A-946 R7 `SG_N1` (`validate_changeset_row` duplicate-end prior `C` row): Do: land two changesets
/// `r0` and `r1`, checkpoint at `r1.end()`, and inject a second `C` row strictly before `applied`
/// sharing `r0.end()`.
///
/// Expect: `Store::open` refuses `Err(StoreError::BadRow)` with zero mutation of `LOG_FILE` or
/// `ROWS_FILE`.
#[test]
fn r7_store_open_refuses_duplicate_end_prior_changeset_row() {
  let dir = ScratchDir::new("r7-dup-prior-end");
  let r0 = {
    let mut store = open_store(dir.path());
    let r0 = land_for(&mut store, Tool::Git, 1, 1, b"r0-prior-payload");
    let _r1 = land_for(&mut store, Tool::Git, 1, 2, b"r1-boundary-payload");
    store.checkpoint().unwrap();
    r0
  };
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.put(
      &changeset_key(99, 1),
      &encoded_c_row_with_identity(r0.offset, r0.len, &r0.identity),
    )
    .unwrap();
  });
  let mut store = assert_opens_then_scrub_refuses("r7-dup-prior-end", dir.path(), |err| {
    matches!(err, StoreError::BadRow)
  });
  assert_forged_c_row_refused_on_read("r7-dup-prior-end", &mut store, 99);
}

/// R7 Blocker 2 end-to-end Case 1: prior `r1` section-head flip -> reopen + checkpoint -> `r2`
/// header flip preserves healthy `r0`.
fn assert_r7_sg_case1_prior_section_head_flip() {
  let dir1 = ScratchDir::new("r7-sg-case1-prior-sechead");
  let body0 = b"r7-sg-case1-healthy-r0";
  let (r1_off, r2_off) = {
    let mut store = open_store(dir1.path());
    let _r0 = land_for(&mut store, Tool::Git, 1, 1, body0);
    let r1 = land_for(&mut store, Tool::Git, 1, 2, b"r7-r1-sechead-flip");
    let r2 = land_for(&mut store, Tool::Git, 1, 3, b"r7-r2-hdr-flip");
    (r1.offset, r2.offset)
  };
  flip_bit_in_file(
    &dir1.path().join(LOG_FILE),
    r1_off + to_u64(HEADER_BYTES) + 2,
    0,
  );
  {
    let mut recovered = open_store(dir1.path());
    assert_eq!(recovered.changesets(1, 0, 10).unwrap().len(), 2);
    recovered.checkpoint().unwrap();
  }
  flip_bit_in_file(&dir1.path().join(LOG_FILE), r2_off + 2, 0);
  let mut reopened1 = open_store(dir1.path());
  assert_eq!(reopened1.changesets(1, 0, 10).unwrap().len(), 2);
  assert_eq!(
    read_piece_whole(&mut reopened1, body0).as_deref(),
    Some(body0.as_slice())
  );
}

/// R7 Blocker 2 end-to-end Case 2: prior `r1` header flip -> reopen + forget `r2` -> `r2` trailer
/// flip preserves healthy `r0`.
fn assert_r7_sg_case2_resync_tail_trailer_flip() {
  let dir2 = ScratchDir::new("r7-sg-case2-resync-tail");
  let body2 = b"r7-sg-case2-healthy-r0";
  let (r1_off2, r2_end2) = {
    let mut store = open_store(dir2.path());
    let _r0 = land_for(&mut store, Tool::Git, 1, 1, body2);
    let r1 = land_for(&mut store, Tool::Git, 1, 2, b"r7-r1-hdr-flip");
    let r2 = land_for(&mut store, Tool::Git, 2, 1, b"r7-r2-forgotten");
    (r1.offset, r2.end())
  };
  flip_bit_in_file(&dir2.path().join(LOG_FILE), r1_off2 + 2, 0);
  {
    let mut recovered = open_store(dir2.path());
    assert_eq!(recovered.changesets(1, 0, 10).unwrap().len(), 1);
    assert!(recovered.forget(2, 1).unwrap() > 0);
  }
  flip_bit_in_file(&dir2.path().join(LOG_FILE), r2_end2 - 1, 0);
  assert_r6_reopen_keeps_repo_payload(dir2.path(), 1, body2);
}

/// A-946 R7 BLOCKER 2 end-to-end (`Store::open` post-resync single faults): Do: verify (1) prior
/// `r1` section-head flip -> reopen + checkpoint -> `r2` header flip, and (2) prior `r1` header
/// flip -> reopen + forget `r2` -> `r2` trailer flip.
///
/// Expect: both cases reopen cleanly via `Store::open` with healthy `r0` intact and readable.
#[test]
fn r7_store_open_recovers_prior_section_head_and_resync_tail_single_faults() {
  assert_r7_sg_case1_prior_section_head_flip();
  assert_r7_sg_case2_resync_tail_trailer_flip();
}

/// R8 State-S1 helper: checks that a tie at the largest `end < applied` refuses `BadRow` regardless
/// of repo ID order (`tie_after_non_max` flips whether the non-max row sorts before or after the
/// colliding max-prior pair).
fn assert_r8_s1_max_prior_tie_refused(
  name: &str,
  non_max_repo: u128,
  max_repo: u128,
  dup_repo: u128,
) {
  let dir = ScratchDir::new(name);
  let r1 = {
    let mut store = open_store(dir.path());
    let _r0 = land_for(&mut store, Tool::Git, non_max_repo, 1, b"r0-nonmax");
    let r1 = land_for(&mut store, Tool::Git, max_repo, 1, b"r1-max-prior");
    let _r2 = land_for(&mut store, Tool::Git, 50, 1, b"r2-boundary");
    store.checkpoint().unwrap();
    r1
  };
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.put(
      &changeset_key(dup_repo, 1),
      &encoded_c_row_with_identity(r1.offset, r1.len, &r1.identity),
    )
    .unwrap();
  });
  let mut store =
    assert_opens_then_scrub_refuses(name, dir.path(), |err| matches!(err, StoreError::BadRow));
  assert_forged_c_row_refused_on_read(name, &mut store, dup_repo);
}

/// R8 State-S1 helper: checks that a strictly larger unique `end < applied` supersedes an earlier
/// duplicate-end tie identically regardless of repo ID scan order.
fn assert_r8_s1_larger_unique_supersedes_tie(name: &str, unique_repo: u128) {
  let dir = ScratchDir::new(name);
  let r0 = {
    let mut store = open_store(dir.path());
    let r0 = land_for(&mut store, Tool::Git, 10, 1, b"r0-tied-payload");
    let _r1 = land_for(&mut store, Tool::Git, unique_repo, 1, b"r1-larger-unique");
    let _r2 = land_for(&mut store, Tool::Git, 20, 1, b"r2-boundary-payload");
    store.checkpoint().unwrap();
    r0
  };
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.put(
      &changeset_key(11, 1),
      &encoded_c_row_with_identity(r0.offset, r0.len, &r0.identity),
    )
    .unwrap();
  });
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.changesets(unique_repo, 0, 10).unwrap().len(), 1);
}

/// A-946 R8 STATE SUGGESTION 1 (`PriorRowMatch` O(1) scan-order independence): Do: test (a) a tie
/// at the largest `end < applied` under both repo ID orderings relative to a non-max row, and (b) a
/// non-max duplicate-end tie (`repo=10, 11`) paired with a strictly larger unique `end < applied`
/// under both `repo=15` (after tie) and `repo=1` (before tie).
///
/// Expect: (a) both orderings refuse `Err(StoreError::BadRow)` with zero file mutation; (b) both
/// orderings accept identically regardless of `(repository, sequence)` scan order.
#[test]
fn r8_state_s1_prior_row_match_is_scan_order_independent() {
  assert_r8_s1_max_prior_tie_refused("r8-s1-max-tie-low", 1, 10, 11);
  assert_r8_s1_max_prior_tie_refused("r8-s1-max-tie-high", 30, 10, 11);
  assert_r8_s1_larger_unique_supersedes_tie("r8-s1-nonmax-after", 15);
  assert_r8_s1_larger_unique_supersedes_tie("r8-s1-nonmax-before", 1);
}

/// R8 State-B1 helper: lands `1: A`, `2: B->A`, `3: A->B`, then replaces `seq=1` with whole `A`
/// (using `retry_payload`), asserting both `A` and `B` reconstruct live, after reopen, and after
/// full log-only rebuild.
fn assert_r8_replace_cycle_case(name: &str, retry_payload: &[u8]) {
  let dir = ScratchDir::new(name);
  let (a, b) = (b"the first text", b"the other text");
  let (a_id, b_id) = (*blake3::hash(a).as_bytes(), *blake3::hash(b).as_bytes());
  {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, a, None, a);
    r7_land_text_rev(&mut store, 2, b, Some(a_id), &r7_delta_hunk(4, 9, b"other"));
    r7_land_text_rev(&mut store, 3, a, Some(b_id), &r7_delta_hunk(4, 9, b"first"));
    let retry_entry = TextEntry {
      path: b"file.txt".to_vec(),
      tool_id: vec![1u8; 20],
      text: a_id,
      len: to_u64(a.len()),
      base: None,
      form: texts::Form::Raw,
      place: Place {
        payload: *blake3::hash(retry_payload).as_bytes(),
        offset: 0,
        len: to_u64(a.len()),
      },
    };
    let manifest = texts::encode(&[retry_entry]);
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 2,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(retry_payload)),
          (SectionKind::Texts, Contents::Bytes(&manifest)),
        ],
        &Staging::new(0),
      )
      .unwrap();
    let mut cold = TextCache::new(0);
    assert_eq!(
      store
        .text_whole(&Staging::new(0), 1, &a_id, &mut cold)
        .unwrap(),
      Some(a.as_slice())
    );
    assert_eq!(
      store
        .text_whole(&Staging::new(0), 1, &b_id, &mut cold)
        .unwrap(),
      Some(b.as_slice())
    );
    store.checkpoint().unwrap();
  }
  let mut reopened = open_store(dir.path());
  let mut cold = TextCache::new(0);
  assert_eq!(
    reopened
      .text_whole(&Staging::new(0), 1, &a_id, &mut cold)
      .unwrap(),
    Some(a.as_slice())
  );
  assert_eq!(
    reopened
      .text_whole(&Staging::new(0), 1, &b_id, &mut cold)
      .unwrap(),
    Some(b.as_slice())
  );
}

/// R8 State-B3 end-to-end helper: corrupts `seq=2`'s shared `Payload` section while keeping its
/// `Texts` section intact, forgets `seq=1`, and asserts `T[A]` promotes `seq=3` (distinct live
/// `P_other`) so `text_whole(A)` stays readable after reopen.
fn assert_r8_corrupt_shared_payload_keeper() {
  let dir = ScratchDir::new("r8-b3-corrupt-shared-payload");
  let a = b"shared-payload-bytes-for-r8-b3";
  let p_other = b"shared-payload-bytes-for-r8-b3-plus-tail";
  let a_id = *blake3::hash(a).as_bytes();
  let seq2_pay_off = {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, a, None, a);
    r7_land_text_rev(&mut store, 2, a, None, a);
    let e3 = TextEntry {
      path: b"file.txt".to_vec(),
      tool_id: vec![3u8; 20],
      text: a_id,
      len: to_u64(a.len()),
      base: None,
      form: texts::Form::Raw,
      place: Place {
        payload: *blake3::hash(p_other).as_bytes(),
        offset: 0,
        len: to_u64(a.len()),
      },
    };
    let manifest = texts::encode(&[e3]);
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 3,
          judged_over: 2,
          grant: store.grant().id,
          work: 3,
          time_ns: 3,
          sections: 2,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(p_other)),
          (SectionKind::Texts, Contents::Bytes(&manifest)),
        ],
        &Staging::new(0),
      )
      .unwrap();
    let c2 = store.changesets(1, 2, 1).unwrap().remove(0);
    let secs = store.sections(&c2).unwrap();
    let p_sec = secs
      .iter()
      .find(|s| s.kind == SectionKind::Payload)
      .unwrap();
    store.checkpoint().unwrap();
    p_sec.offset
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), seq2_pay_off + 3, 0);
  {
    let mut store = open_store(dir.path());
    assert!(store.forget(1, 1).unwrap() > 0);
  }
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.text_row(1, &a_id).unwrap().unwrap().sequence, 3);
  let mut cold = TextCache::new(0);
  assert_eq!(
    reopened
      .text_whole(&Staging::new(0), 1, &a_id, &mut cold)
      .unwrap(),
    Some(a.as_slice())
  );
}

/// A-946 R8 STATE BLOCKERS 1 & 3 end-to-end (`Store::land` replace-cycle healing & corrupt shared
/// payload keeper filtering): Do: (1) replace `seq=1` with healthy whole `A` after `2: B->A` and
/// `3: A->B` (both identical and distinct retry payloads); (2) corrupt `seq=2`'s shared `Payload`
/// section while keeping its `Texts` intact, forget `seq=1`, and reopen.
///
/// Expect: (1) both `A` and `B` reconstruct live and after cold reopen; (2) `T[A]` skips dead-`P`
/// `seq=2`, promotes `seq=3`, and `text_whole(A)` returns `A`.
#[test]
fn r8_store_replace_cycle_and_corrupt_shared_payload_keeper_recover() {
  assert_r8_replace_cycle_case("r8-b1-identical-retry", b"the first text");
  assert_r8_replace_cycle_case("r8-b1-distinct-retry", b"the first text-extra");
  assert_r8_corrupt_shared_payload_keeper();
}

/// Lands one `[Payload, Texts]` changeset for `(repo, seq)` in R9 end-to-end tests.
fn r9_land_payload_and_texts(
  store: &mut Store,
  (repo, seq): (u128, u64),
  payload: &[u8],
  entries: &[TextEntry],
) {
  let manifest = texts::encode(entries);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: seq.saturating_sub(1),
        grant: store.grant().id,
        work: seq,
        time_ns: seq,
        sections: 2,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(payload)),
        (SectionKind::Texts, Contents::Bytes(&manifest)),
      ],
      &Staging::new(0),
    )
    .unwrap();
}

/// Builds one raw `TextEntry` for R9 end-to-end tests.
fn r9_text_entry(
  path: &[u8],
  tool_id: &[u8],
  text: [u8; 32],
  len: u64,
  base: Option<[u8; 32]>,
  place: Place,
) -> TextEntry {
  TextEntry {
    path: path.to_vec(),
    tool_id: tool_id.to_vec(),
    text,
    len,
    base,
    place,
    form: texts::Form::Raw,
  }
}

/// R9 State-B2 Part 2A helper: tests corrupt shared-payload sibling healing across same-repo
/// (`target_repo == 1`) and cross-repo (`target_repo == 2`), verifying both `T` and `I` heal live
/// and after cold reopen.
fn assert_r9_b2_corrupt_shared_payload_sibling_heals(name: &str, target_repo: u128) {
  let dir = ScratchDir::new(name);
  let (text_a, text_b) = (b"alpha-text-content-0001", b"bravo-text-content-0002");
  let mut shared = Vec::new();
  shared.extend_from_slice(text_a);
  shared.extend_from_slice(text_b);
  let p_shared = *blake3::hash(&shared).as_bytes();
  let (id_a, id_b) = (
    *blake3::hash(text_a).as_bytes(),
    *blake3::hash(text_b).as_bytes(),
  );
  let p3_bytes = b"distinct-payload-holding-bravo-text-content-0002";
  let p3_id = *blake3::hash(p3_bytes).as_bytes();
  let p3_off = to_u64(p3_bytes.len() - text_b.len());
  let (seq_b1, seq_b2) = if target_repo == 1 { (2, 3) } else { (1, 2) };

  let corrupt_off = {
    let mut store = open_store(dir.path());
    r9_land_payload_and_texts(
      &mut store,
      (1, 1),
      &shared,
      &[r9_text_entry(
        b"a.txt",
        b"node-a",
        id_a,
        to_u64(text_a.len()),
        None,
        Place {
          payload: p_shared,
          offset: 0,
          len: to_u64(text_a.len()),
        },
      )],
    );
    r9_land_payload_and_texts(
      &mut store,
      (target_repo, seq_b1),
      &shared,
      &[r9_text_entry(
        b"b.txt",
        b"node-b",
        id_b,
        to_u64(text_b.len()),
        None,
        Place {
          payload: p_shared,
          offset: to_u64(text_a.len()),
          len: to_u64(text_b.len()),
        },
      )],
    );
    r9_land_payload_and_texts(
      &mut store,
      (target_repo, seq_b2),
      p3_bytes,
      &[r9_text_entry(
        b"b.txt",
        b"node-b",
        id_b,
        to_u64(text_b.len()),
        None,
        Place {
          payload: p3_id,
          offset: p3_off,
          len: to_u64(text_b.len()),
        },
      )],
    );
    let c_b1 = store.changesets(target_repo, seq_b1, 1).unwrap().remove(0);
    let off = store.sections(&c_b1).unwrap()[0].offset;
    store.checkpoint().unwrap();
    off
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), corrupt_off, 0);

  let staging = Staging::new(0);
  {
    let mut store = open_store(dir.path());
    assert!(store.forget(1, 1).unwrap() > 0);
    let mut cache = TextCache::new(1 << 20);
    assert_eq!(
      store
        .text_whole(&staging, target_repo, &id_b, &mut cache)
        .unwrap(),
      Some(text_b.as_slice())
    );
    let tools = store
      .texts_by_tools(target_repo, b"b.txt", &[b"node-b".to_vec()])
      .unwrap();
    let (_, row) = tools[0].unwrap();
    assert_eq!(store.place_bytes(&staging, &row.place).unwrap(), text_b);
  }
  let mut reopened = open_store(dir.path());
  let mut cold = TextCache::new(1 << 20);
  assert_eq!(
    reopened
      .text_whole(&staging, target_repo, &id_b, &mut cold)
      .unwrap(),
    Some(text_b.as_slice())
  );
  let tools = reopened
    .texts_by_tools(target_repo, b"b.txt", &[b"node-b".to_vec()])
    .unwrap();
  let (_, row) = tools[0].unwrap();
  assert_eq!(reopened.place_bytes(&staging, &row.place).unwrap(), text_b);
}

/// R9 State-B2 Part 2A preservation check: when Repo 2 has NO live-`P` keeper for `B`, forgetting
/// Repo 1's shared payload leaves Repo 2's `T[B]` and `I[b, node-b]` present so reads honestly
/// refuse `Err(StoreError::BadRow)` rather than silently returning `Ok(None)`.
fn assert_r9_b2_unrecoverable_sibling_returns_bad_row_not_none() {
  let dir = ScratchDir::new("r9-b2-no-live-keeper");
  let (text_a, text_b) = (b"alpha-only-shared-0001", b"bravo-only-shared-0002");
  let mut shared = Vec::new();
  shared.extend_from_slice(text_a);
  shared.extend_from_slice(text_b);
  let p_shared = *blake3::hash(&shared).as_bytes();
  let (id_a, id_b) = (
    *blake3::hash(text_a).as_bytes(),
    *blake3::hash(text_b).as_bytes(),
  );
  let corrupt_off = {
    let mut store = open_store(dir.path());
    r9_land_payload_and_texts(
      &mut store,
      (1, 1),
      &shared,
      &[r9_text_entry(
        b"a.txt",
        b"node-a",
        id_a,
        to_u64(text_a.len()),
        None,
        Place {
          payload: p_shared,
          offset: 0,
          len: to_u64(text_a.len()),
        },
      )],
    );
    r9_land_payload_and_texts(
      &mut store,
      (2, 1),
      &shared,
      &[r9_text_entry(
        b"b.txt",
        b"node-b",
        id_b,
        to_u64(text_b.len()),
        None,
        Place {
          payload: p_shared,
          offset: to_u64(text_a.len()),
          len: to_u64(text_b.len()),
        },
      )],
    );
    let c2 = store.changesets(2, 1, 1).unwrap().remove(0);
    let off = store.sections(&c2).unwrap()[0].offset;
    store.checkpoint().unwrap();
    off
  };
  flip_bit_in_file(&dir.path().join(LOG_FILE), corrupt_off, 0);

  let staging = Staging::new(0);
  let mut store = open_store(dir.path());
  assert!(store.forget(1, 1).unwrap() > 0);
  let mut cache = TextCache::new(1 << 20);
  assert!(matches!(
    store.text_whole(&staging, 2, &id_b, &mut cache),
    Err(StoreError::BadRow)
  ));
  let tools = store
    .texts_by_tools(2, b"b.txt", &[b"node-b".to_vec()])
    .unwrap();
  let (_, row) = tools[0].expect("unrecoverable I row must stay present, not vanish");
  assert!(matches!(
    store.place_bytes(&staging, &row.place),
    Err(StoreError::BadRow)
  ));
}

/// A-946 R9 STATE BLOCKER 2 Part 2A (`corrupt-shared-payload-sibling`): Do: flip 1 bit in a
/// sibling's copy of a shared payload across (a) same-repo `forget(1, 1)`, (b) cross-repo
/// `forget(1, 1)` affecting Repo 2, and (c) cross-repo `forget(1, 1)` where Repo 2 has no live
/// keeper.
///
/// Expect: (a) and (b) heal BOTH `T` and `I` from the surviving live-`P` keeper live and after
/// cold reopen; (c) preserves Repo 2's `T` and `I` rows so reads honestly return `Err(BadRow)`.
#[test]
fn r9_state_b2_corrupt_shared_payload_heals_sibling_same_repo_cross_repo_and_preserves_unrecoverable()
 {
  assert_r9_b2_corrupt_shared_payload_sibling_heals("r9-b2-same-repo", 1);
  assert_r9_b2_corrupt_shared_payload_sibling_heals("r9-b2-cross-repo", 2);
  assert_r9_b2_unrecoverable_sibling_returns_bad_row_not_none();
}

/// Verifies `A`, `B`, and `C` all read back cleanly from `store`.
fn assert_r9_b2_reland_texts_readable(
  store: &mut Store,
  (id_a, text_a): (&[u8; 32], &[u8]),
  (id_b, text_b): (&[u8; 32], &[u8]),
  (id_c, text_c): (&[u8; 32], &[u8]),
  label: &str,
) {
  let staging = Staging::new(0);
  let mut cache = TextCache::new(1 << 20);
  assert_eq!(
    store.text_whole(&staging, 1, id_a, &mut cache).unwrap(),
    Some(text_a),
    "{label}: A must reconstruct"
  );
  assert_eq!(
    store.text_whole(&staging, 1, id_b, &mut cache).unwrap(),
    Some(text_b),
    "{label}: B must reconstruct"
  );
  assert_eq!(
    store.text_whole(&staging, 1, id_c, &mut cache).unwrap(),
    Some(text_c),
    "{label}: C must reconstruct"
  );
}

/// Lands `seq=2` for `assert_r9_b2_replace_reland_case`, optionally embedding a duplicate copy of
/// `P_shared` (`text_a`) whose payload section will be corrupted on disk.
fn r9_land_seq2_for_reland(
  store: &mut Store,
  text_a: &[u8],
  delta_a_to_b: &[u8],
  seq2_texts: &[u8],
  include_shared_copy: bool,
) {
  let staging = Staging::new(0);
  let header = |sections: u16| Header {
    tool: Tool::Mercurial,
    repository: 1,
    sequence: 2,
    judged_over: 1,
    grant: store.grant().id,
    work: 2,
    time_ns: 2,
    sections,
  };
  if include_shared_copy {
    store
      .land(
        header(3),
        &[
          (SectionKind::Payload, Contents::Bytes(text_a)),
          (SectionKind::Payload, Contents::Bytes(delta_a_to_b)),
          (SectionKind::Texts, Contents::Bytes(seq2_texts)),
        ],
        &staging,
      )
      .unwrap();
  } else {
    store
      .land(
        header(2),
        &[
          (SectionKind::Payload, Contents::Bytes(delta_a_to_b)),
          (SectionKind::Texts, Contents::Bytes(seq2_texts)),
        ],
        &staging,
      )
      .unwrap();
  }
}

/// R9 State-B2 Part 2B helper: runs the `replace` re-landing shared payload scenario in two modes:
/// - `corrupt_seq2_copy == true`: `seq=2` carries its own copy of `P_shared` which suffers a 1-bit
///   flip before `seq=1` is replaced with a healthy `P_shared` + `C`; asserts `A`, `B`, `C` read
///   cleanly live and after cold reopen, and log-only rebuild skips corrupt `seq=2` cleanly while
///   recovering `C` and refusing dangling `A` with `BadRow`.
/// - `corrupt_seq2_copy == false`: `seq=2` references `P_shared` without duplicating it (zero disk
///   corruption) and `seq=1` is replaced carrying `P_shared` + `C`; asserts `A`, `B`, `C` read
///   cleanly live, after cold reopen, AND after full log-only rebuild.
fn assert_r9_b2_replace_reland_case(name: &str, corrupt_seq2_copy: bool) {
  let dir = ScratchDir::new(name);
  let (text_a, text_b, text_c) = (
    b"version-alpha-0001",
    b"version-bravo-0002",
    b"version-charl-0003",
  );
  let (id_a, id_b, id_c) = (
    *blake3::hash(text_a).as_bytes(),
    *blake3::hash(text_b).as_bytes(),
    *blake3::hash(text_c).as_bytes(),
  );
  let p_shared = id_a;
  let delta_a_to_b = r7_delta_hunk(8, 18, b"bravo-0002");
  let delta_b_to_a = r7_delta_hunk(8, 18, b"alpha-0001");
  let p2_delta = *blake3::hash(&delta_a_to_b).as_bytes();
  let p3_delta = *blake3::hash(&delta_b_to_a).as_bytes();
  let p4 = id_c;
  let staging = Staging::new(0);

  let sec2_p_off = {
    let mut store = open_store(dir.path());
    r9_land_payload_and_texts(
      &mut store,
      (1, 1),
      text_a,
      &[r9_text_entry(
        b"f",
        b"na1",
        id_a,
        to_u64(text_a.len()),
        None,
        Place {
          payload: p_shared,
          offset: 0,
          len: to_u64(text_a.len()),
        },
      )],
    );
    let seq2_texts = texts::encode(&[
      r9_text_entry(
        b"f",
        b"na2",
        id_a,
        to_u64(text_a.len()),
        None,
        Place {
          payload: p_shared,
          offset: 0,
          len: to_u64(text_a.len()),
        },
      ),
      r9_text_entry(
        b"f",
        b"nb2",
        id_b,
        to_u64(text_b.len()),
        Some(id_a),
        Place {
          payload: p2_delta,
          offset: 0,
          len: to_u64(delta_a_to_b.len()),
        },
      ),
    ]);
    r9_land_seq2_for_reland(
      &mut store,
      text_a,
      &delta_a_to_b,
      &seq2_texts,
      corrupt_seq2_copy,
    );
    r9_land_payload_and_texts(
      &mut store,
      (1, 3),
      &delta_b_to_a,
      &[r9_text_entry(
        b"f",
        b"na3",
        id_a,
        to_u64(text_a.len()),
        Some(id_b),
        Place {
          payload: p3_delta,
          offset: 0,
          len: to_u64(delta_b_to_a.len()),
        },
      )],
    );
    let c2 = store.changesets(1, 2, 1).unwrap().remove(0);
    let off = store.sections(&c2).unwrap()[0].offset;
    store.checkpoint().unwrap();
    off
  };
  if corrupt_seq2_copy {
    flip_bit_in_file(&dir.path().join(LOG_FILE), sec2_p_off, 0);
  }

  {
    let mut store = open_store(dir.path());
    let seq1_v2_texts = texts::encode(&[r9_text_entry(
      b"c",
      b"nc1",
      id_c,
      to_u64(text_c.len()),
      None,
      Place {
        payload: p4,
        offset: 0,
        len: to_u64(text_c.len()),
      },
    )]);
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 3,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(text_a)),
          (SectionKind::Payload, Contents::Bytes(text_c)),
          (SectionKind::Texts, Contents::Bytes(&seq1_v2_texts)),
        ],
        &staging,
      )
      .unwrap();
    assert_r9_b2_reland_texts_readable(
      &mut store,
      (&id_a, text_a),
      (&id_b, text_b),
      (&id_c, text_c),
      "live",
    );
    store.checkpoint().unwrap();
  }
  {
    let mut reopened = open_store(dir.path());
    assert_r9_b2_reland_texts_readable(
      &mut reopened,
      (&id_a, text_a),
      (&id_b, text_b),
      (&id_c, text_c),
      "reopened",
    );
  }
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  let rebuild_dir = ScratchDir::new(&format!("{name}-rebuild"));
  create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
  let mut rebuilt = open_store(rebuild_dir.path());
  if corrupt_seq2_copy {
    // Corrupt seq=2 is honestly skipped by log-only rebuild; seq=1 v2's C still recovers cleanly.
    let mut cache = TextCache::new(1 << 20);
    assert_eq!(
      rebuilt.text_whole(&staging, 1, &id_c, &mut cache).unwrap(),
      Some(text_c.as_slice())
    );
    assert!(matches!(
      rebuilt.text_whole(&staging, 1, &id_a, &mut cache),
      Err(StoreError::BadRow)
    ));
  } else {
    assert_r9_b2_reland_texts_readable(
      &mut rebuilt,
      (&id_a, text_a),
      (&id_b, text_b),
      (&id_c, text_c),
      "log-only rebuild",
    );
  }
}

/// A-946 R9 STATE BLOCKER 2 Part 2B (`replace-reland-shared-payload`): Do: test replacing `seq=1`
/// with a landing carrying healthy `P_shared` + `C` both (a) when `seq=2`'s alternate copy of
/// `P_shared` suffered a 1-bit flip and (b) when `seq=2` references `P_shared` with zero disk
/// corruption.
///
/// Expect: `P_shared` stays live via the replacement's fresh copy before retiring `previous`, `T[A]`
/// promotes `seq=2` whole (never cyclic `seq=3`), and `A`, `B`, `C` read back cleanly live, on
/// cold reopen, and (for the uncorrupted log) on full log-only rebuild.
#[test]
fn r9_state_b2_replace_reland_shared_payload_preserves_live_root_live_reopen_and_rebuild() {
  assert_r9_b2_replace_reland_case("r9-b2-replace-reland-corrupt", true);
  assert_r9_b2_replace_reland_case("r9-b2-replace-reland-clean", false);
}

type ExpectedText<'a> = (&'a [u8; 32], &'a [u8]);

/// Reads and asserts `(id_a, text_a)`, `(id_b, text_b)`, and `(id_c, text_c)` reconstruct
/// byte-exact across live, cold reopen, and full log-only rebuild of `dir`.
fn assert_r10_b1_live_reopen_rebuild_abc(
  dir: &ScratchDir,
  name: &str,
  mut store: Store,
  (a, b, c): (ExpectedText<'_>, ExpectedText<'_>, ExpectedText<'_>),
) {
  assert_r9_b2_reland_texts_readable(&mut store, a, b, c, "live");
  store.checkpoint().unwrap();
  drop(store);
  let mut reopened = open_store(dir.path());
  assert_r9_b2_reland_texts_readable(&mut reopened, a, b, c, "reopened");
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  let rebuild_dir = ScratchDir::new(&format!("{name}-rebuild"));
  create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
  let mut rebuilt = open_store(rebuild_dir.path());
  assert_r9_b2_reland_texts_readable(&mut rebuilt, a, b, c, "log-only rebuild");
}

/// R10 State-B1 Cases 1A & 1D: identical replacement of `seq=1` (`A whole`) after `seq=2` was
/// replaced/forgotten must NOT transiently delete `T[A]` and clobber healthy `T[B] = seq=4 (B->A)`
/// back to cyclic `seq=3 (B->C)` across live, cold reopen, or log-only rebuild.
fn assert_r10_b1_identical_replace_preserves_cyclic_fallback() {
  let dir = ScratchDir::new("r10-b1-1ad-cycle");
  let (text_a, text_b, text_c, text_d) = (
    b"content-alpha-0001",
    b"content-bravo-0002",
    b"content-charl-0003",
    b"content-delta-0004",
  );
  let (id_a, id_b, id_c, id_d) = (
    *blake3::hash(text_a).as_bytes(),
    *blake3::hash(text_b).as_bytes(),
    *blake3::hash(text_c).as_bytes(),
    *blake3::hash(text_d).as_bytes(),
  );
  let d_c_to_b = r7_delta_hunk(8, 18, b"bravo-0002");
  let d_b_to_c = r7_delta_hunk(8, 18, b"charl-0003");
  let d_a_to_b = r7_delta_hunk(8, 18, b"bravo-0002");
  let mut p3 = d_c_to_b.clone();
  let off_b_to_c = to_u64(p3.len());
  p3.extend_from_slice(&d_b_to_c);
  let p3_id = *blake3::hash(&p3).as_bytes();
  let p4_id = *blake3::hash(&d_a_to_b).as_bytes();

  let mut store = open_store(dir.path());
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    text_a,
    &[r9_text_entry(
      b"a",
      b"na1",
      id_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: id_a,
        offset: 0,
        len: to_u64(text_a.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    text_c,
    &[r9_text_entry(
      b"c",
      b"nc2",
      id_c,
      to_u64(text_c.len()),
      None,
      Place {
        payload: id_c,
        offset: 0,
        len: to_u64(text_c.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &p3,
    &[
      r9_text_entry(
        b"b",
        b"nb3",
        id_b,
        to_u64(text_b.len()),
        Some(id_c),
        Place {
          payload: p3_id,
          offset: 0,
          len: to_u64(d_c_to_b.len()),
        },
      ),
      r9_text_entry(
        b"c",
        b"nc3",
        id_c,
        to_u64(text_c.len()),
        Some(id_b),
        Place {
          payload: p3_id,
          offset: off_b_to_c,
          len: to_u64(d_b_to_c.len()),
        },
      ),
    ],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 4),
    &d_a_to_b,
    &[r9_text_entry(
      b"b",
      b"nb4",
      id_b,
      to_u64(text_b.len()),
      Some(id_a),
      Place {
        payload: p4_id,
        offset: 0,
        len: to_u64(d_a_to_b.len()),
      },
    )],
  );
  // Replace seq=2 so T[B]=seq=4(B->A) and T[C]=seq=3(C->B) are healthy.
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    text_d,
    &[r9_text_entry(
      b"d",
      b"nd2",
      id_d,
      to_u64(text_d.len()),
      None,
      Place {
        payload: id_d,
        offset: 0,
        len: to_u64(text_d.len()),
      },
    )],
  );
  // Identical replacement of seq=1 must keep T[B]=seq=4(B->A) and T[C]=seq=3(C->B) intact.
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    text_a,
    &[r9_text_entry(
      b"a",
      b"na1",
      id_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: id_a,
        offset: 0,
        len: to_u64(text_a.len()),
      },
    )],
  );
  assert_r10_b1_live_reopen_rebuild_abc(
    &dir,
    "r10-b1-1ad-cycle",
    store,
    ((&id_a, text_a), (&id_b, text_b), (&id_c, text_c)),
  );
}

/// R10 State-B1 Cases 1B & 1C: pure `forget(A)` preserves unforgotten live-`P` `T[B]=seq=4 (B->A)`
/// instead of clobbering it back to broken `seq=3 (B->X)`, so later re-landing `A` restores `B`,
/// and identical replacement of `seq=2 (A)` keeps `T[B]=seq=4 (B->A)` intact.
fn assert_r10_b1_forget_and_replace_preserve_live_p_survivor() {
  let dir = ScratchDir::new("r10-b1-1bc-forget-reland");
  let (text_x, text_a, text_b) = (
    b"content-xxxxx-0000",
    b"content-alpha-0001",
    b"content-bravo-0002",
  );
  let (id_x, id_a, id_b) = (
    *blake3::hash(text_x).as_bytes(),
    *blake3::hash(text_a).as_bytes(),
    *blake3::hash(text_b).as_bytes(),
  );
  let delta_to_b = r7_delta_hunk(8, 18, b"bravo-0002");
  let delta_id = *blake3::hash(&delta_to_b).as_bytes();
  let staging = Staging::new(0);

  let mut store = open_store(dir.path());
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    text_x,
    &[r9_text_entry(
      b"x",
      b"nx",
      id_x,
      to_u64(text_x.len()),
      None,
      Place {
        payload: id_x,
        offset: 0,
        len: to_u64(text_x.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    text_a,
    &[r9_text_entry(
      b"a",
      b"na",
      id_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: id_a,
        offset: 0,
        len: to_u64(text_a.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &delta_to_b,
    &[r9_text_entry(
      b"b",
      b"nb1",
      id_b,
      to_u64(text_b.len()),
      Some(id_x),
      Place {
        payload: delta_id,
        offset: 0,
        len: to_u64(delta_to_b.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 4),
    &delta_to_b,
    &[r9_text_entry(
      b"b",
      b"nb2",
      id_b,
      to_u64(text_b.len()),
      Some(id_a),
      Place {
        payload: delta_id,
        offset: 0,
        len: to_u64(delta_to_b.len()),
      },
    )],
  );
  assert!(store.forget(1, 1).unwrap() > 0);
  assert_eq!(store.text_row(1, &id_b).unwrap().unwrap().sequence, 4);

  // Case 1B: identical replace of seq=2 keeps T[B]=seq=4(B->A).
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    text_a,
    &[r9_text_entry(
      b"a",
      b"na",
      id_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: id_a,
        offset: 0,
        len: to_u64(text_a.len()),
      },
    )],
  );
  let mut cache = TextCache::new(0);
  assert_eq!(
    store.text_whole(&staging, 1, &id_b, &mut cache).unwrap(),
    Some(text_b.as_slice())
  );

  // Case 1C: pure forget(A) keeps T[B]=seq=4(B->A), so re-landing A in seq=5 restores B.
  assert!(store.forget(1, 2).unwrap() > 0);
  assert_eq!(store.text_row(1, &id_b).unwrap().unwrap().sequence, 4);
  r9_land_payload_and_texts(
    &mut store,
    (1, 5),
    text_a,
    &[r9_text_entry(
      b"a",
      b"na5",
      id_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: id_a,
        offset: 0,
        len: to_u64(text_a.len()),
      },
    )],
  );
  assert_eq!(
    store.text_whole(&staging, 1, &id_b, &mut cache).unwrap(),
    Some(text_b.as_slice())
  );
}

/// R10 State-B1 `keeper.rs`: partial replacement of `seq=1 ([X, Y] -> [Y])` with surviving
/// `seq=2 (A->X)` and `seq=3 (A->Y)` must heal `T[A]` to `seq=3 (A->Y)` after `put_entries`
/// restores `T[Y]` across live, cold reopen, and full log-only rebuild.
fn assert_r10_b1_partial_replace_promotes_surviving_keeper() {
  let dir = ScratchDir::new("r10-b1-keeper-partial");
  let (text_x, text_y, text_a) = (b"x".as_slice(), b"yy".as_slice(), b"alpha".as_slice());
  let (id_x, id_y, id_a) = (
    *blake3::hash(text_x).as_bytes(),
    *blake3::hash(text_y).as_bytes(),
    *blake3::hash(text_a).as_bytes(),
  );
  let roots = [text_x, text_y].concat();
  let roots_id = *blake3::hash(&roots).as_bytes();
  let d_x_to_a = r7_delta_hunk(0, 1, text_a);
  let d_y_to_a = r7_delta_hunk(0, 2, text_a);
  let dx_id = *blake3::hash(&d_x_to_a).as_bytes();
  let dy_id = *blake3::hash(&d_y_to_a).as_bytes();
  let staging = Staging::new(0);

  let mut store = open_store(dir.path());
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    &roots,
    &[
      r9_text_entry(
        b"x",
        b"",
        id_x,
        to_u64(text_x.len()),
        None,
        Place {
          payload: roots_id,
          offset: 0,
          len: to_u64(text_x.len()),
        },
      ),
      r9_text_entry(
        b"y",
        b"",
        id_y,
        to_u64(text_y.len()),
        None,
        Place {
          payload: roots_id,
          offset: to_u64(text_x.len()),
          len: to_u64(text_y.len()),
        },
      ),
    ],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    &d_x_to_a,
    &[r9_text_entry(
      b"a",
      b"",
      id_a,
      to_u64(text_a.len()),
      Some(id_x),
      Place {
        payload: dx_id,
        offset: 0,
        len: to_u64(d_x_to_a.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &d_y_to_a,
    &[r9_text_entry(
      b"a",
      b"",
      id_a,
      to_u64(text_a.len()),
      Some(id_y),
      Place {
        payload: dy_id,
        offset: 0,
        len: to_u64(d_y_to_a.len()),
      },
    )],
  );
  // Partial replacement of seq=1 keeping ONLY Y (dropping X).
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    text_y,
    &[r9_text_entry(
      b"y",
      b"",
      id_y,
      to_u64(text_y.len()),
      None,
      Place {
        payload: id_y,
        offset: 0,
        len: to_u64(text_y.len()),
      },
    )],
  );

  let verify = |s: &mut Store, label: &str| {
    let row_a = s.text_row(1, &id_a).unwrap().unwrap();
    assert_eq!(
      (row_a.sequence, row_a.base),
      (3, Some(id_y)),
      "{label}: T[A] must promote to seq=3 (A->Y)"
    );
    let mut cache = TextCache::new(0);
    assert_eq!(
      s.text_whole(&staging, 1, &id_y, &mut cache).unwrap(),
      Some(text_y),
      "{label}: Y must read cleanly"
    );
    assert_eq!(
      s.text_whole(&staging, 1, &id_a, &mut cache).unwrap(),
      Some(text_a),
      "{label}: A must reconstruct byte-exact via seq=3 (A->Y)"
    );
  };
  verify(&mut store, "live");
  store.checkpoint().unwrap();
  drop(store);
  verify(&mut open_store(dir.path()), "reopened");
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  let rebuild_dir = ScratchDir::new("r10-b1-keeper-partial-rebuild");
  create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
  verify(&mut open_store(rebuild_dir.path()), "log-only rebuild");
}

/// A-946 R10 STATE BLOCKER 1 (`apply_retired_fallbacks` live-`P` preservation & deferred
/// post-`put_entries` survivor healing on replacement): Do: exercise (a) identical replacement
/// after retiring a cycle-breaking root (`1A`/`1D`), (b) identical replacement and pure
/// `forget(A)` + re-land (`1B`/`1C`), and (c) partial `[X, Y] -> [Y]` replacement (`keeper.rs`).
///
/// Expect: unforgotten live-`P` survivors are never clobbered back to broken older keepers, and
/// replacement defers survivor healing until after `put_entries` so all texts read cleanly across
/// live, cold reopen, and full log-only rebuild.
#[test]
fn r10_state_b1_replace_clobber_and_partial_replace_keeper_recover() {
  assert_r10_b1_identical_replace_preserves_cyclic_fallback();
  assert_r10_b1_forget_and_replace_preserve_live_p_survivor();
  assert_r10_b1_partial_replace_promotes_surviving_keeper();
}

/// Runs one `count.rs`-equivalent `Store::forget` chain measurement at `n` texts (with `ShardDb`
/// block/record caches disabled and flushed), returning exact engine read work
/// (`reads + cache_hits + cache_misses`).
fn measure_r10_b2_store_forget_chain(name: &str, n: u32, reverse: bool) -> u64 {
  let dir = ScratchDir::new(name);
  let mut store = open_store(dir.path());
  let (mut wholes, mut edits) = (Vec::new(), Vec::new());
  let (mut first, mut keepers) = (Vec::new(), Vec::new());
  for idx in 0..n {
    let bytes = idx.to_be_bytes();
    let tid = *blake3::hash(&bytes).as_bytes();
    let before = idx
      .checked_sub(1)
      .map(|v| *blake3::hash(&v.to_be_bytes()).as_bytes());
    let edit_off = to_u64(edits.len());
    let edit = if before.is_some() {
      r7_delta_hunk(0, 4, &bytes)
    } else {
      bytes.to_vec()
    };
    edits.extend_from_slice(&edit);
    first.push(r9_text_entry(
      b"file",
      b"",
      tid,
      4,
      None,
      Place {
        payload: [0; 32],
        offset: to_u64(wholes.len()),
        len: 4,
      },
    ));
    keepers.push(r9_text_entry(
      b"file",
      b"",
      tid,
      4,
      before,
      Place {
        payload: [0; 32],
        offset: edit_off,
        len: to_u64(edit.len()),
      },
    ));
    wholes.extend_from_slice(&bytes);
  }
  let (w_id, e_id) = (
    *blake3::hash(&wholes).as_bytes(),
    *blake3::hash(&edits).as_bytes(),
  );
  for row in &mut first {
    row.place.payload = w_id;
  }
  for row in &mut keepers {
    row.place.payload = e_id;
  }
  if reverse {
    first.reverse();
  }
  r9_land_payload_and_texts(&mut store, (1, 1), &wholes, &first);
  r9_land_payload_and_texts(&mut store, (1, 2), &edits, &keepers);
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  store.rows_mut().flush().unwrap();
  let engine_reads = |s: &mut Store| {
    let (_, _, io) = s.rows_mut().stats();
    io.reads
      .saturating_add(io.cache_hits)
      .saturating_add(io.cache_misses)
  };
  let start = engine_reads(&mut store);
  assert!(store.forget(1, 1).unwrap() > 0);
  let reads = engine_reads(&mut store).saturating_sub(start);
  let last = (n - 1).to_be_bytes();
  let last_id = *blake3::hash(&last).as_bytes();
  let mut cache = TextCache::new(0);
  assert_eq!(
    store
      .text_whole(&Staging::new(0), 1, &last_id, &mut cache)
      .unwrap(),
    Some(last.as_slice())
  );
  reads
}

/// A-946 R10 STATE BLOCKER 2 (`count.rs` end-to-end `Store::forget` linear engine-read scaling):
/// Do: run the exact `count.rs` forward and reverse chain `Store::forget` sweep across
/// `n in [16, 32, 64, 128]` with `ShardDb` caches disabled and flushed.
///
/// Expect: reversing entry order adds zero quadratic blowup (`rev[3] <= 16 * rev[0]` and
/// `rev[3] <= 2 * fwd[3]`), and the tail delta reconstructs byte-exact after promotion.
#[test]
fn r10_state_b2_store_forget_reverse_chain_scales_linearly() {
  let mut fwd_reads = Vec::new();
  let mut rev_reads = Vec::new();
  for n in [16u32, 32, 64, 128] {
    let fwd = measure_r10_b2_store_forget_chain(&format!("r10-b2-fwd-{n}"), n, false);
    let rev = measure_r10_b2_store_forget_chain(&format!("r10-b2-rev-{n}"), n, true);
    fwd_reads.push(fwd);
    rev_reads.push(rev);
  }
  assert!(
    rev_reads[3] <= 16 * rev_reads[0],
    "reverse Store::forget exceeded linear allowance: rev={rev_reads:?}"
  );
  assert!(
    rev_reads[3] <= 2 * fwd_reads[3],
    "reverse Store::forget diverged from forward: fwd={fwd_reads:?} rev={rev_reads:?}"
  );
}

/// Verifies every `(id, expected_bytes, label)` in `expected` reconstructs byte-exact across live,
/// cold checkpoint reopen, and (when `check_rebuild`) full log-only rebuild.
fn assert_r11_live_reopen_rebuild(
  dir: &ScratchDir,
  name: &str,
  mut store: Store,
  repo: u128,
  expected: &[([u8; 32], &[u8], &str)],
  check_rebuild: bool,
) {
  let staging = Staging::new(0);
  let verify = |s: &mut Store, phase: &str| {
    for &(tid, bytes, label) in expected {
      let mut cache = TextCache::new(0);
      assert_eq!(
        s.text_whole(&staging, repo, &tid, &mut cache).unwrap(),
        Some(bytes),
        "{name} [{phase}]: text {label} mismatch"
      );
    }
  };
  verify(&mut store, "live");
  store.checkpoint().unwrap();
  drop(store);
  verify(&mut open_store(dir.path()), "reopened");
  if check_rebuild {
    let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
    let rebuild_dir = ScratchDir::new(&format!("{name}-rebuild"));
    create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
    verify(&mut open_store(rebuild_dir.path()), "log-only rebuild");
  }
}

/// Builds a full-replacement mpatch delta from `base` to `target`.
fn r11_replace_delta(base: &[u8], target: &[u8]) -> Vec<u8> {
  r7_delta_hunk(0, u32::try_from(base.len()).unwrap(), target)
}

/// R11 State-B1 Variant 1A: replacing a textless `seq=1` owning `P1` drops `P1` while landing
/// unhealthy `A -> missing C` in live `P_new` (`needs_survivor_heal == false`); `seq=3` holds a
/// live-`P` whole keeper for `A`.
fn assert_r11_b1_variant_1a_textless_replaced_seq() {
  let dir = ScratchDir::new("r11-b1-1a");
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let (ta, tc) = (b"text-alpha-01".as_slice(), b"text-charl-03".as_slice());
  let (ida, idc) = (*blake3::hash(ta).as_bytes(), *blake3::hash(tc).as_bytes());
  let p3 = [b"alt-copy:", ta].concat();
  let p3_id = *blake3::hash(&p3).as_bytes();
  let d_ca = r11_replace_delta(tc, ta);
  let dca_id = *blake3::hash(&d_ca).as_bytes();

  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 1,
      },
      &[(SectionKind::Payload, Contents::Bytes(ta))],
      &staging,
    )
    .unwrap();
  let t2 = texts::encode(&[r9_text_entry(
    b"a",
    b"na",
    ida,
    to_u64(ta.len()),
    None,
    Place {
      payload: ida,
      offset: 0,
      len: to_u64(ta.len()),
    },
  )]);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 2,
        judged_over: 1,
        grant: store.grant().id,
        work: 2,
        time_ns: 2,
        sections: 1,
      },
      &[(SectionKind::Texts, Contents::Bytes(&t2))],
      &staging,
    )
    .unwrap();
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &p3,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      None,
      Place {
        payload: p3_id,
        offset: 9,
        len: to_u64(ta.len()),
      },
    )],
  );
  // Replace seq=1: drops `ta`, lands live payload `d_ca` + A delta on missing C.
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    &d_ca,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      Some(idc),
      Place {
        payload: dca_id,
        offset: 0,
        len: to_u64(d_ca.len()),
      },
    )],
  );
  assert_r11_live_reopen_rebuild(&dir, "r11-b1-1a", store, 1, &[(ida, ta, "A")], true);
}

/// R11 State-B1 Variant 1B: replaced `seq=1` had `B` whole which promotes cleanly to `seq=2`
/// (`needs_survivor_heal == false`), while dropping shared `P1` referenced by `seq=2`'s `A` and
/// dependent `seq=4`'s `D -> A`.
fn assert_r11_b1_variant_1b_healthy_retired_and_dependent() {
  let dir = ScratchDir::new("r11-b1-1b");
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let (ta, tb, tc, td) = (
    b"text-alpha-01".as_slice(),
    b"text-bravo-02".as_slice(),
    b"text-charl-03".as_slice(),
    b"text-delta-04".as_slice(),
  );
  let (ida, idb, idc, idd) = (
    *blake3::hash(ta).as_bytes(),
    *blake3::hash(tb).as_bytes(),
    *blake3::hash(tc).as_bytes(),
    *blake3::hash(td).as_bytes(),
  );
  let p3 = [b"alt-copy:", ta].concat();
  let p3_id = *blake3::hash(&p3).as_bytes();
  let d_ad = r11_replace_delta(ta, td);
  let dad_id = *blake3::hash(&d_ad).as_bytes();
  let d_ca = r11_replace_delta(tc, ta);
  let dca_id = *blake3::hash(&d_ca).as_bytes();

  let t1 = texts::encode(&[r9_text_entry(
    b"b",
    b"nb",
    idb,
    to_u64(tb.len()),
    None,
    Place {
      payload: idb,
      offset: 0,
      len: to_u64(tb.len()),
    },
  )]);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 3,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(ta)),
        (SectionKind::Payload, Contents::Bytes(tb)),
        (SectionKind::Texts, Contents::Bytes(&t1)),
      ],
      &staging,
    )
    .unwrap();
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    tb,
    &[
      r9_text_entry(
        b"b",
        b"nb",
        idb,
        to_u64(tb.len()),
        None,
        Place {
          payload: idb,
          offset: 0,
          len: to_u64(tb.len()),
        },
      ),
      r9_text_entry(
        b"a",
        b"na",
        ida,
        to_u64(ta.len()),
        None,
        Place {
          payload: ida,
          offset: 0,
          len: to_u64(ta.len()),
        },
      ),
    ],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &p3,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      None,
      Place {
        payload: p3_id,
        offset: 9,
        len: to_u64(ta.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 4),
    &d_ad,
    &[r9_text_entry(
      b"d",
      b"nd",
      idd,
      to_u64(td.len()),
      Some(ida),
      Place {
        payload: dad_id,
        offset: 0,
        len: to_u64(d_ad.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    &d_ca,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      Some(idc),
      Place {
        payload: dca_id,
        offset: 0,
        len: to_u64(d_ca.len()),
      },
    )],
  );
  assert_r11_live_reopen_rebuild(
    &dir,
    "r11-b1-1b",
    store,
    1,
    &[(ida, ta, "A"), (idb, tb, "B"), (idd, td, "D")],
    true,
  );
}

/// R11 State-B1 Variant 1C: replacing textless `seq=1` drops `P1` and writes `A -> C` forming a
/// cycle `A <-> C` in `put_entries` while `seq=3` holds a live whole keeper for `A`.
fn assert_r11_b1_variant_1c_cyclic_incoming_delta() {
  let dir = ScratchDir::new("r11-b1-1c");
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let (ta, tc) = (b"text-alpha-01".as_slice(), b"text-charl-03".as_slice());
  let (ida, idc) = (*blake3::hash(ta).as_bytes(), *blake3::hash(tc).as_bytes());
  let p3 = [b"alt-copy:", ta].concat();
  let p3_id = *blake3::hash(&p3).as_bytes();
  let d_ac = r11_replace_delta(ta, tc);
  let dac_id = *blake3::hash(&d_ac).as_bytes();
  let d_ca = r11_replace_delta(tc, ta);
  let dca_id = *blake3::hash(&d_ca).as_bytes();

  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 1,
      },
      &[(SectionKind::Payload, Contents::Bytes(ta))],
      &staging,
    )
    .unwrap();
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    &d_ac,
    &[
      r9_text_entry(
        b"a",
        b"na",
        ida,
        to_u64(ta.len()),
        None,
        Place {
          payload: ida,
          offset: 0,
          len: to_u64(ta.len()),
        },
      ),
      r9_text_entry(
        b"c",
        b"nc",
        idc,
        to_u64(tc.len()),
        Some(ida),
        Place {
          payload: dac_id,
          offset: 0,
          len: to_u64(d_ac.len()),
        },
      ),
    ],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 3),
    &p3,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      None,
      Place {
        payload: p3_id,
        offset: 9,
        len: to_u64(ta.len()),
      },
    )],
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    &d_ca,
    &[r9_text_entry(
      b"a",
      b"na",
      ida,
      to_u64(ta.len()),
      Some(idc),
      Place {
        payload: dca_id,
        offset: 0,
        len: to_u64(d_ca.len()),
      },
    )],
  );
  assert_r11_live_reopen_rebuild(
    &dir,
    "r11-b1-1c",
    store,
    1,
    &[(ida, ta, "A"), (idc, tc, "C")],
    true,
  );
}

/// A-946 R11 STATE BLOCKER 1 (`finish_deferred_replacement_healing` when `needs_survivor_heal ==
/// false` and `!deleted_payloads.is_empty()`): Do: exercise Variants 1A (textless replaced seq),
/// 1B (healthy retired `B` + dependent `D -> A`), and 1C (incoming cyclic `A -> C`) where
/// `put_entries` overwrites a dead-`P` surviving `T[A]` before deferred `heal_deleted_payloads`.
///
/// Expect: `finish_deferred_replacement_healing` heals `T[A]` (and dependents `D`/`C`) to `seq=3`'s
/// live whole keeper across live, cold reopen, and full log-only rebuild.
#[test]
fn r11_state_b1_deferred_deleted_payload_heals_put_entries_overwritten_text() {
  assert_r11_b1_variant_1a_textless_replaced_seq();
  assert_r11_b1_variant_1b_healthy_retired_and_dependent();
  assert_r11_b1_variant_1c_cyclic_incoming_delta();
}

/// One `(bytes, optional base bytes, path)` item for [`r11_land_chain_entries`].
type R11ChainItem<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);

/// Lands one `Texts` record holding `(text, optional base, path)` pairs with packed payload bytes.
fn r11_land_chain_entries(store: &mut Store, (repo, seq): (u128, u64), items: &[R11ChainItem<'_>]) {
  let mut payload = Vec::new();
  let mut entries = Vec::with_capacity(items.len());
  for &(bytes, base, path) in items {
    let tid = *blake3::hash(bytes).as_bytes();
    let offset = to_u64(payload.len());
    let chunk = match base {
      None => bytes.to_vec(),
      Some(b) => r11_replace_delta(b, bytes),
    };
    payload.extend_from_slice(&chunk);
    entries.push(r9_text_entry(
      path,
      &tid,
      tid,
      to_u64(bytes.len()),
      base.map(|b| *blake3::hash(b).as_bytes()),
      Place {
        payload: [0; 32],
        offset,
        len: to_u64(chunk.len()),
      },
    ));
  }
  let pid = *blake3::hash(&payload).as_bytes();
  for entry in &mut entries {
    entry.place.payload = pid;
  }
  r9_land_payload_and_texts(store, (repo, seq), &payload, &entries);
}

/// Exercises one `references.rs` variant (plus optional checkpoint+reopen between absence and
/// re-landing `X`).
fn assert_r11_b2_reference_case(
  label: &str,
  placeholder_text: bool,
  forget_first: bool,
  reopen_before_reland: bool,
) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let (tx, ta, tb, td) = (
    b"X".as_slice(),
    b"A".as_slice(),
    b"B".as_slice(),
    b"D".as_slice(),
  );
  let (idx, ida, idb) = (
    *blake3::hash(tx).as_bytes(),
    *blake3::hash(ta).as_bytes(),
    *blake3::hash(tb).as_bytes(),
  );
  r11_land_chain_entries(&mut store, (1, 1), &[(tx, None, b"f"), (ta, None, b"f")]);
  r11_land_chain_entries(&mut store, (1, 2), &[(tb, Some(ta), b"f")]);
  r11_land_chain_entries(&mut store, (1, 3), &[(ta, Some(tb), b"f")]);
  r11_land_chain_entries(&mut store, (1, 4), &[(ta, Some(tx), b"f")]);
  if placeholder_text {
    r11_land_chain_entries(&mut store, (1, 1), &[(td, None, b"f")]);
  } else {
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 1,
        },
        &[(SectionKind::Payload, Contents::Bytes(td))],
        &staging,
      )
      .unwrap();
  }
  if forget_first {
    assert!(store.forget(1, 1).unwrap() > 0);
  }
  if reopen_before_reland {
    store.checkpoint().unwrap();
    drop(store);
    store = open_store(dir.path());
  }
  r11_land_chain_entries(&mut store, (1, 1), &[(tx, None, b"f")]);
  let row_a = store.text_row(1, &ida).unwrap().unwrap();
  assert_eq!(
    (row_a.sequence, row_a.base),
    (4, Some(idx)),
    "{label}: T[A] must heal to seq=4 (A->X)"
  );
  assert_r11_live_reopen_rebuild(
    &dir,
    label,
    store,
    1,
    &[(idx, tx, "X"), (ida, ta, "A"), (idb, tb, "B")],
    !forget_first,
  );
}

/// R11 State-B2 multi-hop transitive arrival `A -> X -> Y`: forgetting both `Y` and `X`,
/// checkpointing + reopening, then landing `X -> Y` (still unhealthy) and finally `Y whole` must
/// heal `X`, `A`, and `B` across live and reopen.
fn assert_r11_b2_multihop_and_cross_repo_payload_restoration() {
  let dir = ScratchDir::new("r11-b2-multihop");
  let mut store = open_store(dir.path());
  let (ty, tx, ta, tb) = (
    b"root-y".as_slice(),
    b"mid-x".as_slice(),
    b"leaf-a".as_slice(),
    b"peer-b".as_slice(),
  );
  let (idy, idx, ida, idb) = (
    *blake3::hash(ty).as_bytes(),
    *blake3::hash(tx).as_bytes(),
    *blake3::hash(ta).as_bytes(),
    *blake3::hash(tb).as_bytes(),
  );
  r11_land_chain_entries(&mut store, (1, 1), &[(ty, None, b"y")]);
  r11_land_chain_entries(&mut store, (1, 2), &[(tx, Some(ty), b"x")]);
  r11_land_chain_entries(&mut store, (1, 3), &[(ta, None, b"a")]);
  r11_land_chain_entries(&mut store, (1, 4), &[(tb, Some(ta), b"b")]);
  r11_land_chain_entries(&mut store, (1, 5), &[(ta, Some(tb), b"a")]);
  r11_land_chain_entries(&mut store, (1, 6), &[(ta, Some(tx), b"a")]);
  assert!(store.forget(1, 3).unwrap() > 0);
  assert!(store.forget(1, 1).unwrap() > 0);
  assert!(store.forget(1, 2).unwrap() > 0);
  store.checkpoint().unwrap();
  drop(store);

  // Reopen, land intermediate X->Y (Y still absent), then land Y whole.
  let mut store = open_store(dir.path());
  r11_land_chain_entries(&mut store, (1, 2), &[(tx, Some(ty), b"x")]);
  r11_land_chain_entries(&mut store, (1, 1), &[(ty, None, b"y")]);
  assert_r11_live_reopen_rebuild(
    &dir,
    "r11-b2-multihop",
    store,
    1,
    &[
      (idy, ty, "Y"),
      (idx, tx, "X"),
      (ida, ta, "A"),
      (idb, tb, "B"),
    ],
    false,
  );

  // Cross-repo payload restoration: repo 1 holds dead-P whole keeper for A + broken delta A->missing Q;
  // landing A's payload in repo 2 must wake and heal repo 1's T[A].
  let pdir = ScratchDir::new("r11-b2-payload-restore");
  let mut pstore = open_store(pdir.path());
  let staging = Staging::new(0);
  let (tp, tq) = (b"payload-whole-a".as_slice(), b"missing-q".as_slice());
  let (idp, idq) = (*blake3::hash(tp).as_bytes(), *blake3::hash(tq).as_bytes());
  let d_qa = r11_replace_delta(tq, tp);
  let dqa_id = *blake3::hash(&d_qa).as_bytes();
  let t1 = texts::encode(&[r9_text_entry(
    b"a",
    b"",
    idp,
    to_u64(tp.len()),
    None,
    Place {
      payload: idp,
      offset: 0,
      len: to_u64(tp.len()),
    },
  )]);
  pstore
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 1,
        judged_over: 0,
        grant: pstore.grant().id,
        work: 1,
        time_ns: 1,
        sections: 1,
      },
      &[(SectionKind::Texts, Contents::Bytes(&t1))],
      &staging,
    )
    .unwrap();
  r9_land_payload_and_texts(
    &mut pstore,
    (1, 2),
    &d_qa,
    &[r9_text_entry(
      b"a",
      b"",
      idp,
      to_u64(tp.len()),
      Some(idq),
      Place {
        payload: dqa_id,
        offset: 0,
        len: to_u64(d_qa.len()),
      },
    )],
  );
  // Repo 2 lands payload `tp` (no Texts section).
  pstore
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 2,
        sequence: 1,
        judged_over: 0,
        grant: pstore.grant().id,
        work: 1,
        time_ns: 1,
        sections: 1,
      },
      &[(SectionKind::Payload, Contents::Bytes(tp))],
      &staging,
    )
    .unwrap();
  assert_r11_live_reopen_rebuild(
    &pdir,
    "r11-b2-payload-restore",
    pstore,
    1,
    &[(idp, tp, "A")],
    true,
  );
}

/// Non-vacuity O(1) read check: with a permanently unrecoverable `T[Z]` (`Z -> missing_Q`) in the
/// repo, landing 200 unrelated healthy commits must NOT scan the growing `T` table on each land.
fn assert_r11_b2_unrelated_lands_stay_constant_cost_with_unrecoverable_text() {
  let dir = ScratchDir::new("r11-b2-o1-unrelated");
  let mut store = open_store(dir.path());
  let (tz, tq) = (b"broken-z".as_slice(), b"never-lands-q".as_slice());
  let idz = *blake3::hash(tz).as_bytes();
  // Create unrecoverable T[Z] with 2 broken keepers so watch set is populated.
  r11_land_chain_entries(&mut store, (1, 1), &[(tz, Some(tq), b"z")]);
  r11_land_chain_entries(&mut store, (1, 2), &[(tz, Some(b"never-lands-r"), b"z")]);
  assert!(matches!(
    store.text_whole(&Staging::new(0), 1, &idz, &mut TextCache::new(0)),
    Err(StoreError::BadRow)
  ));
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let io_work = |s: &mut Store| {
    let (_, _, io) = s.rows_mut().stats();
    io.reads
      .saturating_add(io.cache_hits)
      .saturating_add(io.cache_misses)
  };
  let mut first_window = 0u64;
  let mut last_window = 0u64;
  for seq in 3..=202u64 {
    let body = format!("unrelated-healthy-file-{seq:04}").into_bytes();
    let path = format!("dir/file-{seq:04}.txt").into_bytes();
    store.rows_mut().flush().unwrap();
    let before = io_work(&mut store);
    r11_land_chain_entries(&mut store, (1, seq), &[(&body, None, &path)]);
    let delta = io_work(&mut store).saturating_sub(before);
    if seq < 23 {
      first_window = first_window.saturating_add(delta);
    } else if seq > 182 {
      last_window = last_window.saturating_add(delta);
    }
  }
  assert!(
    last_window <= first_window.saturating_mul(2).saturating_add(40),
    "unrelated lands scaled with repo size while unrecoverable T[Z] existed: first_20={first_window}, last_20={last_window}"
  );
}

/// A-946 R11 STATE BLOCKER 2 (`UnhealthyWatches` base/payload restoration across live, reopen,
/// multi-hop chains, and O(1) unrelated lands): Do: exercise all three `references.rs` cases,
/// `forget -> checkpoint -> reopen -> reland`, multi-hop `A -> X -> Y` arrival across reopen,
/// cross-repo dead-payload restoration, and 200 unrelated healthy lands in a repo with a
/// permanently unrecoverable `T[Z]`.
///
/// Expect: every restored chain heals identically across live, reopen, and log-only rebuild, while
/// 200 unrelated healthy lands stay O(1) per land without scanning `T`.
#[test]
fn r11_state_b2_restored_base_heals_unhealthy_survivors_across_reopen_and_stays_linear_on_unrelated_lands()
 {
  assert_r11_b2_reference_case("r11-b2-with-placeholder", true, false, false);
  assert_r11_b2_reference_case("r11-b2-without-placeholder", false, false, false);
  assert_r11_b2_reference_case("r11-b2-forget-then-reland", true, true, false);
  assert_r11_b2_reference_case("r11-b2-forget-reopen-reland", true, true, true);
  assert_r11_b2_multihop_and_cross_repo_payload_restoration();
  assert_r11_b2_unrelated_lands_stay_constant_cost_with_unrecoverable_text();
}

/// Measures one `scale.rs`-equivalent `Store::forget(1, 1)` run at `n` paths (shared vs distinct
/// content) with `ShardDb` caches disabled and flushed, returning `pages_read` and verifying all
/// `n` `I` rows promoted to `seq=2`.
fn measure_r11_s1_store_forget_shared_pages(label: &str, n: usize, shared: bool) -> u64 {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let paths: Vec<Vec<u8>> = (0..n)
    .map(|idx| format!("file-{idx:06}").into_bytes())
    .collect();
  let bodies: Vec<[u8; 8]> = (0..n)
    .map(|idx| (if shared { 0 } else { to_u64(idx) }).to_be_bytes())
    .collect();
  let items: Vec<R11ChainItem<'_>> = paths
    .iter()
    .zip(&bodies)
    .map(|(path, body)| (body.as_slice(), None, path.as_slice()))
    .collect();
  r11_land_chain_entries(&mut store, (1, 1), &items);
  r11_land_chain_entries(&mut store, (1, 2), &items);
  let rows = store.rows_mut();
  rows.set_cache(0);
  rows.set_record_cache(0);
  rows.flush().unwrap();
  let (_, _, before) = rows.stats();
  assert!(store.forget(1, 1).unwrap() > 0);
  let (_, _, after) = store.rows_mut().stats();
  let pages = after.pages_read.saturating_sub(before.pages_read);
  for (path, body) in paths.iter().zip(&bodies) {
    let tid = blake3::hash(body).as_bytes().to_vec();
    let got = store.texts_by_tools(1, path, &[tid]).unwrap();
    assert_eq!(got[0].unwrap().1.sequence, 2);
  }
  pages
}

/// Snapshots every non-grant (`G`) key/value pair in `store` for byte-exact live vs reopen vs
/// log-only rebuild parity comparison.
fn snapshot_non_grant_rows(store: &mut Store) -> Vec<(Vec<u8>, Vec<u8>)> {
  let mut out = mantle_engine::rows::Rows::new();
  let mut next = Vec::new();
  assert!(
    !store
      .rows_mut()
      .scan(b"", None, 1024, &mut out, &mut next)
      .unwrap()
  );
  out
    .iter()
    .filter(|(k, _)| k.first() != Some(&super::GRANTS))
    .map(|(k, v)| (k.to_vec(), v.to_vec()))
    .collect()
}

/// Exercises one `parity.rs` replacement matrix cell (`identical`/`partial`/`disjoint`/`empty` x
/// `cross`), verifying byte-exact non-grant row parity across live, cold reopen, and full log-only
/// rebuild.
fn assert_r11_replacement_row_parity_cell(label: &str, replacement: &[&[u8]], cross: bool) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let staging = Staging::new(0);
  let land_files = |s: &mut Store, repo: u128, seq: u64, files: &[&[u8]]| {
    let manifests: Vec<Vec<u8>> = files
      .iter()
      .map(|file| {
        let tid = *blake3::hash(file).as_bytes();
        texts::encode(&[r9_text_entry(
          file,
          &tid,
          tid,
          to_u64(file.len()),
          None,
          Place {
            payload: tid,
            offset: 0,
            len: to_u64(file.len()),
          },
        )])
      })
      .collect();
    let mut sections = Vec::with_capacity(files.len() * 2);
    for (file, manifest) in files.iter().zip(&manifests) {
      sections.push((SectionKind::Payload, Contents::Bytes(file)));
      sections.push((SectionKind::Texts, Contents::Bytes(manifest)));
    }
    s.land(
      Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: 0,
        grant: s.grant().id,
        work: seq,
        time_ns: seq,
        sections: 0,
      },
      &sections,
      &staging,
    )
    .unwrap();
  };
  land_files(&mut store, 1, 1, &[b"A", b"B"]);
  land_files(&mut store, 1, 2, &[b"B", b"E"]);
  if cross {
    land_files(&mut store, 2, 1, &[b"A", b"B", b"Z"]);
  }
  land_files(&mut store, 1, 1, replacement);
  let live_snap = snapshot_non_grant_rows(&mut store);
  store.checkpoint().unwrap();
  drop(store);
  let reopen_snap = snapshot_non_grant_rows(&mut open_store(dir.path()));
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  let rebuild_dir = ScratchDir::new(&format!("{label}-rebuild"));
  create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
  let rebuild_snap = snapshot_non_grant_rows(&mut open_store(rebuild_dir.path()));
  assert_eq!(live_snap, reopen_snap, "{label}: live vs reopen mismatch");
  assert_eq!(live_snap, rebuild_snap, "{label}: live vs rebuild mismatch");
}

/// A-946 R11 STATE SUGGESTION 1 & PARITY (`scale.rs` end-to-end `Store::forget` shared-content
/// `pages_read` linear scaling & `parity.rs` byte-exact non-grant row parity): Do: measure
/// cache-disabled `Store::forget(1, 1)` `pages_read` across `n in [64, 128, 256, 512]` shared vs
/// distinct content paths and verify all 8 `identical/partial/disjoint/empty x cross` replacement
/// matrix cells match byte-for-byte across live, reopen, and log-only rebuild.
///
/// Expect: 8x shared-content input stays strictly linear (`pages[512] <= 16 * pages[64]`) and all
/// 8 replacement matrix cells match byte-for-byte across all three views.
#[test]
fn r11_state_s1_store_forget_shared_content_scales_linearly_and_preserves_row_parity() {
  let mut shared_pages = Vec::new();
  for n in [64usize, 128, 256, 512] {
    let _ = measure_r11_s1_store_forget_shared_pages(&format!("r11-s1-dist-{n}"), n, false);
    shared_pages.push(measure_r11_s1_store_forget_shared_pages(
      &format!("r11-s1-shared-{n}"),
      n,
      true,
    ));
  }
  assert!(
    shared_pages[3] <= 16 * shared_pages[0],
    "end-to-end shared-content Store::forget exceeded linear page allowance: pages={shared_pages:?}"
  );
  for cross in [false, true] {
    for (label, repl) in [
      ("identical", [b"A".as_slice(), b"B"].as_slice()),
      ("partial", [b"B".as_slice()].as_slice()),
      ("disjoint", [b"D".as_slice()].as_slice()),
      ("empty", [].as_slice()),
    ] {
      assert_r11_replacement_row_parity_cell(&format!("r11-parity-{label}-{cross}"), repl, cross);
    }
  }
}

/// Drops the bare `BLOCK_DIGESTS` checkpoint marker from `ROWS_FILE` and checkpoints `rows` so
/// the next `Store::open` runs `payloads::stage_checkpoint_index`.
fn strip_block_marker_in_rows(dir: &std::path::Path) {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  let rows_file = super::open_existing(&root, ROWS_FILE).unwrap();
  let sizing = Sizing {
    memory: 8 << 20,
    disk: 1 << 30,
    extent_bytes: 128 << 10,
    fanout: 8,
  };
  let (config, mem, trunk) = engine_sizing(&rows_file, sizing).unwrap();
  let (mut db, applied) =
    mantle_engine::shard_db::ShardDb::open(rows_file, config, mem, trunk).unwrap();
  db.delete(&[super::BLOCK_DIGESTS]).unwrap();
  db.checkpoint(applied).unwrap();
}

/// Builds a markerless checkpoint where `seq=1` has corrupt `P1` and `seq=2` keeps `(a.txt, n1) -> A @ P2`,
/// optionally landing `P2` before the checkpoint.
fn setup_r12_b1_markerless_corrupt_p1(
  dir: &std::path::Path,
  text_a: &[u8],
  p1_bytes: &[u8],
  p2_bytes: &[u8],
  land_p2_before_checkpoint: bool,
) {
  let staging = Staging::new(0);
  let tid_a = *blake3::hash(text_a).as_bytes();
  let p1_id = *blake3::hash(p1_bytes).as_bytes();
  let p2_id = *blake3::hash(p2_bytes).as_bytes();
  let p1_off = {
    let mut store = open_store(dir);
    let e1 = r9_text_entry(
      b"a.txt",
      b"n1",
      tid_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: p1_id,
        offset: 3,
        len: to_u64(text_a.len()),
      },
    );
    r9_land_payload_and_texts(&mut store, (1, 1), p1_bytes, &[e1]);
    let cs1 = store.changesets(1, 1, 1).unwrap()[0];
    let p1_off = store.sections(&cs1).unwrap()[0].offset;
    let e2 = r9_text_entry(
      b"a.txt",
      b"n1",
      tid_a,
      to_u64(text_a.len()),
      None,
      Place {
        payload: p2_id,
        offset: 9,
        len: to_u64(text_a.len()),
      },
    );
    if land_p2_before_checkpoint {
      r9_land_payload_and_texts(&mut store, (1, 2), p2_bytes, &[e2]);
    } else {
      let t2 = texts::encode(&[e2]);
      store
        .land(
          Header {
            tool: Tool::Mercurial,
            repository: 1,
            sequence: 2,
            judged_over: 1,
            grant: store.grant().id,
            work: 2,
            time_ns: 2,
            sections: 1,
          },
          &[(SectionKind::Texts, Contents::Bytes(&t2))],
          &staging,
        )
        .unwrap();
    }
    store.checkpoint().unwrap();
    p1_off
  };
  strip_block_marker_in_rows(dir);
  flip_bit_in_file(&dir.join(LOG_FILE), p1_off + 1, 0);
}

/// Asserts both `T[tid]` and `I[path, tool_id]` resolve to `expected` at sequence `want_seq`.
fn assert_r12_text_and_tool_readable(
  store: &mut Store,
  (repo, path, tool_id): (u128, &[u8], &[u8]),
  (tid, expected, want_seq): (&[u8; 32], &[u8], u64),
  label: &str,
) {
  let staging = Staging::new(0);
  let mut cache = TextCache::new(1 << 20);
  let got_t = store.text_whole(&staging, repo, tid, &mut cache).unwrap();
  assert_eq!(got_t, Some(expected), "{label}: text_whole mismatch");
  let row_t = store.text_row(repo, tid).unwrap().unwrap();
  assert_eq!(row_t.sequence, want_seq, "{label}: T.sequence mismatch");
  let (got_tid, row_i) = store
    .texts_by_tools(repo, path, &[tool_id.to_vec()])
    .unwrap()[0]
    .unwrap();
  assert_eq!(
    (got_tid, row_i.sequence),
    (*tid, want_seq),
    "{label}: I row mismatch"
  );
  let got_i = store.place_bytes(&staging, &row_i.place).unwrap();
  assert_eq!(
    got_i.as_slice(),
    expected,
    "{label}: I place_bytes mismatch"
  );
}

/// A-946 R12 STATE BLOCKER 1 (`Store::open` post-`stage_checkpoint_index` health re-tracking): Do:
/// open two markerless checkpoints whose corrupt `seq=1` payload `P1` is dropped by
/// `stage_checkpoint_index` while `seq=2` keeps `(a.txt, n1) -> A @ P2`: (a) `P2` absent at open,
/// then landed as textless `seq=3`; (b) `P2` already present in the rebuilt checkpoint.
///
/// Expect: case (a) detects dead `T` and `I` post-rebuild and heals both to `seq=2` when `P2`
/// lands; case (b) heals both `T` and `I` immediately on the single open.
#[test]
fn r12_state_b1_open_recomputes_unhealthy_watches_after_stage_checkpoint_index() {
  let staging = Staging::new(0);
  let text_a = b"alpha-text-content-for-r12-b1";
  let tid_a = *blake3::hash(text_a).as_bytes();
  let mut p1 = b"P1:".to_vec();
  p1.extend_from_slice(text_a);
  let mut p2 = b"P2:extra:".to_vec();
  p2.extend_from_slice(text_a);

  let dir_a = ScratchDir::new("r12-b1-delayed-p2");
  setup_r12_b1_markerless_corrupt_p1(dir_a.path(), text_a, &p1, &p2, false);
  let mut store_a = open_store(dir_a.path());
  assert_eq!(store_a.corrupt_rows_skipped(), 1);
  assert!(
    store_a
      .text_whole(&staging, 1, &tid_a, &mut TextCache::new(0))
      .is_err()
  );
  store_a
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 1,
        sequence: 3,
        judged_over: 2,
        grant: store_a.grant().id,
        work: 3,
        time_ns: 3,
        sections: 1,
      },
      &[(SectionKind::Payload, Contents::Bytes(&p2))],
      &staging,
    )
    .unwrap();
  assert_r12_text_and_tool_readable(
    &mut store_a,
    (1, b"a.txt", b"n1"),
    (&tid_a, text_a, 2),
    "r12-b1-delayed-p2",
  );

  let dir_b = ScratchDir::new("r12-b1-immediate-p2");
  setup_r12_b1_markerless_corrupt_p1(dir_b.path(), text_a, &p1, &p2, true);
  let mut store_b = open_store(dir_b.path());
  assert_eq!(store_b.corrupt_rows_skipped(), 1);
  assert_r12_text_and_tool_readable(
    &mut store_b,
    (1, b"a.txt", b"n1"),
    (&tid_a, text_a, 2),
    "r12-b1-immediate-p2",
  );
}

/// Lands a single textless `Payload` section in `(repo, seq)`.
fn r12_land_payload(store: &mut Store, (repo, seq): (u128, u64), bytes: &[u8]) {
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: seq.saturating_sub(1),
        grant: store.grant().id,
        work: seq,
        time_ns: seq,
        sections: 1,
      },
      &[(SectionKind::Payload, Contents::Bytes(bytes))],
      &Staging::new(0),
    )
    .unwrap();
}

/// Lands a single `Texts`-only section in `(repo, seq)` referencing `payload_id` at `offset`.
fn r12_land_texts_only(
  store: &mut Store,
  (repo, seq): (u128, u64),
  (path, tool_id, body): (&[u8], &[u8], &[u8]),
  (payload_id, offset): ([u8; 32], u64),
) {
  let tid = *blake3::hash(body).as_bytes();
  let encoded = texts::encode(&[r9_text_entry(
    path,
    tool_id,
    tid,
    to_u64(body.len()),
    None,
    Place {
      payload: payload_id,
      offset,
      len: to_u64(body.len()),
    },
  )]);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: repo,
        sequence: seq,
        judged_over: seq.saturating_sub(1),
        grant: store.grant().id,
        work: seq,
        time_ns: seq,
        sections: 1,
      },
      &[(SectionKind::Texts, Contents::Bytes(&encoded))],
      &Staging::new(0),
    )
    .unwrap();
}

/// Exercises R12-B2 Variant 2A (`restore-alternate` / `checkpoint-first`) via either `forget` or
/// `replace`, checking live, checkpoint reopen, and (when `replace`) log-only rebuild.
fn assert_r12_b2_variant_2a(label: &str, use_replace: bool, reopen_before_restore: bool) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let text_a = b"alpha-text-content-for-r12-b2";
  let tid_a = *blake3::hash(text_a).as_bytes();
  let mut p1 = b"P1:".to_vec();
  p1.extend_from_slice(text_a);
  let mut p2 = b"P2:alt:".to_vec();
  p2.extend_from_slice(text_a);
  let (p1_id, p2_id) = (*blake3::hash(&p1).as_bytes(), *blake3::hash(&p2).as_bytes());

  r12_land_payload(&mut store, (2, 1), &p1);
  r12_land_payload(&mut store, (2, 2), &p2);
  r12_land_texts_only(&mut store, (1, 1), (b"a.txt", b"n1", text_a), (p1_id, 3));
  r12_land_texts_only(&mut store, (1, 2), (b"a.txt", b"n1", text_a), (p2_id, 7));
  if use_replace {
    r12_land_payload(&mut store, (2, 2), b"other-second");
    r12_land_payload(&mut store, (2, 1), b"other-first");
  } else {
    store.forget(2, 2).unwrap();
    store.forget(2, 1).unwrap();
  }
  if reopen_before_restore {
    store.checkpoint().unwrap();
    drop(store);
    store = open_store(dir.path());
  }
  r12_land_payload(&mut store, (2, 3), &p2);
  assert_r12_text_and_tool_readable(
    &mut store,
    (1, b"a.txt", b"n1"),
    (&tid_a, text_a, 2),
    &format!("{label}-live"),
  );
  store.checkpoint().unwrap();
  drop(store);
  let mut reopened = open_store(dir.path());
  assert_r12_text_and_tool_readable(
    &mut reopened,
    (1, b"a.txt", b"n1"),
    (&tid_a, text_a, 2),
    &format!("{label}-reopen"),
  );
  if use_replace {
    let rebuild_dir = ScratchDir::new(&format!("{label}-rebuild"));
    let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
    create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
    let mut rebuilt = open_store(rebuild_dir.path());
    assert_r12_text_and_tool_readable(
      &mut rebuilt,
      (1, b"a.txt", b"n1"),
      (&tid_a, text_a, 2),
      &format!("{label}-rebuild"),
    );
  }
}

/// Exercises R12-B2 Variant 2B: `T[A]` is already healthy via `b.txt` on `P3` while `I[a.txt, n1]`
/// is dead on `P1` with keeper `seq=2` on `P2`; landing `P2` must heal `I` live, across reopen,
/// and on log-only rebuild.
fn assert_r12_b2_variant_2b(label: &str, reopen_before_restore: bool) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let text_a = b"alpha-text-content-for-r12-b2-2b";
  let tid_a = *blake3::hash(text_a).as_bytes();
  let mut p1 = b"P1:".to_vec();
  p1.extend_from_slice(text_a);
  let mut p2 = b"P2:alt:".to_vec();
  p2.extend_from_slice(text_a);
  let mut p3 = b"P3:other:".to_vec();
  p3.extend_from_slice(text_a);
  let (p1_id, p2_id, p3_id) = (
    *blake3::hash(&p1).as_bytes(),
    *blake3::hash(&p2).as_bytes(),
    *blake3::hash(&p3).as_bytes(),
  );

  r12_land_payload(&mut store, (2, 1), &p1);
  r12_land_payload(&mut store, (2, 2), &p2);
  r12_land_payload(&mut store, (2, 3), &p3);
  r12_land_texts_only(&mut store, (1, 1), (b"a.txt", b"n1", text_a), (p1_id, 3));
  r12_land_texts_only(&mut store, (1, 2), (b"a.txt", b"n1", text_a), (p2_id, 7));
  r12_land_texts_only(&mut store, (1, 3), (b"b.txt", b"", text_a), (p3_id, 9));
  r12_land_payload(&mut store, (2, 2), b"drop-p2");
  r12_land_payload(&mut store, (2, 1), b"drop-p1");
  assert_eq!(store.text_row(1, &tid_a).unwrap().unwrap().sequence, 3);
  if reopen_before_restore {
    store.checkpoint().unwrap();
    drop(store);
    store = open_store(dir.path());
  }
  r12_land_payload(&mut store, (2, 4), &p2);

  let check_tool = |s: &mut Store, phase: &str| {
    let (got_tid, row_i) = s.texts_by_tools(1, b"a.txt", &[b"n1".to_vec()]).unwrap()[0].unwrap();
    assert_eq!((got_tid, row_i.sequence), (tid_a, 2), "{phase}: I row");
    assert_eq!(
      s.place_bytes(&Staging::new(0), &row_i.place)
        .unwrap()
        .as_slice(),
      text_a,
      "{phase}: I place_bytes"
    );
  };
  check_tool(&mut store, &format!("{label}-live"));
  store.checkpoint().unwrap();
  drop(store);
  check_tool(&mut open_store(dir.path()), &format!("{label}-reopen"));
  let rebuild_dir = ScratchDir::new(&format!("{label}-rebuild"));
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  create_file_with(&rebuild_dir.path().join(LOG_FILE), &log_bytes);
  check_tool(
    &mut open_store(rebuild_dir.path()),
    &format!("{label}-rebuild"),
  );
}

/// A-946 R12 STATE BLOCKER 2 (dead-`P` `I`-row watching and healing): Do: exercise Variant 2A
/// (live, checkpoint-first reopen, forget, and replace with log-only rebuild parity) AND Variant
/// 2B (`T[A]` already healthy on `P3` while `I[a.txt, n1]` is dead on `P1` with keeper `seq=2` on
/// `P2`) across live, reopen, and log-only rebuild.
///
/// Expect: landing `P2` heals `I[a.txt, n1]` to `seq=2` so `place_bytes` returns `Ok(text_a)` in
/// every variant and view.
#[test]
fn r12_state_b2_dead_payload_tool_rows_heal_on_alternate_payload_arrival() {
  assert_r12_b2_variant_2a("r12-b2-2a-forget-live", false, false);
  assert_r12_b2_variant_2a("r12-b2-2a-forget-reopen", false, true);
  assert_r12_b2_variant_2a("r12-b2-2a-replace-live", true, false);
  assert_r12_b2_variant_2a("r12-b2-2a-replace-reopen", true, true);
  assert_r12_b2_variant_2b("r12-b2-2b-live", false);
  assert_r12_b2_variant_2b("r12-b2-2b-reopen", true);
}

/// Measures cache-disabled `pages_read` for one fresh land vs one replacement of an unreferenced
/// single-owner payload in repo 2 alongside `n` files in repo 1 (mirrors Codex `unrelated_work`).
fn measure_r12_b3_unrelated_replacement_pages(label: &str, n: u32) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let payload: Vec<u8> = (0..n).flat_map(u32::to_le_bytes).collect();
  let pid = *blake3::hash(&payload).as_bytes();
  let entries: Vec<TextEntry> = (0..n)
    .map(|idx| {
      let bytes = idx.to_le_bytes();
      r9_text_entry(
        format!("tree/{idx}").as_bytes(),
        &bytes,
        *blake3::hash(&bytes).as_bytes(),
        4,
        None,
        Place {
          payload: pid,
          offset: u64::from(idx) * 4,
          len: 4,
        },
      )
    })
    .collect();
  r9_land_payload_and_texts(&mut store, (1, 1), &payload, &entries);
  r12_land_payload(&mut store, (2, 1), b"old-unreferenced-content");
  store.checkpoint().unwrap();
  drop(store);

  let mut store = open_store(dir.path());
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  store.rows_mut().flush().unwrap();
  let before_fresh = store.rows_mut().stats().2.pages_read;
  r12_land_payload(&mut store, (2, 2), b"new-unreferenced-content");
  let fresh = store
    .rows_mut()
    .stats()
    .2
    .pages_read
    .saturating_sub(before_fresh);
  store.rows_mut().flush().unwrap();
  let before_repl = store.rows_mut().stats().2.pages_read;
  r12_land_payload(&mut store, (2, 1), b"replacement-unreferenced-content");
  let replacement = store
    .rows_mut()
    .stats()
    .2
    .pages_read
    .saturating_sub(before_repl);
  let sample = (n - 1).to_le_bytes();
  assert_eq!(
    store
      .text_whole(
        &Staging::new(0),
        1,
        blake3::hash(&sample).as_bytes(),
        &mut TextCache::new(0),
      )
      .unwrap(),
    Some(sample.as_slice())
  );
  (fresh, replacement)
}

/// A-946 R12 STATE BLOCKER 3 (`shared_payloads` O(1) unrelated replacement): Do: measure
/// cache-disabled `pages_read` for replacing an unreferenced single-owner payload in repo 2 while
/// repo 1 holds `n = 64, 256, 1024` files (after checkpoint+reopen), and verify shared-payload
/// replacement (`r11_state_b1` 1A-1C) continues to heal cleanly.
///
/// Expect: replacement excess pages over fresh land stay O(1) across 16x repo growth
/// (`large_excess <= 2 * small_excess.max(1)`), with zero `T`/`I` table scan.
#[test]
fn r12_state_b3_unrelated_payload_replacement_stays_constant_pages() {
  let small = measure_r12_b3_unrelated_replacement_pages("r12-b3-64", 64);
  let _ = measure_r12_b3_unrelated_replacement_pages("r12-b3-256", 256);
  let large = measure_r12_b3_unrelated_replacement_pages("r12-b3-1024", 1024);
  let small_excess = small.1.saturating_sub(small.0);
  let large_excess = large.1.saturating_sub(large.0);
  assert!(
    large_excess <= 2 * small_excess.max(1),
    "unrelated payload replacement scaled with repo size: small={small:?} large={large:?}"
  );
  assert_r11_b1_variant_1a_textless_replaced_seq();
  assert_r11_b1_variant_1b_healthy_retired_and_dependent();
  assert_r11_b1_variant_1c_cyclic_incoming_delta();
}

/// Measures cache-disabled `pages_read` when landing either a forgotten non-canonical keeper's
/// former base (`y`) or an unrelated whole text after `forget(1, 10)` and `forget(1, 2)` alongside
/// `n` background files (mirrors Codex `retired_watch`).
fn measure_r12_b4_retired_watch_pages(label: &str, n: u32, reopen: bool, former_base: bool) -> u64 {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  let files: Vec<Vec<u8>> = (0..n)
    .map(|idx| format!("other/{idx}").into_bytes())
    .collect();
  let items: Vec<R11ChainItem<'_>> = files
    .iter()
    .map(|f| (f.as_slice(), None, f.as_slice()))
    .collect();
  r11_land_chain_entries(&mut store, (1, 9), &items);
  let (x, y, a) = (
    b"first base".as_slice(),
    b"second base long".as_slice(),
    b"dependent".as_slice(),
  );
  r11_land_chain_entries(&mut store, (1, 10), &[(x, None, x), (y, None, y)]);
  r11_land_chain_entries(&mut store, (1, 1), &[(a, Some(x), a)]);
  r11_land_chain_entries(&mut store, (1, 2), &[(a, Some(y), a)]);
  store.forget(1, 10).unwrap();
  store.forget(1, 2).unwrap();
  assert_eq!(
    store
      .text_row(1, blake3::hash(a).as_bytes())
      .unwrap()
      .unwrap()
      .sequence,
    1
  );
  if reopen {
    drop(store);
    store = open_store(dir.path());
  }
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  store.rows_mut().flush().unwrap();
  let before = store.rows_mut().stats().2.pages_read;
  let restored = if former_base { y } else { b"unrelated whole!" };
  r11_land_chain_entries(&mut store, (1, 11), &[(restored, None, restored)]);
  let work = store.rows_mut().stats().2.pages_read.saturating_sub(before);
  assert!(matches!(
    store.text_whole(
      &Staging::new(0),
      1,
      blake3::hash(a).as_bytes(),
      &mut TextCache::new(0),
    ),
    Err(StoreError::BadRow)
  ));
  // Non-vacuity: landing the STILL-LIVE keeper's base `x` must still heal `a`.
  r11_land_chain_entries(&mut store, (1, 12), &[(x, None, x)]);
  assert_eq!(
    store
      .text_whole(
        &Staging::new(0),
        1,
        blake3::hash(a).as_bytes(),
        &mut TextCache::new(0),
      )
      .unwrap(),
    Some(a)
  );
  work
}

/// A-946 R12 STATE BLOCKER 4 (`Store::forget` watch refresh on non-canonical keeper retirement):
/// Do: break `a` (`seq=1: a->x`, `seq=2: a->y`) by forgetting `(x, y)` at `seq=10`, then forget
/// non-canonical keeper `seq=2`, and measure cache-disabled `pages_read` when landing former base
/// `y` live vs after reopen across `n = 64, 512` background files.
///
/// Expect: landing forgotten alternate base `y` stays O(1) (`before_open <= 2 * unrelated.max(after_open).max(1)`),
/// while subsequently landing surviving keeper base `x` still heals `a`.
#[test]
fn r12_state_b4_forget_noncanonical_keeper_prunes_stale_watch() {
  for n in [64u32, 512] {
    let unrelated =
      measure_r12_b4_retired_watch_pages(&format!("r12-b4-unrel-{n}"), n, false, false);
    let before_open =
      measure_r12_b4_retired_watch_pages(&format!("r12-b4-live-{n}"), n, false, true);
    let after_open =
      measure_r12_b4_retired_watch_pages(&format!("r12-b4-reopen-{n}"), n, true, true);
    assert!(
      before_open <= 2 * unrelated.max(after_open).max(1),
      "n={n}: stale watch survived forget(1,2): before_open={before_open} unrelated={unrelated} after_open={after_open}"
    );
  }
}

/// Populates `n` healthy 4-byte files in repository 1 at `(1, 1)` for O(1) page-scaling checks.
fn r13_populate_background(store: &mut Store, n: u32) {
  let payload: Vec<u8> = (0..n).flat_map(u32::to_le_bytes).collect();
  let pid = *blake3::hash(&payload).as_bytes();
  let entries: Vec<TextEntry> = (0..n)
    .map(|idx| {
      let bytes = idx.to_le_bytes();
      r9_text_entry(
        format!("tree/{idx}").as_bytes(),
        &bytes,
        *blake3::hash(&bytes).as_bytes(),
        4,
        None,
        Place {
          payload: pid,
          offset: u64::from(idx) * 4,
          len: 4,
        },
      )
    })
    .collect();
  r9_land_payload_and_texts(store, (1, 1), &payload, &entries);
}

/// Flushes dirty memtable pages and counts `ShardDb` `pages_read` during `op`.
fn r13_measure_pages(store: &mut Store, op: impl FnOnce(&mut Store)) -> u64 {
  store.rows_mut().flush().unwrap();
  let before = store.rows_mut().stats().2.pages_read;
  op(store);
  store.rows_mut().stats().2.pages_read.saturating_sub(before)
}

/// Measures cache-disabled `(fresh_pages, late_arrival_pages)` after a non-replacement fresh land
/// heals a dead-`P` `I` row via a different live payload (live vs checkpoint+reopen).
fn measure_r13_b1_healed_tool_pages(label: &str, n: u32, reopen: bool) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  r13_populate_background(&mut store, n);
  let (word, live, late) = (
    b"stable".as_slice(),
    b"0stable".as_slice(),
    b"1stable".as_slice(),
  );
  let (live_id, late_id) = (
    *blake3::hash(live).as_bytes(),
    *blake3::hash(late).as_bytes(),
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    live,
    &[r9_text_entry(
      b"stable",
      b"first",
      *blake3::hash(word).as_bytes(),
      word.len() as u64,
      None,
      Place {
        payload: live_id,
        offset: 1,
        len: word.len() as u64,
      },
    )],
  );
  r12_land_texts_only(
    &mut store,
    (1, 3),
    (b"stable", b"second", word),
    (late_id, 1),
  );
  r12_land_texts_only(
    &mut store,
    (1, 4),
    (b"stable", b"second", word),
    (live_id, 1),
  );
  if reopen {
    store.checkpoint().unwrap();
    drop(store);
    store = open_store(dir.path());
  }
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let fresh = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 99), b"fresh-other"));
  let arrival = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 100), late));
  let (_, row) = store
    .texts_by_tools(1, b"stable", &[b"second".to_vec()])
    .unwrap()[0]
    .unwrap();
  assert_eq!(
    store
      .place_bytes(&Staging::new(0), &row.place)
      .unwrap()
      .as_slice(),
    word
  );
  (fresh, arrival)
}

/// A-946 R13 STATE BLOCKER 1 (stale `tool_payloads` watch after fresh-land dead-`P` `I`-row heal):
/// Do: heal a dead-`P` `I` row via a non-replacement fresh land using a different live payload,
/// then measure cache-disabled `pages_read` when the old dead payload later lands in repo 2 across
/// `n = 64, 256, 1024` files (live vs reopen), and verify an unrelated still-dead `I` row keeps
/// its active watch and heals when its payload arrives.
///
/// Expect: late arrival of the pruned old payload reads O(1) pages matching reopen
/// (`large_excess <= 2 * small_excess.max(1)` and `live_excess <= reopen_excess + 2`), while
/// unhealed sibling dead `I` rows still heal on payload arrival.
#[test]
fn r13_state_b1_fresh_land_healing_dead_tool_prunes_stale_watch() {
  let small_live = measure_r13_b1_healed_tool_pages("r13-b1-live-64", 64, false);
  let _ = measure_r13_b1_healed_tool_pages("r13-b1-live-256", 256, false);
  let large_live = measure_r13_b1_healed_tool_pages("r13-b1-live-1024", 1024, false);
  let large_reopen = measure_r13_b1_healed_tool_pages("r13-b1-reopen-1024", 1024, true);
  let small_excess = small_live.1.saturating_sub(small_live.0);
  let large_excess = large_live.1.saturating_sub(large_live.0);
  let reopen_excess = large_reopen.1.saturating_sub(large_reopen.0);
  assert!(
    large_excess <= 2 * small_excess.max(1) && large_excess <= reopen_excess + 2,
    "stale tool_payloads watch survived fresh heal: small={small_live:?} large={large_live:?} reopen={large_reopen:?}"
  );

  let dir = ScratchDir::new("r13-b1-sibling-still-heals");
  let mut store = open_store(dir.path());
  let (word, live, dead_a, dead_b) = (
    b"stable".as_slice(),
    b"0stable".as_slice(),
    b"1stable".as_slice(),
    b"2stable".as_slice(),
  );
  let (live_id, dead_a_id, dead_b_id) = (
    *blake3::hash(live).as_bytes(),
    *blake3::hash(dead_a).as_bytes(),
    *blake3::hash(dead_b).as_bytes(),
  );
  r12_land_payload(&mut store, (2, 1), live);
  r12_land_texts_only(&mut store, (1, 1), (b"f", b"t1", word), (dead_a_id, 1));
  r12_land_texts_only(&mut store, (1, 2), (b"f", b"t2", word), (dead_b_id, 1));
  r12_land_texts_only(&mut store, (1, 3), (b"f", b"t1", word), (live_id, 1));
  r12_land_payload(&mut store, (2, 2), dead_b);
  let (_, row) = store.texts_by_tools(1, b"f", &[b"t2".to_vec()]).unwrap()[0].unwrap();
  assert_eq!(
    store
      .place_bytes(&Staging::new(0), &row.place)
      .unwrap()
      .as_slice(),
    word
  );

  // Same-changeset dead-then-live I row in an otherwise unwatched repo must also prune the
  // transient dead-P watch immediately so late arrival of `dead` stays O(1).
  let same_cs_small = measure_r13_b1_same_changeset_dead_then_live_pages("r13-b1-same-cs-64", 64);
  let same_cs_large =
    measure_r13_b1_same_changeset_dead_then_live_pages("r13-b1-same-cs-1024", 1024);
  let same_cs_small_excess = same_cs_small.1.saturating_sub(same_cs_small.0);
  let same_cs_large_excess = same_cs_large.1.saturating_sub(same_cs_large.0);
  assert!(
    same_cs_large_excess <= 2 * same_cs_small_excess.max(1),
    "same-changeset dead-then-live tool watch leaked: small={same_cs_small:?} large={same_cs_large:?}"
  );
}

/// Measures cache-disabled `(fresh_pages, late_arrival_pages)` when one changeset writes a dead-`P`
/// `I` row at ordinal 0 and heals the same `(path, tool_id)` with a live-`P` entry at ordinal 1
/// inside an unwatched repository.
fn measure_r13_b1_same_changeset_dead_then_live_pages(label: &str, n: u32) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  r13_populate_background(&mut store, n);
  let (word, live, dead) = (
    b"same-cs".as_slice(),
    b"0same-cs".as_slice(),
    b"1same-cs".as_slice(),
  );
  let (word_id, live_id, dead_id) = (
    *blake3::hash(word).as_bytes(),
    *blake3::hash(live).as_bytes(),
    *blake3::hash(dead).as_bytes(),
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 2),
    live,
    &[
      r9_text_entry(
        b"same",
        b"node",
        word_id,
        word.len() as u64,
        None,
        Place {
          payload: dead_id,
          offset: 1,
          len: word.len() as u64,
        },
      ),
      r9_text_entry(
        b"same",
        b"node",
        word_id,
        word.len() as u64,
        None,
        Place {
          payload: live_id,
          offset: 1,
          len: word.len() as u64,
        },
      ),
    ],
  );
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let fresh = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 1), b"fresh-other"));
  let arrival = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 2), dead));
  let (_, row) = store
    .texts_by_tools(1, b"same", &[b"node".to_vec()])
    .unwrap()[0]
    .unwrap();
  assert_eq!(
    store
      .place_bytes(&Staging::new(0), &row.place)
      .unwrap()
      .as_slice(),
    word
  );
  (fresh, arrival)
}

/// Measures cache-disabled `(fresh_pages, op_pages)` for either payload-only replacement or
/// payload-only `Store::forget` in repo 1 while repo 1 holds `n` background files and an
/// unrelated active watch, confirming the watch still heals afterward.
fn measure_r13_b2_watched_payload_only_pages(label: &str, n: u32, use_forget: bool) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  r13_populate_background(&mut store, n);
  let (word, absent1, absent2) = (
    b"delayed-text".as_slice(),
    b"pack-1:delayed-text".as_slice(),
    b"pack-2:delayed-text".as_slice(),
  );
  let (abs1_id, abs2_id) = (
    *blake3::hash(absent1).as_bytes(),
    *blake3::hash(absent2).as_bytes(),
  );
  r12_land_texts_only(
    &mut store,
    (1, 2),
    (b"delayed", b"node", word),
    (abs1_id, 7),
  );
  r12_land_texts_only(
    &mut store,
    (1, 3),
    (b"delayed", b"node", word),
    (abs2_id, 7),
  );
  r12_land_payload(&mut store, (1, 20), b"old-single-owner");
  store.checkpoint().unwrap();
  drop(store);

  let mut store = open_store(dir.path());
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let fresh = r13_measure_pages(&mut store, |s| r12_land_payload(s, (1, 21), b"fresh-other"));
  let op = r13_measure_pages(&mut store, |s| {
    if use_forget {
      assert!(s.forget(1, 20).unwrap() > 0);
    } else {
      r12_land_payload(s, (1, 20), b"new-single-owner");
    }
  });
  // Non-vacuity: unrelated active watch in repo 1 still heals when absent2 lands.
  r12_land_payload(&mut store, (2, 1), absent2);
  let word_id = *blake3::hash(word).as_bytes();
  assert_r12_text_and_tool_readable(
    &mut store,
    (1, b"delayed", b"node"),
    (&word_id, word, 3),
    label,
  );
  (fresh, op)
}

/// A-946 R13 STATE BLOCKER 2 (O(1) payload-only replace and `Store::forget` in a watched repo):
/// Do: measure cache-disabled `pages_read` for replacing and forgetting a payload-only changeset
/// in repo 1 while repo 1 holds `n = 64, 256, 1024` files and an unrelated active watch.
///
/// Expect: excess pages stay O(1) across 16x repo growth (`large_excess <= 2 * small_excess.max(1)`)
/// for both payload-only replacement and payload-only `Store::forget`, while the active watch
/// still heals cleanly on subsequent payload arrival.
#[test]
fn r13_state_b2_payload_only_replace_and_forget_in_watched_repo_stay_constant_pages() {
  for use_forget in [false, true] {
    let tag = if use_forget { "forget" } else { "replace" };
    let small =
      measure_r13_b2_watched_payload_only_pages(&format!("r13-b2-{tag}-64"), 64, use_forget);
    let _ =
      measure_r13_b2_watched_payload_only_pages(&format!("r13-b2-{tag}-256"), 256, use_forget);
    let large =
      measure_r13_b2_watched_payload_only_pages(&format!("r13-b2-{tag}-1024"), 1024, use_forget);
    let small_excess = small.1.saturating_sub(small.0);
    let large_excess = large.1.saturating_sub(large.0);
    assert!(
      large_excess <= 2 * small_excess.max(1),
      "payload-only {tag} in watched repo scaled with repo size: small={small:?} large={large:?}"
    );
  }
}

/// Scenario selector for `r13_state_b3` O(1) `shared_payloads` scaling measurements.
#[derive(Clone, Copy)]
enum R13B3Mode {
  RetryPayloadOnly,
  RetryWithTexts,
  RetiredShare,
}

/// Measures cache-disabled `(fresh_pages, replacement_pages)` for `R13B3Mode` alongside `n` files.
fn measure_r13_b3_pages(label: &str, n: u32, mode: R13B3Mode) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  r13_populate_background(&mut store, n);
  let old = b"old-single-owner-payload";
  let old_id = *blake3::hash(old).as_bytes();
  let new = b"new-single-owner-payload";
  let new_id = *blake3::hash(new).as_bytes();
  match mode {
    R13B3Mode::RetryWithTexts => {
      let entry = r9_text_entry(
        b"r2/file",
        b"tool-old",
        old_id,
        old.len() as u64,
        None,
        Place {
          payload: old_id,
          offset: 0,
          len: old.len() as u64,
        },
      );
      r9_land_payload_and_texts(&mut store, (2, 20), old, &[entry]);
    }
    R13B3Mode::RetryPayloadOnly | R13B3Mode::RetiredShare => {
      r12_land_payload(&mut store, (2, 20), old);
    }
  }
  store.checkpoint().unwrap();
  drop(store);

  let mut store = open_store(dir.path());
  match mode {
    R13B3Mode::RetryPayloadOnly => r12_land_payload(&mut store, (2, 20), old),
    R13B3Mode::RetryWithTexts => {
      let entry = r9_text_entry(
        b"r2/file",
        b"tool-old",
        old_id,
        old.len() as u64,
        None,
        Place {
          payload: old_id,
          offset: 0,
          len: old.len() as u64,
        },
      );
      r9_land_payload_and_texts(&mut store, (2, 20), old, &[entry]);
    }
    R13B3Mode::RetiredShare => {
      r12_land_payload(&mut store, (3, 1), old);
      assert!(store.forget(3, 1).unwrap() > 0);
    }
  }
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let fresh = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 21), b"fresh-other"));
  let replaced = r13_measure_pages(&mut store, |s| match mode {
    R13B3Mode::RetryWithTexts => {
      let entry = r9_text_entry(
        b"r2/file",
        b"tool-new",
        new_id,
        new.len() as u64,
        None,
        Place {
          payload: new_id,
          offset: 0,
          len: new.len() as u64,
        },
      );
      r9_land_payload_and_texts(s, (2, 20), new, &[entry]);
    }
    R13B3Mode::RetryPayloadOnly | R13B3Mode::RetiredShare => r12_land_payload(s, (2, 20), new),
  });
  (fresh, replaced)
}

/// Soundness check: when replacing `(1, 1)` promotes an earlier cross-repo payload-only alternate
/// in `(2, 1)` to primary `P`, `(1, 1)`'s replacement `Texts` referencing that payload must mark
/// it shared so later forgetting `(2, 1)` (after `(1, 1)`'s copy corrupts) heals `(1, 1)`'s `T`/`I`.
fn assert_r13_b3_promoted_cross_repo_alternate_heals() {
  let dir = ScratchDir::new("r13-b3-promoted-alt-soundness");
  let mut store = open_store(dir.path());
  let text = b"shared-text-for-promoted-alt";
  let tid = *blake3::hash(text).as_bytes();
  let mut p_shared = b"SHARED:".to_vec();
  p_shared.extend_from_slice(text);
  let p_shared_id = *blake3::hash(&p_shared).as_bytes();
  let mut p_backup = b"BACKUP:xx:".to_vec();
  p_backup.extend_from_slice(text);
  let p_backup_id = *blake3::hash(&p_backup).as_bytes();

  let shared_entry = r9_text_entry(
    b"f.txt",
    b"n1",
    tid,
    text.len() as u64,
    None,
    Place {
      payload: p_shared_id,
      offset: 7,
      len: text.len() as u64,
    },
  );
  let backup_entry = r9_text_entry(
    b"f.txt",
    b"n1",
    tid,
    text.len() as u64,
    None,
    Place {
      payload: p_backup_id,
      offset: 10,
      len: text.len() as u64,
    },
  );
  r9_land_payload_and_texts(
    &mut store,
    (1, 1),
    &p_shared,
    std::slice::from_ref(&shared_entry),
  );
  r9_land_payload_and_texts(&mut store, (1, 2), &p_backup, &[backup_entry]);
  r12_land_payload(&mut store, (2, 1), &p_shared);
  // Replace (1, 1) with same payload+text: promotes (2, 1)'s earlier alternate to primary P.
  r9_land_payload_and_texts(&mut store, (1, 1), &p_shared, &[shared_entry]);
  let cs1 = store.changesets(1, 1, 1).unwrap();
  let sec_p = store
    .sections(&cs1[0])
    .unwrap()
    .into_iter()
    .find(|sec| sec.kind == SectionKind::Payload)
    .unwrap();
  store.checkpoint().unwrap();
  // Corrupt (1, 1)'s new alternate payload copy on disk, then forget (2, 1) live.
  flip_bit_in_file(&dir.path().join(LOG_FILE), sec_p.offset, 0);
  store.forget(2, 1).unwrap();
  assert_r12_text_and_tool_readable(
    &mut store,
    (1, b"f.txt", b"n1"),
    (&tid, text, 2),
    "r13-b3-promoted-alt",
  );
}

/// Soundness check: when a changeset's `Texts` section or record header is corrupt on disk while
/// another repo holds a duplicate alternate `P` row, forgetting that damaged changeset still
/// preserves shared-payload tracking and heals surviving keepers cleanly.
fn assert_r13_b3_corrupt_record_with_alternate_payload_heals(corrupt_header: bool) {
  let tag = if corrupt_header { "header" } else { "texts" };
  let dir = ScratchDir::new(&format!("r13-b3-corrupt-{tag}-soundness"));
  let mut store = open_store(dir.path());
  let text = b"corrupt-texts-soundness-body";
  let tid = *blake3::hash(text).as_bytes();
  let mut p_shared = b"CORR:".to_vec();
  p_shared.extend_from_slice(text);
  let p_shared_id = *blake3::hash(&p_shared).as_bytes();
  let mut p_backup = b"ALT:ok:".to_vec();
  p_backup.extend_from_slice(text);
  let p_backup_id = *blake3::hash(&p_backup).as_bytes();

  let shared_entry = r9_text_entry(
    b"c.txt",
    b"n1",
    tid,
    text.len() as u64,
    None,
    Place {
      payload: p_shared_id,
      offset: 5,
      len: text.len() as u64,
    },
  );
  let backup_entry = r9_text_entry(
    b"c.txt",
    b"n1",
    tid,
    text.len() as u64,
    None,
    Place {
      payload: p_backup_id,
      offset: 7,
      len: text.len() as u64,
    },
  );
  r9_land_payload_and_texts(&mut store, (1, 1), &p_shared, &[shared_entry]);
  r12_land_payload(&mut store, (2, 1), &p_shared);
  r12_land_texts_only(
    &mut store,
    (1, 2),
    (b"c.txt", b"n1", text),
    (p_shared_id, 5),
  );
  r9_land_payload_and_texts(&mut store, (1, 3), &p_backup, &[backup_entry]);
  let cs1 = store.changesets(1, 1, 1).unwrap();
  let corrupt_offset = if corrupt_header {
    cs1[0].offset
  } else {
    store
      .sections(&cs1[0])
      .unwrap()
      .into_iter()
      .find(|sec| sec.kind == SectionKind::Texts)
      .unwrap()
      .offset
  };
  store.checkpoint().unwrap();
  drop(store);
  let mut store = open_store(dir.path());
  // Reopen leaves `p_shared` out of `shared_payloads` (`Single(1, 1)` matches primary `P`);
  // corrupt `(1, 1)`'s `Texts` section or record header, forget `(1, 1)` (promoting `(2, 1)` `P`
  // and `(1, 2)` `T`/`I`), then forget `(2, 1)` so `(1, 2)`'s `T`/`I` heals to `(1, 3)` `p_backup`.
  flip_bit_in_file(&dir.path().join(LOG_FILE), corrupt_offset, 0);
  store.forget(1, 1).unwrap();
  assert_r12_text_and_tool_readable(
    &mut store,
    (1, b"c.txt", b"n1"),
    (&tid, text, 2),
    &format!("r13-b3-after-corrupt-{tag}-forget"),
  );
  store.forget(2, 1).unwrap();
  assert_r12_text_and_tool_readable(
    &mut store,
    (1, b"c.txt", b"n1"),
    (&tid, text, 3),
    &format!("r13-b3-after-corrupt-{tag}-alt-forget"),
  );
}

/// Measures cache-disabled `(fresh_pages, replacement_pages)` for replacing an unreferenced
/// payload in repo 2 after forgetting a sibling record in repo 3 that held BOTH an unreferenced
/// duplicate of that payload and an unrelated corrupt payload section.
fn measure_r13_b3_corrupt_sibling_duplicate_pages(label: &str, n: u32) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  let mut store = open_store(dir.path());
  r13_populate_background(&mut store, n);
  let dup = b"unreferenced-dup-alongside-corrupt-sibling";
  let victim = b"corrupt-sibling-payload-in-repo-3";
  r12_land_payload(&mut store, (2, 20), dup);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository: 3,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 2,
      },
      &[
        (SectionKind::Payload, Contents::Bytes(dup)),
        (SectionKind::Payload, Contents::Bytes(victim)),
      ],
      &Staging::new(0),
    )
    .unwrap();
  let cs3 = store.changesets(3, 1, 1).unwrap();
  let victim_sec = store.sections(&cs3[0]).unwrap()[1];
  store.checkpoint().unwrap();
  flip_bit_in_file(&dir.path().join(LOG_FILE), victim_sec.offset, 0);
  assert!(store.forget(3, 1).unwrap() > 0);
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  let fresh = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 21), b"fresh-other"));
  let replaced = r13_measure_pages(&mut store, |s| r12_land_payload(s, (2, 20), b"new-payload"));
  (fresh, replaced)
}

/// A-946 R13 STATE BLOCKER 3 (`shared_payloads` precision across `retry` and `retired-share`):
/// Do: measure cache-disabled `pages_read` across `n = 64, 256, 1024` files for (a) same-sequence
/// payload-only retry before replacement, (b) same-sequence text-bearing retry before replacement,
/// (c) payload-only duplicate landed and forgotten in repo 3 before replacing repo 2, and
/// (d) forgetting a record with a corrupt sibling section beside an unreferenced duplicate; plus
/// verify soundness when replacement promotes a cross-repo alternate `P` or forgets a corrupt
/// `Texts` section or record header alongside an alternate `P`.
///
/// Expect: all scaling modes read O(1) excess pages (`large_excess <= 2 * small_excess.max(1)`),
/// and all soundness scenarios heal `T` and `I` to their surviving live-`P` keepers.
#[test]
fn r13_state_b3_retry_and_retired_share_stay_constant_pages_and_preserve_soundness() {
  for (name, mode) in [
    ("retry-payload", R13B3Mode::RetryPayloadOnly),
    ("retry-texts", R13B3Mode::RetryWithTexts),
    ("retired-share", R13B3Mode::RetiredShare),
  ] {
    let small = measure_r13_b3_pages(&format!("r13-b3-{name}-64"), 64, mode);
    let _ = measure_r13_b3_pages(&format!("r13-b3-{name}-256"), 256, mode);
    let large = measure_r13_b3_pages(&format!("r13-b3-{name}-1024"), 1024, mode);
    let small_excess = small.1.saturating_sub(small.0);
    let large_excess = large.1.saturating_sub(large.0);
    assert!(
      large_excess <= 2 * small_excess.max(1),
      "{name} scaled with repo size: small={small:?} large={large:?}"
    );
  }
  let corrupt_small = measure_r13_b3_corrupt_sibling_duplicate_pages("r13-b3-corrupt-dup-64", 64);
  let corrupt_large =
    measure_r13_b3_corrupt_sibling_duplicate_pages("r13-b3-corrupt-dup-1024", 1024);
  let corrupt_small_excess = corrupt_small.1.saturating_sub(corrupt_small.0);
  let corrupt_large_excess = corrupt_large.1.saturating_sub(corrupt_large.0);
  assert!(
    corrupt_large_excess <= 2 * corrupt_small_excess.max(1),
    "corrupt sibling duplicate polluted shared_payloads: small={corrupt_small:?} large={corrupt_large:?}"
  );
  assert_r13_b3_promoted_cross_repo_alternate_heals();
  assert_r13_b3_corrupt_record_with_alternate_payload_heals(false);
  assert_r13_b3_corrupt_record_with_alternate_payload_heals(true);
}

/// Lands `count` one-section changesets in a fresh store under `label`, checkpoints, reopens it,
/// and returns the engine pages the reopen read and the pages a following [`Store::scrub`] read.
fn open_and_scrub_pages(label: &str, count: u64) -> (u64, u64) {
  let dir = ScratchDir::new(label);
  {
    let mut store = open_store(dir.path());
    for sequence in 1..=count {
      let _ = land_for(&mut store, Tool::Git, 1, sequence, &sequence.to_le_bytes());
    }
    store.checkpoint().unwrap();
  }
  let mut reopened = open_store(dir.path());
  let open_pages = reopened.rows_mut().stats().2.pages_read;
  reopened.scrub().unwrap();
  let scrub_pages = reopened.rows_mut().stats().2.pages_read - open_pages;
  (open_pages, scrub_pages)
}

/// Rev 21 (A-946 O(1) `Store::open`): Do: land and checkpoint 256 and then 4096 one-section
/// changesets in two stores, reopen each, and read the engine's page-read counter for the reopen
/// and for an explicit [`Store::scrub`] after it.
///
/// Expect: the reopen makes only its fixed point lookups (`S`, `G`, `A`, the sparse `D` and `W`
/// tables, the `[P]`/`[B]` markers), each costing one page per engine tree level, so its pages
/// grow with the tree's depth, O(log N), while a scrub's grow with the rows it walks: reopening
/// 4096 changesets reads fewer pages than one scrub walk over 256.
/// Measured 2026-12-05 (M5 Max, debug): reopen 10 and 16 pages, scrub 54 and 800 pages.
#[test]
fn store_open_reads_tree_depth_pages_as_changesets_grow() {
  let (open_small, scrub_small) = open_and_scrub_pages("o1-open-256", 256);
  let (open_large, scrub_large) = open_and_scrub_pages("o1-open-4096", 4096);
  assert!(
    open_large < scrub_small,
    "Store::open walked rows: reopening 4096 changesets read {open_large} pages, a 256-row scrub {scrub_small}"
  );
  assert!(
    scrub_large > scrub_small,
    "the scrub walk must read more pages over 16x the rows ({scrub_small} -> {scrub_large})"
  );
  assert!(
    open_large.saturating_sub(open_small) < scrub_large.saturating_sub(scrub_small),
    "Store::open's reads grew like a walk: open {open_small} -> {open_large}, scrub {scrub_small} -> {scrub_large}"
  );
}

/// Lands, as `repository`'s changeset `sequence`, one `Texts` section whose single entry reads
/// `payload` from wherever it already landed: a changeset that does not carry the bytes it names.
fn land_text_referencing(store: &mut Store, repository: u128, sequence: u64, payload: &[u8]) {
  let identity = *blake3::hash(payload).as_bytes();
  let manifest = texts::encode(&[TextEntry {
    path: format!("ref-{repository}-{sequence}.txt").into_bytes(),
    tool_id: vec![0x5Cu8; 20],
    text: identity,
    len: to_u64(payload.len()),
    base: None,
    form: texts::Form::Raw,
    place: Place {
      payload: identity,
      offset: 0,
      len: to_u64(payload.len()),
    },
  }]);
  store
    .land(
      Header {
        tool: Tool::Mercurial,
        repository,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: store.grant().id,
        work: sequence,
        time_ns: sequence,
        sections: 1,
      },
      &[(SectionKind::Texts, Contents::Bytes(&manifest))],
      &Staging::new(0),
    )
    .unwrap();
}

/// Every key of the table `tag` in `store`'s rows, in key order, read a page at a time.
fn table_keys(store: &mut Store, tag: u8) -> Vec<Vec<u8>> {
  let end = [tag.saturating_add(1)];
  let mut from = vec![tag];
  let mut keys = Vec::new();
  loop {
    let ((page, next), more) = store
      .scan_rows((&from, Some(&end), 64), |rows, next| {
        (
          rows.iter().map(|(key, _)| key.to_vec()).collect::<Vec<_>>(),
          next.to_vec(),
        )
      })
      .unwrap();
    keys.extend(page);
    if !more {
      return keys;
    }
    from = next;
  }
}

/// Rev 21 (A-946 sparse `D`/`W` rows, the oracle for what `Store::open` now loads instead of
/// walking): Do: land payloads `x` and `y` with their texts in repository 1, land texts in
/// repositories 1 and 2 that read `x` and `y` from changesets that do not carry them, replace one
/// and forget one, then read the `D` and `W` tables live, after a plain reopen, and after a reopen
/// whose lost `[P]`/`[B]` markers force the cold rebuild to re-derive both tables from scratch.
///
/// Expect: the live `D` rows are non-empty and survive the reopen byte for byte, every share the
/// cold rebuild derives is among them (a persisted share is never missing), the `W` rows agree
/// across all three, and `Store::scrub` accepts the rebuilt store.
#[test]
fn persisted_shared_and_watch_rows_match_reopen_and_cold_rebuild() {
  let dir = ScratchDir::new("rev21-dw-oracle");
  let (x, y) = (
    b"the shared x payload".as_slice(),
    b"the shared y payload".as_slice(),
  );
  let (live_d, live_w) = {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, x, None, x);
    r7_land_text_rev(&mut store, 2, y, None, y);
    land_text_referencing(&mut store, 2, 1, x);
    land_text_referencing(&mut store, 2, 2, y);
    land_text_referencing(&mut store, 1, 3, x);
    land_text_referencing(&mut store, 2, 1, y);
    assert!(store.forget(2, 2).unwrap() > 0);
    store.checkpoint().unwrap();
    (
      table_keys(&mut store, super::SHARED_PAYLOADS),
      table_keys(&mut store, super::UNHEALTHY_WATCHES),
    )
  };
  assert!(
    !live_d.is_empty(),
    "the history must persist at least one shared payload"
  );
  {
    let mut reopened = open_store(dir.path());
    assert_eq!(table_keys(&mut reopened, super::SHARED_PAYLOADS), live_d);
    assert_eq!(table_keys(&mut reopened, super::UNHEALTHY_WATCHES), live_w);
  }
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.delete(&[super::CONTENTS]).unwrap();
    db.delete(&[super::BLOCK_DIGESTS]).unwrap();
  });
  let mut rebuilt = open_store(dir.path());
  let rebuilt_d = table_keys(&mut rebuilt, super::SHARED_PAYLOADS);
  assert!(
    rebuilt_d.iter().all(|key| live_d.contains(key)),
    "the cold rebuild derived a share the live store never persisted: rebuilt={rebuilt_d:?} live={live_d:?}"
  );
  assert_eq!(table_keys(&mut rebuilt, super::UNHEALTHY_WATCHES), live_w);
  rebuilt.scrub().unwrap();
}

/// Rev 21 (A-946 `A` anchor at every checkpoint): Do: land record 1, commit record 2 through
/// `Store::begin` and have `Store::applied` refuse it (its identity forged), checkpoint at the
/// log's end, reopen, land record 3, and reopen again.
///
/// Expect: both reopens succeed, since the anchor names the frame ending at the checkpoint whether
/// or not its rows were applied: record 1 is served, then records 1 and 3, and the scrub is clean.
#[test]
fn checkpoint_after_an_unapplied_commit_reopens() {
  let dir = ScratchDir::new("rev21-unapplied-checkpoint");
  {
    let mut store = open_store(dir.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
    let mut app = store
      .begin(Header {
        tool: Tool::Git,
        repository: 1,
        sequence: 2,
        judged_over: 1,
        grant: store.grant().id,
        work: 2,
        time_ns: 2,
        sections: 1,
      })
      .unwrap();
    app.section(SectionKind::Payload, 8).unwrap();
    app.piece(b"payload2").unwrap();
    let mut forged = app.commit().unwrap();
    forged.identity[0] ^= 0x01;
    assert!(store.applied(&forged).is_err());
    store.checkpoint().unwrap();
  }
  let mut reopened = open_store(dir.path());
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 1);
  let _ = land_for(&mut reopened, Tool::Git, 1, 3, b"after-reopen");
  drop(reopened);
  let mut again = open_store(dir.path());
  assert_eq!(again.changesets(1, 0, 10).unwrap().len(), 2);
  again.scrub().unwrap();
}

/// Lands repository 1's changeset `sequence` with one `Texts` entry for `whole` at `file.txt`
/// under tool id `[1; 20]`, read from `payload`, carrying the payload's bytes when `with_payload`.
fn r16_try_land_text(
  store: &mut Store,
  sequence: u64,
  (whole, payload): (&[u8], &[u8]),
  with_payload: bool,
) -> Result<crate::log::Located, StoreError> {
  let manifest = texts::encode(&[TextEntry {
    path: b"file.txt".to_vec(),
    tool_id: vec![1; 20],
    text: *blake3::hash(whole).as_bytes(),
    len: to_u64(whole.len()),
    base: None,
    form: texts::Form::Raw,
    place: Place {
      payload: *blake3::hash(payload).as_bytes(),
      offset: 0,
      len: to_u64(payload.len()),
    },
  }]);
  let mut sections = Vec::new();
  if with_payload {
    sections.push((SectionKind::Payload, Contents::Bytes(payload)));
  }
  sections.push((SectionKind::Texts, Contents::Bytes(&manifest)));
  let header = Header {
    tool: Tool::Mercurial,
    repository: 1,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: store.grant().id,
    work: sequence,
    time_ns: sequence,
    sections: u16::try_from(sections.len()).map_err(|_| StoreError::BadRow)?,
  };
  store.land(header, &sections, &Staging::new(0))
}

/// Overwrites every row of table `tag` in `dir`'s rows with `junk` (sparing a bare table marker),
/// returning how many it hit.
fn r16_damage_table(dir: &Path, tag: u8, junk: &[u8]) -> usize {
  let mut hit = 0;
  edit_dir_rows_with_applied(dir, None, |db, _| {
    let mut found = mantle_engine::rows::Rows::new();
    db.scan(&[tag], Some(&[tag + 1]), 64, &mut found, &mut Vec::new())
      .unwrap();
    let keys: Vec<Vec<u8>> = found
      .iter()
      .map(|(key, _)| key.to_vec())
      .filter(|key| key.len() > 1)
      .collect();
    hit = keys.len();
    for key in keys {
      db.put(&key, junk).unwrap();
    }
  });
  hit
}

/// A-946 R16 B1 (`probe_a1`..`probe_a3`): Do: land a text with its payload, damage at rest its
/// `T` row, its `I` row, or its payload's `P` row, then land changeset 2 whose `Texts` entry
/// overwrites the same `T` and `I` rows (or, for `P`, only reads the payload from changeset 1).
///
/// Expect: each landing refuses `BadRow` before its trailer: the log's end does not move, and a
/// reopen without a checkpoint still lists only changeset 1.
#[test]
fn r16_landing_refuses_a_damaged_text_tool_or_payload_row_before_its_trailer() {
  let payload = b"the r16 landing payload bytes";
  for (label, tag, with_payload) in [("t", b'T', true), ("i", b'I', true), ("p", b'P', false)] {
    let dir = ScratchDir::new(&format!("r16-b1-{label}"));
    {
      let mut store = open_store(dir.path());
      r16_try_land_text(&mut store, 1, (payload, payload), true).unwrap();
      store.checkpoint().unwrap();
    }
    assert!(r16_damage_table(dir.path(), tag, b"not a row of this table") > 0);
    let mut store = open_store(dir.path());
    let end = store.log().end();
    let landed = r16_try_land_text(&mut store, 2, (payload, payload), with_payload);
    assert!(
      matches!(landed, Err(StoreError::BadRow)),
      "case {label}: {landed:?}"
    );
    assert_eq!(
      store.log().end(),
      end,
      "case {label}: the refused landing committed"
    );
    drop(store);
    let mut reopened = open_store(dir.path());
    assert_eq!(
      reopened.changesets(1, 0, 10).unwrap().len(),
      1,
      "case {label}"
    );
  }
}

/// A-946 R16 B6 (reviewer a946-r16-claude red-check, ported): Do: land a text, damage every `T`
/// row at rest, reopen, and forget the changeset.
///
/// Expect: the forget refuses and changes no `P`, `B`, or `C` row, before or after a reopen.
#[test]
fn reviewer_refused_forget_on_tampered_text_row_mutates_nothing() {
  let dir = ScratchDir::new("reviewer-half-forget");
  let payload = b"the half forget payload bytes";
  {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, payload, None, payload);
    store.checkpoint().unwrap();
  }
  assert!(r16_damage_table(dir.path(), b'T', b"not a text row") > 0);
  let mut store = open_store(dir.path());
  let tables = [super::CONTENTS, super::BLOCK_DIGESTS, super::CHANGESETS];
  let before: Vec<_> = tables
    .iter()
    .map(|&tag| table_keys(&mut store, tag))
    .collect();
  assert!(matches!(store.forget(1, 1), Err(StoreError::BadRow)));
  let after: Vec<_> = tables
    .iter()
    .map(|&tag| table_keys(&mut store, tag))
    .collect();
  assert_eq!(
    after, before,
    "the refused forget changed rows before refusing"
  );
  store.checkpoint().unwrap();
  drop(store);
  let mut reopened = open_store(dir.path());
  let reopened_rows: Vec<_> = tables
    .iter()
    .map(|&tag| table_keys(&mut reopened, tag))
    .collect();
  assert_eq!(reopened_rows, before);
  assert_eq!(reopened.changesets(1, 0, 10).unwrap().len(), 1);
}

/// A-946 R16 B6 (reviewer a946-r16-claude red-check, ported): Do: land a text, damage every `T`
/// row at rest, reopen, and land a replacement for the same changeset.
///
/// Expect: the replacement refuses `BadRow` before its trailer: the log's end and every `P` row
/// stay as they were, never a committed record whose rows were half retired.
#[test]
fn reviewer_land_over_tampered_text_row_is_all_or_nothing() {
  let dir = ScratchDir::new("reviewer-half-replace");
  let payload = b"the half replace payload bytes";
  {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, payload, None, payload);
    store.checkpoint().unwrap();
  }
  assert!(r16_damage_table(dir.path(), b'T', b"not a text row") > 0);
  let mut store = open_store(dir.path());
  let p_before = table_keys(&mut store, super::CONTENTS);
  let end = store.log().end();
  let replaced = store.land(
    Header {
      tool: Tool::Mercurial,
      repository: 1,
      sequence: 1,
      judged_over: 0,
      grant: store.grant().id,
      work: 9,
      time_ns: 9,
      sections: 2,
    },
    &[
      (
        SectionKind::Payload,
        Contents::Bytes(b"a replacement payload body"),
      ),
      (SectionKind::Texts, Contents::Bytes(&texts::encode(&[]))),
    ],
    &Staging::new(0),
  );
  assert!(matches!(replaced, Err(StoreError::BadRow)), "{replaced:?}");
  assert_eq!(store.log().end(), end);
  assert_eq!(table_keys(&mut store, super::CONTENTS), p_before);
}

/// A-946 R16 B2 (`probe_c1`..`probe_c3`): Do: land identical bytes as repository 1's and 2's
/// changeset 1 (a primary place and one alternate), damage the alternate at rest (bytes in its
/// value, or a 42-byte key in its place), then forget repository 1's or 2's changeset.
///
/// Expect: every forget refuses `BadRow` and leaves the `P` rows as they were.
#[test]
fn r16_forget_refuses_a_malformed_alternate_place() {
  let shared = b"identical shared payload bytes";
  let id = *blake3::hash(shared).as_bytes();
  for (label, forget, widen) in [
    ("value-1", 1, false),
    ("value-2", 2, false),
    ("key-1", 1, true),
  ] {
    let dir = ScratchDir::new(&format!("r16-b2-{label}"));
    let alternate = {
      let mut store = open_store(dir.path());
      let _ = land_for(&mut store, Tool::Git, 1, 1, shared);
      let _ = land_for(&mut store, Tool::Git, 2, 1, shared);
      let row = store.changesets(2, 1, 1).unwrap()[0];
      let offset = store
        .sections(&row)
        .unwrap()
        .iter()
        .find(|section| section.kind == SectionKind::Payload)
        .unwrap()
        .offset;
      store.checkpoint().unwrap();
      [&super::content_key(&id)[..], &offset.to_be_bytes()].concat()
    };
    edit_dir_rows_with_applied(dir.path(), None, |db, _| {
      if widen {
        db.delete(&alternate).unwrap();
        db.put(&[&alternate[..], &[0xFF]].concat(), &[]).unwrap();
      } else {
        db.put(&alternate, b"bytes in an alternate").unwrap();
      }
    });
    let mut store = open_store(dir.path());
    let p_before = table_keys(&mut store, super::CONTENTS);
    let forgot = store.forget(forget, 1);
    assert!(
      matches!(forgot, Err(StoreError::BadRow)),
      "case {label}: {forgot:?}"
    );
    assert_eq!(
      table_keys(&mut store, super::CONTENTS),
      p_before,
      "case {label}"
    );
  }
}

/// A-946 R16 B3 (`probe_b`): Do: land a payload, checkpoint, then delete the `[P]` marker and
/// write bytes into the `[B]` marker.
///
/// Expect: reopening refuses `BadRow` (both markers are read before either decides) and neither
/// store file changes.
#[test]
fn r16_open_refuses_a_damaged_block_marker_when_the_contents_marker_is_missing() {
  let dir = ScratchDir::new("r16-b3-markers");
  {
    let mut store = open_store(dir.path());
    let _ = land_for(&mut store, Tool::Git, 1, 1, b"hello-world");
    store.checkpoint().unwrap();
  }
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.delete(&[super::CONTENTS]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], b"bytes in a marker")
      .unwrap();
  });
  let before = snapshot_dir(dir.path());
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir.path()).unwrap(),
    issued_ns: 0,
  };
  let opened = Store::open(
    StoreRoot::open(dir.path(), &grant).unwrap(),
    Sizing {
      memory: 8 << 20,
      disk: 1 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    },
  );
  assert!(matches!(opened, Err(StoreError::BadRow)));
  assert_eq!(snapshot_dir(dir.path()), before);
}

/// Commits repository 1's changeset `sequence` through `Store::begin` without applying its rows.
fn r16_commit_unapplied(store: &mut Store, sequence: u64) -> crate::log::Located {
  let mut app = store
    .begin(Header {
      tool: Tool::Git,
      repository: 1,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: store.grant().id,
      work: sequence,
      time_ns: sequence,
      sections: 1,
    })
    .unwrap();
  app.section(SectionKind::Payload, 8).unwrap();
  app.piece(b"payload2").unwrap();
  app.commit().unwrap()
}

/// A-946 R16 B4 (`probe_d`, reviewer a946-r16-claude S1..S3): Do: commit a changeset through
/// `Store::begin` without applying it, over a landed store (S1), after a refused `Store::applied`
/// (S2), and as a fresh store's first record with no anchor yet (S3), scrubbing before and after a
/// checkpoint.
///
/// Expect: every scrub is clean, its verdict never depending on whether a checkpoint ran; a
/// damaged tail frame is still refused.
#[test]
fn r16_scrub_accepts_a_committed_tail_whose_rows_are_not_applied() {
  for (label, landed, forge) in [
    ("s1", true, false),
    ("s2", true, true),
    ("s3", false, false),
  ] {
    let dir = ScratchDir::new(&format!("r16-b4-{label}"));
    let mut store = open_store(dir.path());
    if landed {
      let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
    }
    let mut tail = r16_commit_unapplied(&mut store, 2);
    if forge {
      tail.identity[0] ^= 0x01;
      assert!(store.applied(&tail).is_err());
    }
    store
      .scrub()
      .unwrap_or_else(|error| panic!("case {label}: {error:?}"));
    store.checkpoint().unwrap();
    store
      .scrub()
      .unwrap_or_else(|error| panic!("case {label}: {error:?}"));
  }
  let dir = ScratchDir::new("r16-b4-tampered-anchor");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
  let _ = r16_commit_unapplied(&mut store, 2);
  store.rows_mut().put(b"A", &[0; 16]).unwrap();
  assert!(store.scrub().is_err());
}

/// Lands repository 1's delta chain of `links` texts on one payload, each based on the one before,
/// drops the `[P]`/`[B]` markers, and returns the engine pages a cold-rebuild reopen read.
fn r16_cold_rebuild_lookups(label: &str, links: u64) -> u64 {
  let dir = ScratchDir::new(label);
  let chunk = b"delta-chain-payload-bytes";
  let payload = *blake3::hash(chunk).as_bytes();
  let mut base = None;
  let entries: Vec<TextEntry> = (0..links)
    .map(|link| {
      let text = *blake3::hash(&link.to_le_bytes()).as_bytes();
      let entry = TextEntry {
        path: b"chain.txt".to_vec(),
        tool_id: Vec::new(),
        text,
        len: to_u64(chunk.len()),
        base,
        form: texts::Form::Raw,
        place: Place {
          payload,
          offset: 0,
          len: to_u64(chunk.len()),
        },
      };
      base = Some(text);
      entry
    })
    .collect();
  {
    let mut store = open_store(dir.path());
    let manifest = texts::encode(&entries);
    store
      .land(
        Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 1,
          judged_over: 0,
          grant: store.grant().id,
          work: 1,
          time_ns: 1,
          sections: 2,
        },
        &[
          (SectionKind::Payload, Contents::Bytes(chunk)),
          (SectionKind::Texts, Contents::Bytes(&manifest)),
        ],
        &Staging::new(0),
      )
      .unwrap();
    store.checkpoint().unwrap();
  }
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.delete(&[super::CONTENTS]).unwrap();
    db.delete(&[super::BLOCK_DIGESTS]).unwrap();
  });
  let mut rebuilt = open_store(dir.path());
  let pages = rebuilt.rows_mut().stats().2.pages_read;
  rebuilt.scrub().unwrap();
  pages
}

/// A-946 R16 B5 (`probe_e2`): Do: cold-rebuild (lost `[P]`/`[B]` markers) a healthy linear delta
/// chain of 64 and of 512 texts, counting the engine pages each reopen reads (each point lookup
/// reads its tree path, as [`store_open_reads_tree_depth_pages_as_changesets_grow`] measures).
///
/// Expect: the pages grow about linearly with the chain (at most twice the 8x growth in links),
/// where walking every chain to its root from each text grew them quadratically (64x).
#[test]
fn r16_cold_rebuild_walks_a_delta_chain_in_linear_lookups() {
  let short = r16_cold_rebuild_lookups("r16-b5-chain-64", 64);
  let long = r16_cold_rebuild_lookups("r16-b5-chain-512", 512);
  assert!(
    short > 0,
    "the cold rebuild read no pages: the count is vacuous"
  );
  assert!(
    long <= short * 16,
    "cold rebuild page reads grew super-linearly: 64 links {short}, 512 links {long}"
  );
}

/// A-946 R16 B5 (`probe_e1`): Do: land a fresh unique text whose base names a text that never
/// landed, then read the `W` rows live, after a plain reopen, and after a cold rebuild.
///
/// Expect: the `W` rows are non-empty and identical in all three, and the rebuilt store scrubs.
#[test]
fn r16_watch_rows_for_a_fresh_unhealthy_text_match_reopen_and_cold_rebuild() {
  let dir = ScratchDir::new("r16-b5-watch-parity");
  let payload = b"delta-on-missing-base";
  let live_w = {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, payload, Some([0xAA; 32]), payload);
    store.checkpoint().unwrap();
    table_keys(&mut store, super::UNHEALTHY_WATCHES)
  };
  assert!(
    !live_w.is_empty(),
    "a text on a missing base must be watched"
  );
  {
    let mut reopened = open_store(dir.path());
    assert_eq!(table_keys(&mut reopened, super::UNHEALTHY_WATCHES), live_w);
  }
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.delete(&[super::CONTENTS]).unwrap();
    db.delete(&[super::BLOCK_DIGESTS]).unwrap();
  });
  let mut rebuilt = open_store(dir.path());
  assert_eq!(table_keys(&mut rebuilt, super::UNHEALTHY_WATCHES), live_w);
  rebuilt.scrub().unwrap();
}

/// Every `(key, value)` row of table `tag`, in key order.
fn table_rows(store: &mut Store, tag: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
  let end = [tag.saturating_add(1)];
  let mut from = vec![tag];
  let mut found = Vec::new();
  loop {
    let ((page, next), more) = store
      .scan_rows((&from, Some(&end), 64), |rows, next| {
        (
          rows
            .iter()
            .map(|(key, value)| (key.to_vec(), value.to_vec()))
            .collect::<Vec<_>>(),
          next.to_vec(),
        )
      })
      .unwrap();
    found.extend(page);
    if !more {
      return found;
    }
    from = next;
  }
}

/// Sets the engine's metadata limit to zero and puts filler rows outside every store table until
/// the engine refuses one: its memtable is then full, so it refuses every later put (and still
/// takes deletes) until the limit is lifted.
fn r17b_fill_until_puts_refused(store: &mut Store) {
  store.rows.set_metadata_limit(Some(0));
  let filler = [0u8; 64];
  for count in 0..(1u64 << 20) {
    let mut key = vec![b'z'];
    key.extend_from_slice(&count.to_be_bytes());
    match store.rows.put(&key, &filler) {
      Ok(()) => {}
      Err(mantle_engine::error::Error::LimitExceeded { .. }) => return,
      Err(other) => panic!("filler put {count}: {other:?}"),
    }
  }
  panic!("the engine never refused a put under a zero metadata limit");
}

/// A-946 R17b item 1 (`W` rows before memory): Do: fill the engine's memtable under a zero metadata
/// limit, so it refuses every put, and merge three dead-`I` watch payloads for repository 9 through
/// the store's index state; then lift the limit and merge them again.
///
/// Expect: the refused merge returns the engine's `LimitExceeded`, memory still reports repository
/// 9 healthy and every payload unwatched, and the `W` rows are those before; once the limit is
/// lifted the same merge lands in both, memory watching exactly the payloads whose rows it wrote.
#[test]
fn r17b_a_refused_watch_row_write_leaves_memory_matching_rows() {
  let dir = ScratchDir::new("r17b-watch-refused");
  let mut store = open_store(dir.path());
  let payloads: std::collections::HashSet<[u8; 32]> =
    [[0x51; 32], [0x52; 32], [0x53; 32]].into_iter().collect();
  let rows_before = table_keys(&mut store, super::UNHEALTHY_WATCHES);
  r17b_fill_until_puts_refused(&mut store);
  let refused = store
    .index_state
    .merge_repo_tools(&mut store.rows, 9, payloads.clone());
  assert!(
    matches!(
      refused,
      Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded { .. }
      ))
    ),
    "{refused:?}"
  );
  assert_eq!(store.index_state.watches().refresh_scope(9), None);
  assert!(
    payloads
      .iter()
      .all(|id| !store.index_state.watches().is_payload_watched(id))
  );
  store.rows.set_metadata_limit(None);
  assert_eq!(
    table_keys(&mut store, super::UNHEALTHY_WATCHES),
    rows_before
  );
  store
    .index_state
    .merge_repo_tools(&mut store.rows, 9, payloads.clone())
    .unwrap();
  assert_eq!(
    store.index_state.watches().refresh_scope(9),
    Some(texts::RepoHealScope {
      texts: false,
      tools: true,
    })
  );
  assert!(
    payloads
      .iter()
      .all(|id| store.index_state.watches().is_payload_watched(id))
  );
  let mut expected = rows_before;
  expected.extend(
    payloads
      .iter()
      .map(|id| super::watch_key(9, texts::WATCH_AXIS_TOOL_PAYLOAD, id).to_vec()),
  );
  expected.sort();
  assert_eq!(table_keys(&mut store, super::UNHEALTHY_WATCHES), expected);
}

/// A-946 R17b item 2 (`Store::applied` checks before it writes): Do: land a text, damage every `T`
/// row at rest, reopen, commit a replacement for the same changeset through `Store::begin` (whose
/// commit reads no rows), and apply it with `Store::applied`.
///
/// Expect: `Store::applied` refuses `BadRow` with no `P`, `B`, or `C` row changed (key or value):
/// the replaced changeset's rows are checked before the replacement's first row is written.
#[test]
fn r17b_applied_refuses_a_damaged_replaced_text_row_before_any_row_changes() {
  let dir = ScratchDir::new("r17b-applied-replace");
  let payload = b"the applied replace payload bytes";
  {
    let mut store = open_store(dir.path());
    r7_land_text_rev(&mut store, 1, payload, None, payload);
    store.checkpoint().unwrap();
  }
  assert!(r16_damage_table(dir.path(), b'T', b"not a text row") > 0);
  let mut store = open_store(dir.path());
  let tables = [super::CONTENTS, super::BLOCK_DIGESTS, super::CHANGESETS];
  let before: Vec<_> = tables
    .iter()
    .map(|&tag| table_rows(&mut store, tag))
    .collect();
  let body = b"a replacement payload body";
  let manifest = texts::encode(&[]);
  let mut app = store
    .begin(Header {
      tool: Tool::Mercurial,
      repository: 1,
      sequence: 1,
      judged_over: 0,
      grant: store.grant().id,
      work: 9,
      time_ns: 9,
      sections: 2,
    })
    .unwrap();
  app
    .section(SectionKind::Payload, to_u64(body.len()))
    .unwrap();
  app.piece(body).unwrap();
  app
    .section(SectionKind::Texts, to_u64(manifest.len()))
    .unwrap();
  app.piece(&manifest).unwrap();
  let located = app.commit().unwrap();
  let applied = store.applied(&located);
  assert!(matches!(applied, Err(StoreError::BadRow)), "{applied:?}");
  let after: Vec<_> = tables
    .iter()
    .map(|&tag| table_rows(&mut store, tag))
    .collect();
  assert_eq!(
    after, before,
    "the refused apply changed rows before refusing"
  );
}

/// A-946 R17b item 3 (strict unapplied tail): Do: over a landed store, commit changesets 2 to 5
/// through `Store::begin` without applying them and scrub; then overwrite the last one's `SLCC`
/// trailer with `0xFF` bytes in place and scrub again.
///
/// Expect: the healthy unapplied tail scrubs clean, and the damaged one refuses
/// `LogError::Corrupt` (the checkpoint-boundary proof's damaged-trailer fallback accepted it).
#[test]
fn r17b_scrub_refuses_an_unapplied_tail_whose_trailer_is_overwritten() {
  let dir = ScratchDir::new("r17b-scrub-tail");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
  for sequence in 2..=5 {
    let _ = r16_commit_unapplied(&mut store, sequence);
  }
  store.scrub().unwrap();
  let trailer_at = store.log().end() - to_u64(TRAILER_BYTES);
  store
    .log()
    .file()
    .write_all_at(&[0xFF; TRAILER_BYTES], trailer_at)
    .unwrap();
  let refused = store.scrub();
  assert!(
    matches!(refused, Err(StoreError::Log(LogError::Corrupt(_)))),
    "{refused:?}"
  );
}

/// A raw text entry of repository 1's `file.txt` placed over all of `payload`.
fn r18_entry(tool_id: &[u8], text: [u8; 32], base: Option<[u8; 32]>, payload: &[u8]) -> TextEntry {
  r9_text_entry(
    b"file.txt",
    tool_id,
    text,
    to_u64(payload.len()),
    base,
    Place {
      payload: *blake3::hash(payload).as_bytes(),
      offset: 0,
      len: to_u64(payload.len()),
    },
  )
}

/// Lands `payload` and a `Texts` section of `entries` as repository 1's changeset `sequence`.
fn r18_land_texts(
  store: &mut Store,
  sequence: u64,
  payload: &[u8],
  entries: &[TextEntry],
) -> Result<crate::log::Located, StoreError> {
  r18_land_in(store, (1, sequence), Some(payload), entries)
}

/// Lands `payload` (when given) and a `Texts` section of `entries` as `(repository, sequence)`.
fn r18_land_in(
  store: &mut Store,
  (repository, sequence): (u128, u64),
  payload: Option<&[u8]>,
  entries: &[TextEntry],
) -> Result<crate::log::Located, StoreError> {
  let manifest = texts::encode(entries);
  let mut sections = Vec::new();
  if let Some(payload) = payload {
    sections.push((SectionKind::Payload, Contents::Bytes(payload)));
  }
  sections.push((SectionKind::Texts, Contents::Bytes(&manifest)));
  store.land(
    Header {
      tool: Tool::Mercurial,
      repository,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: store.grant().id,
      work: sequence,
      time_ns: sequence,
      sections: u16::try_from(sections.len()).map_err(|_| StoreError::BadRow)?,
    },
    &sections,
    &Staging::new(0),
  )
}

/// Every `P`, `C`, `T`, `K`, `H`, and `I` row, keys and values, table by table.
fn r18_index_rows(store: &mut Store) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
  [super::CONTENTS, super::CHANGESETS, b'T', b'K', b'H', b'I']
    .iter()
    .map(|&tag| table_rows(store, tag))
    .collect()
}

/// The key of repository `repository`'s keeper row of `text` at `(sequence, 0)`.
fn r18_keeper_key(repository: u128, text: &[u8; 32], sequence: u64) -> Vec<u8> {
  let mut key = vec![b'K'];
  key.extend_from_slice(&repository.to_be_bytes());
  key.extend_from_slice(text);
  key.extend_from_slice(&sequence.to_be_bytes());
  key.extend_from_slice(&0u32.to_be_bytes());
  key
}

/// The key of repository `repository`'s text row of `text`.
fn r18_text_key(repository: u128, text: &[u8; 32]) -> Vec<u8> {
  let mut key = vec![b'T'];
  key.extend_from_slice(&repository.to_be_bytes());
  key.extend_from_slice(text);
  key
}

/// Puts `value` under `key` at rest.
fn r18_put_row(dir: &Path, key: &[u8], value: &[u8]) {
  edit_dir_rows_with_applied(dir, None, |db, _| db.put(key, value).unwrap());
}

/// Overwrites the `P` row of `payload` at rest with `value`.
fn r18_put_payload_row(dir: &Path, payload: &[u8], value: &[u8]) {
  edit_dir_rows_with_applied(dir, None, |db, _| {
    db.put(&super::content_key(blake3::hash(payload).as_bytes()), value)
      .unwrap();
  });
}

/// The engine pages one delta landing reads, caches off, on top of a healthy chain of `links`
/// sequential one-delta landings that was checkpointed and reopened.
fn r18_delta_landing_pages(label: &str, links: u64) -> u64 {
  let dir = ScratchDir::new(label);
  let payload = b"r18 chain delta bytes";
  let text_of = |link: u64| *blake3::hash(&link.to_le_bytes()).as_bytes();
  {
    let mut store = open_store(dir.path());
    for link in 1..=links {
      let base = link.checked_sub(1).filter(|&prior| prior > 0).map(text_of);
      r18_land_texts(
        &mut store,
        link,
        payload,
        &[r18_entry(b"", text_of(link), base, payload)],
      )
      .unwrap();
    }
    store.checkpoint().unwrap();
  }
  let mut store = open_store(dir.path());
  store.rows_mut().set_cache(0);
  store.rows_mut().set_record_cache(0);
  store.rows_mut().flush().unwrap();
  let before = store.rows_mut().stats().2.pages_read;
  let next = links + 1;
  r18_land_texts(
    &mut store,
    next,
    payload,
    &[r18_entry(b"", text_of(next), Some(text_of(links)), payload)],
  )
  .unwrap();
  store.rows_mut().stats().2.pages_read.saturating_sub(before)
}

/// A-946 R18 B1 (`p1`: sequential deltas walked their whole chain): Do: build healthy chains of 32
/// and of 256 sequential one-delta landings, checkpoint and reopen each with the engine's caches
/// off, and land one more delta on each chain's tip.
///
/// Expect: the delta on the eight-times-longer chain reads no more than twice the pages: the base
/// walk stops at the first row the `W` rows vouch for. Walking to the root read pages in proportion
/// to the chain (replay grew 46.82x over an eight-times-longer chain).
#[test]
fn r18_b1_a_delta_on_a_long_healthy_chain_reads_the_pages_of_a_short_one() {
  let short = r18_delta_landing_pages("r18-b1-chain-32", 32);
  let long = r18_delta_landing_pages("r18-b1-chain-256", 256);
  assert!(
    short > 0,
    "the landing read no pages: the measure is vacuous"
  );
  assert!(long <= short.saturating_mul(2), "short={short} long={long}");
}

/// A-946 R18 B2 (`p2b`: a base's damaged `P` row; `p2c`: an existing `I` row's damaged `P` row):
/// Do: land a text (under a tool id in the second case), checkpoint, overwrite its payload's `P`
/// row at rest with bytes that do not decode, reopen, and land a second payload: as a delta naming
/// the first text as its base, or as the same text under the same tool id.
///
/// Expect: each landing refuses `BadRow` before its trailer is written: `log.end()` and the
/// changesets unchanged, and the store reopens.
#[test]
fn r18_b2_land_refuses_a_damaged_payload_row_its_base_or_tool_row_names() {
  let tool = [0x77u8; 20];
  for (label, tool_id, as_delta) in [
    ("r18-b2-base-p", &b""[..], true),
    ("r18-b2-tool-p", &tool[..], false),
  ] {
    let dir = ScratchDir::new(label);
    let first = b"the first payload of r18 b2";
    let text_a = *blake3::hash(b"r18 b2 text a").as_bytes();
    {
      let mut store = open_store(dir.path());
      r18_land_texts(
        &mut store,
        1,
        first,
        &[r18_entry(tool_id, text_a, None, first)],
      )
      .unwrap();
      store.checkpoint().unwrap();
    }
    r18_put_payload_row(dir.path(), first, b"not a place");
    let mut store = open_store(dir.path());
    let end_before = store.log().end();
    let second = b"the second payload of r18 b2";
    let entry = if as_delta {
      r18_entry(
        tool_id,
        *blake3::hash(b"r18 b2 text b").as_bytes(),
        Some(text_a),
        second,
      )
    } else {
      r18_entry(tool_id, text_a, None, second)
    };
    let landed = r18_land_texts(&mut store, 2, second, &[entry]);
    assert!(
      matches!(landed, Err(StoreError::BadRow)),
      "{label}: {landed:?}"
    );
    assert_eq!(store.log().end(), end_before, "{label}");
    assert_eq!(store.changesets(1, 0, 10).unwrap().len(), 1, "{label}");
    drop(store);
    let _ = open_store(dir.path());
  }
}

/// A-946 R18 B2 (the `Store::applied` leg of `p2b`): Do: land a text, checkpoint, damage its
/// payload's `P` row at rest, reopen, commit through `Store::begin` a delta naming that text as its
/// base, and apply it with `Store::applied`.
///
/// Expect: `Store::applied` refuses `BadRow` with no `P`, `C`, `T`, `K`, or `H` row changed.
#[test]
fn r18_b2_applied_refuses_a_damaged_base_payload_row_before_any_row_changes() {
  let dir = ScratchDir::new("r18-b2-applied-base-p");
  let first = b"the first payload of r18 b2 applied";
  let text_a = *blake3::hash(b"r18 b2 applied text a").as_bytes();
  {
    let mut store = open_store(dir.path());
    r18_land_texts(&mut store, 1, first, &[r18_entry(b"", text_a, None, first)]).unwrap();
    store.checkpoint().unwrap();
  }
  r18_put_payload_row(dir.path(), first, b"not a place");
  let mut store = open_store(dir.path());
  let second = b"the second payload of r18 b2 applied";
  let manifest = texts::encode(&[r18_entry(
    b"",
    *blake3::hash(b"r18 b2 applied text b").as_bytes(),
    Some(text_a),
    second,
  )]);
  let tables = [super::CONTENTS, super::CHANGESETS, b'T', b'K', b'H'];
  let before: Vec<_> = tables
    .iter()
    .map(|&tag| table_rows(&mut store, tag))
    .collect();
  let mut app = store
    .begin(Header {
      tool: Tool::Mercurial,
      repository: 1,
      sequence: 2,
      judged_over: 1,
      grant: store.grant().id,
      work: 2,
      time_ns: 2,
      sections: 2,
    })
    .unwrap();
  app
    .section(SectionKind::Payload, to_u64(second.len()))
    .unwrap();
  app.piece(second).unwrap();
  app
    .section(SectionKind::Texts, to_u64(manifest.len()))
    .unwrap();
  app.piece(&manifest).unwrap();
  let located = app.commit().unwrap();
  let applied = store.applied(&located);
  assert!(matches!(applied, Err(StoreError::BadRow)), "{applied:?}");
  let after: Vec<_> = tables
    .iter()
    .map(|&tag| table_rows(&mut store, tag))
    .collect();
  assert_eq!(
    after, before,
    "the refused apply changed rows before refusing"
  );
}

/// A-946 R18 B4 (`p4`): Do: land a 16-byte payload, checkpoint, and at rest flip bit 29 of its `P`
/// row's length (a place 512 MiB long in a log of a few hundred bytes), or zero its offset (inside
/// the `SLSE` preamble); reopen and forget the changeset, and, for the long place, land a
/// replacement of it instead.
///
/// Expect: each forget and the replacement refuse `BadRow`, the replacement before its trailer is
/// written (`log.end()` unchanged), and the changeset is still there.
#[test]
fn r18_b4_forget_and_replace_refuse_a_payload_row_outside_the_log() {
  let payload = b"tiny-16-byte-pay";
  let long = to_u64(payload.len()) ^ (1 << 29);
  for (label, value, replace) in [
    ("r18-b4-long-forget", [48u64, long], false),
    ("r18-b4-long-replace", [48u64, long], true),
    (
      "r18-b4-preamble-forget",
      [0u64, to_u64(payload.len())],
      false,
    ),
  ] {
    let dir = ScratchDir::new(label);
    let offset = {
      let mut store = open_store(dir.path());
      let located = land_for(&mut store, Tool::Git, 1, 1, payload);
      store.checkpoint().unwrap();
      store
        .log()
        .sections(&located)
        .unwrap()
        .first()
        .unwrap()
        .offset
    };
    let place: Vec<u8> = [if value[0] == 0 { 0 } else { offset }, value[1]]
      .iter()
      .flat_map(|field| field.to_le_bytes())
      .collect();
    r18_put_payload_row(dir.path(), payload, &place);
    let mut store = open_store(dir.path());
    let end_before = store.log().end();
    let refused = if replace {
      store
        .land(
          Header {
            tool: Tool::Git,
            repository: 1,
            sequence: 1,
            judged_over: 0,
            grant: store.grant().id,
            work: 2,
            time_ns: 2,
            sections: 1,
          },
          &[(
            SectionKind::Payload,
            Contents::Bytes(b"a different new payload"),
          )],
          &Staging::new(0),
        )
        .map(|_| 0)
    } else {
      store.forget(1, 1)
    };
    assert!(
      matches!(refused, Err(StoreError::BadRow)),
      "{label}: {refused:?}"
    );
    assert_eq!(store.log().end(), end_before, "{label}");
    assert_eq!(store.changesets(1, 0, 10).unwrap().len(), 1, "{label}");
  }
}

/// A-946 R18 suggestion 1 (`p5` 5A, a damaged middle record of the unapplied tail): Do: over a
/// landed store, commit changesets 2 to 5 through `Store::begin` without applying them, scrub,
/// overwrite changeset 3's whole record with `0xFF` bytes in place, and scrub again.
///
/// Expect: the healthy tail scrubs clean and the damaged one refuses `LogError::Corrupt`; only the
/// last frame was checked before, so a damaged middle record scrubbed clean.
#[test]
fn r18_scrub_refuses_a_damaged_middle_record_of_the_unapplied_tail() {
  let dir = ScratchDir::new("r18-scrub-middle");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
  let unapplied: Vec<_> = (2..=5)
    .map(|sequence| r16_commit_unapplied(&mut store, sequence))
    .collect();
  let middle = unapplied.get(1).unwrap();
  store.scrub().unwrap();
  let junk = vec![0xFF; usize::try_from(middle.len).unwrap()];
  store
    .log()
    .file()
    .write_all_at(&junk, middle.offset)
    .unwrap();
  let refused = store.scrub();
  assert!(
    matches!(refused, Err(StoreError::Log(LogError::Corrupt(_)))),
    "{refused:?}"
  );
}

/// A-946 R18 suggestion 1 (`p5` 5B, a checkpointed boundary no `C` row names): Do: over a landed
/// store, commit changeset 2 through `Store::begin` without applying it, checkpoint, scrub, then
/// overwrite its `SLCC` trailer with `0xFF` bytes in place and scrub again.
///
/// Expect: the checkpointed store scrubs clean and the damaged one refuses `LogError::Corrupt`: a
/// boundary with no `C` row is proved by its own intact frame, with no damaged-trailer fallback.
#[test]
fn r18_scrub_refuses_a_checkpointed_unapplied_record_whose_trailer_is_overwritten() {
  let dir = ScratchDir::new("r18-scrub-checkpointed");
  let mut store = open_store(dir.path());
  let _ = land_for(&mut store, Tool::Git, 1, 1, b"indexed-record");
  let _ = r16_commit_unapplied(&mut store, 2);
  store.checkpoint().unwrap();
  store.scrub().unwrap();
  let trailer_at = store.log().end() - to_u64(TRAILER_BYTES);
  store
    .log()
    .file()
    .write_all_at(&[0xFF; TRAILER_BYTES], trailer_at)
    .unwrap();
  let refused = store.scrub();
  assert!(
    matches!(refused, Err(StoreError::Log(LogError::Corrupt(_)))),
    "{refused:?}"
  );
}

/// Puts rows the width of a `W` row (an empty value) outside every store table under a zero
/// metadata limit: `count` of them, or until the engine refuses one. Returns how many it took.
fn r18_fill_watch_sized(store: &mut Store, count: Option<u64>) -> u64 {
  store.rows.set_metadata_limit(Some(0));
  for taken in 0..(1u64 << 20) {
    if count == Some(taken) {
      return taken;
    }
    let mut key = vec![b'z'];
    key.extend_from_slice(&taken.to_be_bytes());
    key.resize(super::WATCH_KEY_BYTES, 0);
    match store.rows.put(&key, &[]) {
      Ok(()) => {}
      Err(mantle_engine::error::Error::LimitExceeded { .. }) => return taken,
      Err(other) => panic!("filler put {taken}: {other:?}"),
    }
  }
  panic!("the engine never refused a put under a zero metadata limit");
}

/// A-946 R18 suggestion 2 (`commit_watch_delta` takes back what it wrote): Do: learn on one store
/// how many `W`-sized rows a full memtable takes, then fill two fresh stores to one row short of
/// that; on the first merge one dead-`I` watch payload for repository 9 (it fits), on the second
/// merge three (the first fits, the second is refused).
///
/// Expect: the one-payload merge lands, so a watch row fits; the three-payload merge returns the
/// engine's `LimitExceeded` with the `W` rows as before (the row it wrote was taken back) and memory
/// still reporting repository 9 healthy.
#[test]
fn r18_a_watch_delta_refused_after_its_first_row_takes_that_row_back() {
  let probe_dir = ScratchDir::new("r18-watch-capacity");
  let capacity = r18_fill_watch_sized(&mut open_store(probe_dir.path()), None);
  let one_short = capacity.checked_sub(1).unwrap();
  let fits_dir = ScratchDir::new("r18-watch-fits");
  let mut fits = open_store(fits_dir.path());
  assert_eq!(r18_fill_watch_sized(&mut fits, Some(one_short)), one_short);
  fits
    .index_state
    .merge_repo_tools(&mut fits.rows, 9, [[0x61; 32]].into_iter().collect())
    .unwrap();
  assert!(fits.index_state.watches().is_payload_watched(&[0x61; 32]));
  let dir = ScratchDir::new("r18-watch-rollback");
  let mut store = open_store(dir.path());
  assert_eq!(r18_fill_watch_sized(&mut store, Some(one_short)), one_short);
  let rows_before = table_keys(&mut store, super::UNHEALTHY_WATCHES);
  let payloads: std::collections::HashSet<[u8; 32]> =
    [[0x61; 32], [0x62; 32], [0x63; 32]].into_iter().collect();
  let refused = store
    .index_state
    .merge_repo_tools(&mut store.rows, 9, payloads.clone());
  assert!(
    matches!(
      refused,
      Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded { .. }
      ))
    ),
    "{refused:?}"
  );
  assert_eq!(store.index_state.watches().refresh_scope(9), None);
  assert!(
    payloads
      .iter()
      .all(|id| !store.index_state.watches().is_payload_watched(id))
  );
  store.rows.set_metadata_limit(None);
  assert_eq!(
    table_keys(&mut store, super::UNHEALTHY_WATCHES),
    rows_before
  );
}

/// A-946 R18 B3 (`p3a`, Claude's `probe_forget_k`): Do: land one text in changesets 1 and 2,
/// checkpoint, damage the keeper row of one changeset at rest, reopen, and forget the other one;
/// then, over a fresh copy, land a replacement of changeset 1 instead.
///
/// Expect: the forget and the replacement refuse `BadRow` before any `P`, `C`, `T`, `K`, `H`, or
/// `I` row changes (key or value), the replacement before its trailer, and the store reopens.
#[test]
fn r18_b3_forget_and_replace_refuse_a_damaged_sibling_keeper_before_any_row_changes() {
  let text = *blake3::hash(b"r18 b3 sibling text").as_bytes();
  let (first, second) = (
    b"r18 b3 sibling payload one".as_slice(),
    b"r18 b3 sibling two".as_slice(),
  );
  for (label, damaged, retired, replace) in [
    ("r18-b3-forget-1", 2, 1, false),
    ("r18-b3-forget-2", 1, 2, false),
    ("r18-b3-replace-1", 2, 1, true),
  ] {
    let dir = ScratchDir::new(label);
    {
      let mut store = open_store(dir.path());
      r18_land_texts(&mut store, 1, first, &[r18_entry(b"", text, None, first)]).unwrap();
      r18_land_texts(&mut store, 2, second, &[r18_entry(b"", text, None, second)]).unwrap();
      store.checkpoint().unwrap();
    }
    r18_put_row(
      dir.path(),
      &r18_keeper_key(1, &text, damaged),
      b"not a keeper row",
    );
    let mut store = open_store(dir.path());
    let (end_before, rows_before) = (store.log().end(), r18_index_rows(&mut store));
    let refused = if replace {
      r18_land_texts(&mut store, retired, b"r18 b3 replacement", &[]).map(|_| 0)
    } else {
      store.forget(1, retired)
    };
    assert!(
      matches!(refused, Err(StoreError::BadRow)),
      "{label}: {refused:?}"
    );
    assert_eq!(store.log().end(), end_before, "{label}");
    assert_eq!(
      r18_index_rows(&mut store),
      rows_before,
      "{label}: rows changed"
    );
    drop(store);
    let _ = open_store(dir.path());
  }
}

/// A-946 R18 B3 (`p3b`: survivor healing scans the repository; `p3c`: a shared payload's healing
/// scans every repository): Do: land a text in repository 1 and, beside it, either a second text
/// of repository 1 or a text of repository 2 naming the first payload with no payload of its own
/// (a shared payload); checkpoint, damage that second text's row at rest, reopen, and forget
/// repository 1's changeset 1.
///
/// Expect: the forget refuses `BadRow` before any `P`, `C`, `T`, `K`, `H`, or `I` row changes.
#[test]
fn r18_b3_forget_refuses_a_damaged_row_its_healing_scans_before_any_row_changes() {
  let first = b"r18 b3 healing payload".as_slice();
  let (text_a, text_b) = (
    *blake3::hash(b"r18 b3 healing a").as_bytes(),
    *blake3::hash(b"r18 b3 healing b").as_bytes(),
  );
  for (label, other_repository) in [("r18-b3-survivor", 1u128), ("r18-b3-shared", 2)] {
    let dir = ScratchDir::new(label);
    {
      let mut store = open_store(dir.path());
      r18_land_texts(&mut store, 1, first, &[r18_entry(b"", text_a, None, first)]).unwrap();
      let mut other = r18_entry(b"", text_b, None, first);
      other.path = b"other.txt".to_vec();
      let (sequence, payload) = if other_repository == 1 {
        let second = b"r18 b3 healing second payload".as_slice();
        other = r18_entry(b"", text_b, None, second);
        other.path = b"other.txt".to_vec();
        (2, Some(second))
      } else {
        (1, None)
      };
      r18_land_in(&mut store, (other_repository, sequence), payload, &[other]).unwrap();
      store.checkpoint().unwrap();
    }
    r18_put_row(
      dir.path(),
      &r18_text_key(other_repository, &text_b),
      b"not a text row",
    );
    let mut store = open_store(dir.path());
    let rows_before = r18_index_rows(&mut store);
    let refused = store.forget(1, 1);
    assert!(
      matches!(refused, Err(StoreError::BadRow)),
      "{label}: {refused:?}"
    );
    assert_eq!(
      r18_index_rows(&mut store),
      rows_before,
      "{label}: rows changed"
    );
  }
}

/// A-946 R18 B2 (Claude's `rv17_red_damaged_{k,c}_row`): Do: land a text whose base is missing (so
/// its repository watches it), checkpoint, damage its keeper row or its changeset row at rest,
/// reopen, and land the same text again, live and through `Store::begin` + `Store::applied`.
///
/// Expect: the live landing refuses `BadRow` before its trailer (`log.end()` unchanged) and the
/// store reopens; the apply refuses with no `P`, `C`, `T`, `K`, `H`, or `I` row changed (its record
/// was committed by `Store::begin`, so a reopen replays it into the same damaged row).
#[test]
fn r18_b2_landing_on_a_watched_text_refuses_a_damaged_keeper_or_changeset_row_before_commit() {
  let payload = b"r18 b2 watched payload".as_slice();
  let entry = r18_entry(
    &[1; 20],
    *blake3::hash(payload).as_bytes(),
    Some([7; 32]),
    payload,
  );
  for (label, tag, applied) in [
    ("r18-b2-watched-k", b'K', false),
    ("r18-b2-watched-c", super::CHANGESETS, false),
    ("r18-b2-watched-k-applied", b'K', true),
  ] {
    let dir = ScratchDir::new(label);
    {
      let mut store = open_store(dir.path());
      r18_land_texts(&mut store, 1, payload, std::slice::from_ref(&entry)).unwrap();
      store.checkpoint().unwrap();
    }
    assert!(r16_damage_table(dir.path(), tag, b"not a row of this table") > 0);
    let mut store = open_store(dir.path());
    let (end_before, rows_before) = (store.log().end(), r18_index_rows(&mut store));
    let refused = if applied {
      let manifest = texts::encode(std::slice::from_ref(&entry));
      let mut app = store
        .begin(Header {
          tool: Tool::Mercurial,
          repository: 1,
          sequence: 2,
          judged_over: 1,
          grant: store.grant().id,
          work: 2,
          time_ns: 2,
          sections: 2,
        })
        .unwrap();
      app
        .section(SectionKind::Payload, to_u64(payload.len()))
        .unwrap();
      app.piece(payload).unwrap();
      app
        .section(SectionKind::Texts, to_u64(manifest.len()))
        .unwrap();
      app.piece(&manifest).unwrap();
      let located = app.commit().unwrap();
      store.applied(&located)
    } else {
      let landed = r18_land_texts(&mut store, 2, payload, std::slice::from_ref(&entry)).map(|_| ());
      assert_eq!(store.log().end(), end_before, "{label}");
      landed
    };
    assert!(
      matches!(refused, Err(StoreError::BadRow)),
      "{label}: {refused:?}"
    );
    assert_eq!(
      r18_index_rows(&mut store),
      rows_before,
      "{label}: rows changed"
    );
    drop(store);
    if !applied {
      let _ = open_store(dir.path());
    }
  }
}

/// The texts of an `r18b` two-hop chain: `a`, `b` naming `a` as its base, and the delta `x` on `b`.
fn r18b_texts() -> [[u8; 32]; 3] {
  [b"r18b text a", b"r18b text b", b"r18b text x"].map(|label| *blake3::hash(label).as_bytes())
}

/// Lands and checkpoints repository 1's history for one `r18b` case over `[a, b, x]`, one text a
/// changeset, returning the last sequence: `a` whole and `b` on it, or, when `watched`, `b` alone on
/// the missing `a`, so the repository watches both; then, unless `duplicate`, `x` on a missing base.
fn r18b_land_chain(
  dir: &Path,
  (watched, duplicate): (bool, bool),
  [text_a, text_b, text_x]: [[u8; 32]; 3],
) -> u64 {
  let mut landings = Vec::new();
  if !watched {
    landings.push(r18_entry(b"", text_a, None, b"r18b payload a"));
  }
  landings.push(r18_entry(b"", text_b, Some(text_a), b"r18b payload b"));
  if !duplicate {
    landings.push(r18_entry(b"", text_x, Some([7; 32]), b"r18b payload x"));
  }
  let mut store = open_store(dir);
  let mut sequence = 0;
  for entry in landings {
    sequence += 1;
    let payload = match entry.base {
      None => b"r18b payload a".as_slice(),
      Some(base) if base == text_a => b"r18b payload b",
      Some(_) => b"r18b payload x",
    };
    r18_land_texts(&mut store, sequence, payload, &[entry]).unwrap();
  }
  store.checkpoint().unwrap();
  sequence
}

/// Lands the `r18b` delta, `x` on `b` (twice in the one changeset when `duplicate`), as `sequence`.
fn r18b_land_delta(
  store: &mut Store,
  (sequence, duplicate): (u64, bool),
  [_, text_b, text_x]: [[u8; 32]; 3],
) -> Result<crate::log::Located, StoreError> {
  let payload = b"r18b delta payload".as_slice();
  let copies = if duplicate { 2 } else { 1 };
  r18_land_texts(
    store,
    sequence,
    payload,
    &vec![r18_entry(b"", text_x, Some(text_b), payload); copies],
  )
}

/// Expects the `r18b` delta to land, and the store to reopen with `x`'s text row naming the delta.
fn r18b_expect_delta_landed(dir: &Path, label: &str, delta: (u64, bool), texts: [[u8; 32]; 3]) {
  let mut store = open_store(dir);
  let landed = r18b_land_delta(&mut store, delta, texts);
  assert!(landed.is_ok(), "{label}: {landed:?}");
  drop(store);
  let mut store = open_store(dir);
  let row = store.text_row(1, &texts[2]).unwrap();
  assert_eq!(
    row.map(|row| (row.sequence, row.base)),
    Some((delta.0, Some(texts[1]))),
    "{label}"
  );
}

/// Expects the `r18b` delta refused `BadRow` before its trailer, with `log.end()` and every `P`,
/// `C`, `T`, `K`, `H`, and `I` row unchanged, and the store to reopen.
fn r18b_expect_delta_refused(dir: &Path, label: &str, delta: (u64, bool), texts: [[u8; 32]; 3]) {
  let mut store = open_store(dir);
  let (end_before, rows_before) = (store.log().end(), r18_index_rows(&mut store));
  let refused = r18b_land_delta(&mut store, delta, texts);
  assert!(
    matches!(refused, Err(StoreError::BadRow)),
    "{label}: {refused:?}"
  );
  assert_eq!(store.log().end(), end_before, "{label}");
  assert_eq!(
    r18_index_rows(&mut store),
    rows_before,
    "{label}: rows changed"
  );
  drop(store);
  let _ = open_store(dir);
}

/// A-946 R18b (one `W`-bounded walk for deferred promotion): Do: land text `a` whole and `b` on it,
/// or `b` alone on a missing `a` so the repository watches both, and, in the re-landing cases, `x`
/// on a missing base; checkpoint, overwrite `a`'s text row at rest with bytes that do not decode,
/// reopen, and land `x` on `b` as a text whose promotion defers: twice in one changeset, or again.
///
/// Expect: over the healthy, unwatched `b` the duplicate lands and the store reopens with `x`'s row
/// naming `b`: promotion stops at `b` as the pre-check does and never reads `a`'s row (before, it
/// read it after the trailer and refused `BadRow`, so every open replayed into the refusal). Over the
/// watched `b`, and when `x` is watched (its repository's healing then scans every row), each
/// landing refuses `BadRow` before its trailer with `log.end()` and every row unchanged.
#[test]
fn r18b_a_deferred_delta_on_a_damaged_two_hop_ancestor_lands_unwatched_and_refuses_watched() {
  let texts = r18b_texts();
  for (label, watched, duplicate) in [
    ("r18b-unwatched-duplicate", false, true),
    ("r18b-unwatched-relanded", false, false),
    ("r18b-watched-duplicate", true, true),
    ("r18b-watched-relanded", true, false),
  ] {
    let dir = ScratchDir::new(label);
    let last = r18b_land_chain(dir.path(), (watched, duplicate), texts);
    r18_put_row(dir.path(), &r18_text_key(1, &texts[0]), b"not a text row");
    if watched || !duplicate {
      r18b_expect_delta_refused(dir.path(), label, (last + 1, duplicate), texts);
    } else {
      r18b_expect_delta_landed(dir.path(), label, (last + 1, duplicate), texts);
    }
  }
}

/// Lands and checkpoints `repository`'s `r18b` tool history: text `y` from its own payload, then
/// `y` again under a tool id from `held` (its text row stays, so only that tool's `I` row names
/// `held`), beside text `w` under a second tool id from `dead`, a payload never landed, so the
/// repository watches `dead` for its `I` row.
fn r18b_land_tool_history(dir: &Path, repository: u128, (held, dead): (&[u8], &[u8])) {
  let own = b"r18b tool text payload y".as_slice();
  let text_y = *blake3::hash(b"r18b tool text y").as_bytes();
  let text_w = *blake3::hash(b"r18b tool text w").as_bytes();
  let mut store = open_store(dir);
  r18_land_in(
    &mut store,
    (repository, 1),
    Some(own),
    &[r18_entry(b"", text_y, None, own)],
  )
  .unwrap();
  r18_land_in(
    &mut store,
    (repository, 2),
    Some(held),
    &[
      r18_entry(&[1; 20], text_y, None, held),
      r18_entry(&[2; 20], text_w, None, dead),
    ],
  )
  .unwrap();
  store.checkpoint().unwrap();
}

/// A-946 R18b (the heal scope checks the `P` row each `I` row names): Do: in repository 1 or 2,
/// land text `y`, then `y` again under a tool id from a second payload, so only that `I` row names
/// the second payload, beside a text under another tool id from a payload never landed (so the
/// repository watches that payload for its `I` row); checkpoint, overwrite the second payload's `P`
/// row at rest with bytes that do not decode or with a place inside the log's preamble, reopen, and
/// land the watched payload in repository 1.
///
/// Expect: the landing refuses `BadRow` before its trailer, with `log.end()` and every `P`, `C`,
/// `T`, `K`, `H`, and `I` row unchanged, and the store reopens. Before, the pre-check read only the
/// `I` row's shape: the tool healing after the trailer read the undecodable `P` row and refused, so
/// every open replayed into the refusal, and the place inside the preamble landed unchecked.
#[test]
fn r18b_landing_a_watched_payload_refuses_a_damaged_payload_row_an_i_row_names_before_commit() {
  let (held, dead) = (
    b"r18b tool held payload x".as_slice(),
    b"r18b tool dead payload".as_slice(),
  );
  let in_preamble: Vec<u8> = [0, to_u64(held.len())]
    .iter()
    .flat_map(|field: &u64| field.to_le_bytes())
    .collect();
  for (label, repository, damage) in [
    ("r18b-tool-p-undecodable", 1u128, b"not a place".as_slice()),
    ("r18b-tool-p-in-preamble", 1, in_preamble.as_slice()),
    ("r18b-tool-p-cross-repo", 2, b"not a place".as_slice()),
  ] {
    let dir = ScratchDir::new(label);
    r18b_land_tool_history(dir.path(), repository, (held, dead));
    r18_put_payload_row(dir.path(), held, damage);
    let mut store = open_store(dir.path());
    let (end_before, rows_before) = (store.log().end(), r18_index_rows(&mut store));
    let sequence = if repository == 1 { 3 } else { 1 };
    let refused = r18_land_in(&mut store, (1, sequence), Some(dead), &[]);
    assert!(
      matches!(refused, Err(StoreError::BadRow)),
      "{label}: {refused:?}"
    );
    assert_eq!(store.log().end(), end_before, "{label}");
    assert_eq!(
      r18_index_rows(&mut store),
      rows_before,
      "{label}: rows changed"
    );
    drop(store);
    let _ = open_store(dir.path());
  }
}

/// A-946 R18 blocker 4 (`p5`): Do: land repository 1's changeset 1 with an unshared payload,
/// land repository 2's text over its own payload, checkpoint, damage repository 2's `T` row at
/// rest, then replace repository 1's changeset 1 with a new payload and a text whose place names
/// the payload the replacement retires.
///
/// Expect: the replacement lands and the store reopens: the retired payload was not shared when
/// it was deleted, so no other repository's rows are healed or read, and repository 2's damage
/// stays where it is (before the fix the landing refused `BadRow` after its `SLCC` trailer was
/// written and every later `Store::open` refused).
#[test]
fn r19_p5_replacing_a_payload_its_own_texts_name_heals_no_other_repository() {
  let dir = ScratchDir::new("r19-p5-replace-own-payload");
  let (retired, other, replacement) = (
    b"r19 p5 unshared payload".as_slice(),
    b"r19 p5 repository 2 payload".as_slice(),
    b"r19 p5 replacement payload".as_slice(),
  );
  let (named, other_text) = (
    *blake3::hash(b"r19-p5-t1").as_bytes(),
    *blake3::hash(b"r19-p5-t2").as_bytes(),
  );
  {
    let mut store = open_store(dir.path());
    r18_land_in(&mut store, (1, 1), Some(retired), &[]).unwrap();
    r18_land_in(
      &mut store,
      (2, 1),
      Some(other),
      &[r18_entry(b"r2", other_text, None, other)],
    )
    .unwrap();
    store.checkpoint().unwrap();
  }
  r18_put_row(dir.path(), &r18_text_key(2, &other_text), b"not a t row");
  let mut store = open_store(dir.path());
  let end_before = store.log().end();
  let landed = r18_land_in(
    &mut store,
    (1, 1),
    Some(replacement),
    &[r18_entry(b"f", named, None, retired)],
  );
  assert!(landed.is_ok(), "{landed:?}");
  assert!(store.log().end() > end_before);
  drop(store);
  let mut reopened = open_store(dir.path());
  assert!(
    table_rows(&mut reopened, b'T')
      .contains(&(r18_text_key(2, &other_text), b"not a t row".to_vec())),
    "repository 2's damaged T row is left for its own reads to refuse"
  );
}

/// A-946 R18 blocker 5 (`p6`): Do: land repository 1's changesets 1 and 2, forget changeset 2 (so
/// the boundary record the `A` anchor names has no `C` row), then at rest stretch changeset 1's
/// `C` row so it ends 16 bytes inside that boundary record, reopen and scrub.
///
/// Expect: `Store::scrub` refuses `LogError::Corrupt`: a prior `C` row ending past the start of a
/// boundary no `C` row names overlaps it (before the fix the scrub returned `Ok`).
#[test]
fn r19_p6_scrub_refuses_a_prior_changeset_row_overlapping_an_unnamed_boundary() {
  let dir = ScratchDir::new("r19-p6-scrub-unnamed-boundary");
  let (first, second) = {
    let mut store = open_store(dir.path());
    let first = r18_land_in(&mut store, (1, 1), Some(b"r19 p6 rec1"), &[]).unwrap();
    let second = r18_land_in(
      &mut store,
      (1, 2),
      Some(b"r19 p6 rec2 long enough payload bytes"),
      &[],
    )
    .unwrap();
    store.forget(1, 2).unwrap();
    (first, second)
  };
  let stretched = second.offset - first.offset + 16;
  assert!(first.offset + stretched < second.offset + second.len);
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    let key = super::changeset_key(1, 1);
    let mut value = Vec::new();
    assert!(db.get(&key, &mut value).unwrap());
    value
      .get_mut(8..16)
      .unwrap()
      .copy_from_slice(&stretched.to_le_bytes());
    db.put(&key, &value).unwrap();
  });
  let mut store = open_store(dir.path());
  let refused = store.scrub();
  assert!(
    matches!(refused, Err(StoreError::Log(LogError::Corrupt(_)))),
    "{refused:?}"
  );
}

/// A-946 R19b (the landing's own bound on a payload row it did not write): Do: land a payload,
/// checkpoint, and rewrite its `P` row at rest to name a place starting at the log's committed end
/// (bytes the next record will occupy), reopen, and land the same payload again as a second
/// changeset.
///
/// Expect: the landing refuses `BadRow` before its trailer: `log.end()` and the changesets
/// unchanged, the `P` row as it was rewritten, and the store reopens. The place lies within the
/// incoming record's end, so only the bound held to the committed prefix before the run refuses
/// it; with the landing's read-only pre-check deleted, the run's own read of the row holds it.
#[test]
fn r19b_land_refuses_an_existing_payload_row_naming_the_incoming_records_bytes() {
  let dir = ScratchDir::new("r19b-p-row-past-pre-end");
  let payload = b"the payload of r19b's landing bound";
  let identity = *blake3::hash(payload).as_bytes();
  let text = *blake3::hash(b"r19b text").as_bytes();
  let end_before = {
    let mut store = open_store(dir.path());
    r18_land_texts(
      &mut store,
      1,
      payload,
      &[r18_entry(b"", text, None, payload)],
    )
    .unwrap();
    store.checkpoint().unwrap();
    store.log().end()
  };
  let mut tampered = end_before.to_le_bytes().to_vec();
  tampered.extend_from_slice(&to_u64(payload.len()).to_le_bytes());
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    db.put(&super::content_key(&identity), &tampered).unwrap();
  });
  let mut store = open_store(dir.path());
  assert_eq!(store.log().end(), end_before);
  let landed = r18_land_in(&mut store, (1, 2), Some(payload), &[]);
  assert!(matches!(landed, Err(StoreError::BadRow)), "{landed:?}");
  assert_eq!(store.log().end(), end_before);
  assert_eq!(store.changesets(1, 0, 10).unwrap().len(), 1);
  let primary: Vec<_> = table_rows(&mut store, super::CONTENTS)
    .into_iter()
    .filter(|(key, _)| key.as_slice() == super::content_key(&identity))
    .collect();
  assert_eq!(
    primary,
    vec![(super::content_key(&identity).to_vec(), tampered)]
  );
  drop(store);
  let reopened = open_store(dir.path());
  assert_eq!(reopened.log().end(), end_before);
}

/// One landing of the R18 review's probes: `(repository, sequence)`, its payload, its entries.
type R19bLanding<'a> = ((u128, u64), Option<&'a [u8]>, Vec<TextEntry>);

/// Lands `(repository, sequence)` as the R18 review's probes do: `payload` as a `Payload` section
/// when given, and `entries` as a `Texts` section when there are any.
fn r19b_land(
  store: &mut Store,
  (repository, sequence): (u128, u64),
  payload: Option<&[u8]>,
  entries: &[TextEntry],
) -> Result<crate::log::Located, StoreError> {
  let manifest = texts::encode(entries);
  let mut sections = Vec::new();
  if let Some(payload) = payload {
    sections.push((SectionKind::Payload, Contents::Bytes(payload)));
  }
  if !entries.is_empty() {
    sections.push((SectionKind::Texts, Contents::Bytes(&manifest)));
  }
  store.land(
    Header {
      tool: Tool::Mercurial,
      repository,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: store.grant().id,
      work: sequence,
      time_ns: sequence,
      sections: u16::try_from(sections.len()).map_err(|_| StoreError::BadRow)?,
    },
    &sections,
    &Staging::new(0),
  )
}

/// A `Texts` entry of `path` (under `tool_id`) naming `text` on `base`, its bytes `payload`'s.
fn r19b_entry(
  path: &[u8],
  tool_id: &[u8],
  text: [u8; 32],
  base: Option<[u8; 32]>,
  payload: &[u8],
) -> TextEntry {
  r9_text_entry(
    path,
    tool_id,
    text,
    to_u64(payload.len()),
    base,
    Place {
      payload: *blake3::hash(payload).as_bytes(),
      offset: 0,
      len: to_u64(payload.len()),
    },
  )
}

/// The identity a probe names by `label`.
fn r19b_id(label: &[u8]) -> [u8; 32] {
  *blake3::hash(label).as_bytes()
}

/// The `P` row key of `payload`.
fn r19b_payload_key(payload: &[u8]) -> Vec<u8> {
  super::content_key(blake3::hash(payload).as_bytes()).to_vec()
}

/// The `I` row key of repository `repository`'s `path` under `tool_id`.
fn r19b_tool_key(repository: u128, path: &[u8], tool_id: &[u8]) -> Vec<u8> {
  let mut key = vec![b'I'];
  key.extend_from_slice(&repository.to_be_bytes());
  key.extend_from_slice(blake3::hash(path).as_bytes());
  key.extend_from_slice(tool_id);
  key
}

/// Lands each of `landings` into a fresh store at `dir`, checkpoints, and puts `damage` (a key and
/// the bytes it then holds) at rest.
fn r19b_setup(dir: &Path, landings: &[R19bLanding<'_>], damage: (&[u8], &[u8])) {
  {
    let mut store = open_store(dir);
    for (at, payload, entries) in landings {
      r19b_land(&mut store, *at, *payload, entries).unwrap();
    }
    store.checkpoint().unwrap();
  }
  edit_dir_rows_with_applied(dir, None, |db, _| db.put(damage.0, damage.1).unwrap());
}

/// Runs `run` over the store at `dir`, asserting it refused `BadRow` with the log's end and every
/// `P`, `C`, `T`, `K`, `H` and `I` row as they were, and that the store reopens.
fn r19b_assert_refused_unchanged(
  label: &str,
  dir: &Path,
  run: impl FnOnce(&mut Store) -> Result<(), StoreError>,
) {
  let mut store = open_store(dir);
  let end = store.log().end();
  let rows = r18_index_rows(&mut store);
  let refused = run(&mut store);
  assert!(
    matches!(refused, Err(StoreError::BadRow)),
    "{label}: {refused:?}"
  );
  assert_eq!(store.log().end(), end, "{label}: the log moved");
  assert!(r18_index_rows(&mut store) == rows, "{label}: a row changed");
  drop(store);
  let reopened = open_store(dir);
  assert_eq!(reopened.log().end(), end, "{label}: the reopened log");
}

/// The forget of `(1, target)`, or a replacing landing of it, as a probe runs it.
fn r19b_forget_or_replace(store: &mut Store, target: u64, replace: bool) -> Result<(), StoreError> {
  if replace {
    r19b_land(store, (1, target), Some(b"r19b replacement bytes"), &[]).map(|_| ())
  } else {
    store.forget(1, target).map(|_| ())
  }
}

/// A-946 R19 (`a946-r18-gemini` `p2a`–`p2d`, in tree): Do: land a repository whose forgotten or
/// replaced changeset leaves a surviving keeper, damage at rest a row promoting that keeper reads
/// (the keeper's own `P` row; a `T` row two hops down its base chain; a `T` row the repository-wide
/// survivor heal of an unpromotable keeper scans; an `I` keeper's `P` row), reopen, and forget the
/// changeset or land its replacement.
///
/// Expect: each refuses `BadRow` with the log's end and every index row unchanged, and the store
/// reopens; with no read-only pre-check, the staged retirement's own read refuses.
#[test]
fn r19b_p2_forget_and_replace_refuse_a_damaged_surviving_keeper_row_with_nothing_changed() {
  let (a1, a2): (&[u8], &[u8]) = (b"p2a payload 1", b"p2a payload 2");
  let (ba, bb, bx1, bx2): (&[u8], &[u8], &[u8], &[u8]) =
    (b"p2b pa", b"p2b pb", b"p2b px1", b"p2b px2");
  let (cx1, cx2, cz): (&[u8], &[u8], &[u8]) = (b"p2c px1", b"p2c px2", b"p2c pz");
  let (d0, d1, d2): (&[u8], &[u8], &[u8]) = (b"p2d p0", b"p2d p1", b"p2d p2");
  let (ta, tb, tx) = (r19b_id(b"p2b-ta"), r19b_id(b"p2b-tb"), r19b_id(b"p2b-tx"));
  let (cxt, czt, dxt) = (r19b_id(b"p2c-tx"), r19b_id(b"p2c-tz"), r19b_id(b"p2d-tx"));
  let tool = [9u8; 20];
  let scenarios: Vec<(&str, Vec<R19bLanding<'_>>, Vec<u8>, u64)> = vec![
    (
      "r19b-p2a-keeper-p",
      vec![
        (
          (1, 1),
          Some(a1),
          vec![r19b_entry(b"f", b"", r19b_id(b"p2a-tx"), None, a1)],
        ),
        (
          (1, 2),
          Some(a2),
          vec![r19b_entry(b"f", b"", r19b_id(b"p2a-tx"), None, a2)],
        ),
      ],
      r19b_payload_key(a2),
      1,
    ),
    (
      "r19b-p2b-keeper-base",
      vec![
        ((1, 1), Some(ba), vec![r19b_entry(b"a", b"", ta, None, ba)]),
        (
          (1, 2),
          Some(bb),
          vec![r19b_entry(b"b", b"", tb, Some(ta), bb)],
        ),
        (
          (1, 3),
          Some(bx1),
          vec![r19b_entry(b"x", b"", tx, None, bx1)],
        ),
        (
          (1, 4),
          Some(bx2),
          vec![r19b_entry(b"x", b"", tx, Some(tb), bx2)],
        ),
      ],
      r18_text_key(1, &ta),
      3,
    ),
    (
      "r19b-p2c-unpromotable-keeper-heal",
      vec![
        (
          (1, 1),
          Some(cx1),
          vec![r19b_entry(b"x", b"", cxt, None, cx1)],
        ),
        (
          (1, 2),
          Some(cx2),
          vec![r19b_entry(b"x", b"", cxt, Some([0xEE; 32]), cx2)],
        ),
        ((1, 3), Some(cz), vec![r19b_entry(b"z", b"", czt, None, cz)]),
      ],
      r18_text_key(1, &czt),
      1,
    ),
    (
      "r19b-p2d-tool-keeper-p",
      vec![
        ((1, 1), Some(d0), vec![r19b_entry(b"f", b"", dxt, None, d0)]),
        (
          (1, 2),
          Some(d1),
          vec![r19b_entry(b"f", &tool, dxt, None, d1)],
        ),
        (
          (1, 3),
          Some(d2),
          vec![r19b_entry(b"f", &tool, dxt, None, d2)],
        ),
      ],
      r19b_payload_key(d2),
      2,
    ),
  ];
  for (label, landings, damaged, target) in &scenarios {
    for replace in [false, true] {
      let label = format!("{label}-{}", if replace { "replace" } else { "forget" });
      let dir = ScratchDir::new(&label);
      r19b_setup(dir.path(), landings, (damaged, b"not a row"));
      r19b_assert_refused_unchanged(&label, dir.path(), |store| {
        r19b_forget_or_replace(store, *target, replace)
      });
    }
  }
}

/// A-946 R19 (`a946-r18-gemini` `p2e`, in tree): Do: land a text twice on two missing bases, so a
/// keeper no `T` or `I` row names holds the second payload while the repository is watched, damage
/// that payload's `P` row at rest, reopen, and land the second missing base.
///
/// Expect: the landing's heal of the watched repository reads the keeper's `P` row and refuses
/// `BadRow` before its trailer, with every index row unchanged, and the store reopens.
#[test]
fn r19b_p2e_watched_heal_refuses_a_damaged_non_canonical_keeper_payload_row() {
  let (p1, p2, pm): (&[u8], &[u8], &[u8]) =
    (b"p2e p1", b"p2e p2 noncanonical", b"p2e pm heal base");
  let (tx, tm, tm2) = (r19b_id(b"p2e-tx"), r19b_id(b"p2e-tm"), r19b_id(b"p2e-tm2"));
  let dir = ScratchDir::new("r19b-p2e-watched-heal");
  r19b_setup(
    dir.path(),
    &[
      (
        (1, 1),
        Some(p1),
        vec![r19b_entry(b"x", b"", tx, Some(tm2), p1)],
      ),
      (
        (1, 2),
        Some(p2),
        vec![r19b_entry(b"x", b"", tx, Some(tm), p2)],
      ),
    ],
    (&r19b_payload_key(p2), b"not a row"),
  );
  r19b_assert_refused_unchanged("r19b-p2e", dir.path(), |store| {
    r19b_land(
      store,
      (1, 3),
      Some(pm),
      &[r19b_entry(b"m", b"", tm, None, pm)],
    )
    .map(|_| ())
  });
}

/// The R18 review's `p1a` and `p1c` repository: a text, a dead tool row over it, and another
/// path's tool row under a second tool id, whose `I` row is then damaged at rest.
fn r19b_p1_dead_tool_setup(dir: &Path, prefix: &[u8]) -> ([u8; 32], [u8; 32]) {
  let label = |what: &[u8]| [prefix, what].concat();
  let (p_y, p_dead, p_z) = (
    label(b" payload y"),
    label(b" payload dead"),
    label(b" payload z"),
  );
  let (t_y, t_z) = (r19b_id(&label(b"-ty")), r19b_id(&label(b"-tz")));
  r19b_setup(
    dir,
    &[
      (
        (1, 1),
        Some(&p_y),
        vec![r19b_entry(b"a.txt", b"", t_y, None, &p_y)],
      ),
      (
        (1, 2),
        None,
        vec![r19b_entry(b"a.txt", &[1; 20], t_y, None, &p_dead)],
      ),
      (
        (1, 3),
        Some(&p_z),
        vec![r19b_entry(b"b.txt", &[2; 20], t_z, None, &p_z)],
      ),
    ],
    (&r19b_tool_key(1, b"b.txt", &[2; 20]), b"corrupt tool row"),
  );
  (t_y, t_z)
}

/// A-946 R19 (`a946-r18-gemini` `p1a`, `p1b`, in tree): Do: damage at rest another path's `I` row
/// in a repository whose dead tool row a landing heals (`p1a`: the dead row from an earlier
/// changeset, watched; `p1b`: no watch at all, the dead and the live entry in one changeset),
/// reopen, and land the healing payload.
///
/// Expect: the landing's heal reads the damaged `I` row and refuses `BadRow` before its trailer,
/// with every index row unchanged, and the store reopens.
#[test]
fn r19b_p1_landing_that_heals_a_dead_tool_refuses_a_damaged_tool_row_before_commit() {
  let p_new: &[u8] = b"p1a payload brand new";
  let dir = ScratchDir::new("r19b-p1a-watched-tool");
  let (t_y, _) = r19b_p1_dead_tool_setup(dir.path(), b"p1a");
  r19b_assert_refused_unchanged("r19b-p1a", dir.path(), |store| {
    let healing = [r19b_entry(b"a.txt", &[1; 20], t_y, None, p_new)];
    r19b_land(store, (1, 4), Some(p_new), &healing).map(|_| ())
  });
  let (p_z, p_dead, p_new): (&[u8], &[u8], &[u8]) =
    (b"p1b payload z", b"p1b payload dead", b"p1b payload new");
  let (t_y, t_z) = (r19b_id(b"p1b-ty"), r19b_id(b"p1b-tz"));
  let dir = ScratchDir::new("r19b-p1b-unwatched-tool");
  r19b_setup(
    dir.path(),
    &[(
      (1, 1),
      Some(p_z),
      vec![r19b_entry(b"b.txt", &[2; 20], t_z, None, p_z)],
    )],
    (&r19b_tool_key(1, b"b.txt", &[2; 20]), b"corrupt tool row"),
  );
  r19b_assert_refused_unchanged("r19b-p1b", dir.path(), |store| {
    let entries = [
      r19b_entry(b"a.txt", &[1; 20], t_y, None, p_dead),
      r19b_entry(b"a.txt", &[1; 20], t_y, None, p_new),
    ];
    r19b_land(store, (1, 2), Some(p_new), &entries).map(|_| ())
  });
}

/// A-946 R19 (`a946-r18-gemini` `p1c`, in tree): Do: in `p1a`'s repository, commit the healing
/// landing through `Store::begin` and apply it with `Store::applied`.
///
/// Expect: `Store::applied` refuses `BadRow` with every index row unchanged: the healing payload
/// has no `P` row and repository 1 still holds three changesets.
#[test]
fn r19b_p1c_applied_heal_of_a_dead_tool_refuses_with_nothing_changed() {
  let p_new: &[u8] = b"p1c payload new";
  let dir = ScratchDir::new("r19b-p1c-applied");
  let (t_y, _) = r19b_p1_dead_tool_setup(dir.path(), b"p1c");
  let mut store = open_store(dir.path());
  let manifest = texts::encode(&[r19b_entry(b"a.txt", &[1; 20], t_y, None, p_new)]);
  let mut app = store
    .begin(Header {
      tool: Tool::Mercurial,
      repository: 1,
      sequence: 4,
      judged_over: 3,
      grant: store.grant().id,
      work: 4,
      time_ns: 4,
      sections: 2,
    })
    .unwrap();
  app
    .section(SectionKind::Payload, to_u64(p_new.len()))
    .unwrap();
  app.piece(p_new).unwrap();
  app
    .section(SectionKind::Texts, to_u64(manifest.len()))
    .unwrap();
  app.piece(&manifest).unwrap();
  let located = app.commit().unwrap();
  let rows = r18_index_rows(&mut store);
  let refused = store.applied(&located);
  assert!(matches!(refused, Err(StoreError::BadRow)), "{refused:?}");
  assert!(r18_index_rows(&mut store) == rows, "a row changed");
  assert_eq!(store.changesets(1, 0, 10).unwrap().len(), 3);
}

/// A-946 R19 (`a946-r18-gemini` `p4`, in tree): Do: land one payload twice in repository 1 (so it
/// has an alternate place), name it from repository 2's text, land repository 3's own text, flip a
/// bit of the alternate copy's bytes in the log and damage repository 3's `T` row at rest, reopen,
/// and forget repository 1's first changeset or land its replacement.
///
/// Expect: each refuses `BadRow` with the log's end and every index row unchanged, and the store
/// reopens: the retirement skips the corrupt alternate, deletes the shared payload's last copy, and
/// its cross-repository heal reads repository 3's damaged row before any row reaches the engine.
#[test]
fn r19b_p4_forget_and_replace_of_a_shared_payload_with_a_corrupt_alternate_refuse_with_nothing_changed()
 {
  let (shared, own): (&[u8], &[u8]) = (b"p4 shared payload bytes", b"p4 repo3 payload");
  let (t2, t3) = (r19b_id(b"p4-t2"), r19b_id(b"p4-t3"));
  for replace in [false, true] {
    let label = if replace {
      "r19b-p4-replace"
    } else {
      "r19b-p4-forget"
    };
    let dir = ScratchDir::new(label);
    let alternate = {
      let mut store = open_store(dir.path());
      r19b_land(&mut store, (1, 1), Some(shared), &[]).unwrap();
      let second = r19b_land(&mut store, (1, 2), Some(shared), &[]).unwrap();
      r19b_land(
        &mut store,
        (2, 1),
        None,
        &[r19b_entry(b"r2", b"", t2, None, shared)],
      )
      .unwrap();
      r19b_land(
        &mut store,
        (3, 1),
        Some(own),
        &[r19b_entry(b"r3", b"", t3, None, own)],
      )
      .unwrap();
      store.checkpoint().unwrap();
      store.log().sections(&second).unwrap()[0].offset
    };
    flip_bit_in_file(&dir.path().join(LOG_FILE), alternate, 0);
    edit_dir_rows_with_applied(dir.path(), None, |db, _| {
      db.put(&r18_text_key(3, &t3), b"not a row").unwrap();
    });
    r19b_assert_refused_unchanged(label, dir.path(), |store| {
      r19b_forget_or_replace(store, 1, replace)
    });
  }
}

/// A-946 R20 (the R19 review's `p2a`/`p2b`, in tree): Do: land a text kept by changesets 1 and 2,
/// checkpoint, move the surviving keeper `C[1, 2]`'s offset into the seal preamble (0) or past
/// the log's end, reopen, and forget changeset 1 or land its replacement.
///
/// Expect: each refuses `BadRow` with the log's end and every row as they were: the keeper's row
/// is damage, never a media fault a keeper read skips, so the text it keeps is not deleted.
#[test]
fn r20_a_keeper_row_outside_the_log_refuses_forget_and_replace() {
  let (p1, p2): (&[u8], &[u8]) = (b"r20 p2 payload one", b"r20 p2 payload two");
  let text = r19b_id(b"r20-p2-text");
  for (replace, past_end) in [(false, false), (false, true), (true, false), (true, true)] {
    let label = format!("r20-p2-{replace}-{past_end}");
    let dir = ScratchDir::new(&label);
    let end = {
      let mut store = open_store(dir.path());
      let keep_1 = [r19b_entry(b"a", b"n1", text, None, p1)];
      let keep_2 = [r19b_entry(b"b", b"n2", text, None, p2)];
      r19b_land(&mut store, (1, 1), Some(p1), &keep_1).unwrap();
      r19b_land(&mut store, (1, 2), Some(p2), &keep_2).unwrap();
      store.checkpoint().unwrap();
      store.log().end()
    };
    let offset = if past_end { end + 1000 } else { 0 };
    edit_dir_rows_with_applied(dir.path(), None, |db, _| {
      let key = super::changeset_key(1, 2);
      let mut value = Vec::new();
      assert!(db.get(&key, &mut value).unwrap(), "{label}: C[1, 2]");
      value
        .get_mut(..8)
        .unwrap()
        .copy_from_slice(&offset.to_le_bytes());
      db.put(&key, &value).unwrap();
    });
    r19b_assert_refused_unchanged(&label, dir.path(), |store| {
      r19b_forget_or_replace(store, 1, replace)
    });
  }
}

/// A store at `dir` of 32 KiB extents with a memtable of `memory` bytes and a rows file of
/// `extents` extents: the R19 review's `p1a` sized it at 2 KiB and five, the fewest a store takes.
fn r20_store_sized(dir: &Path, (memory, extents): (usize, u64)) -> Result<Store, StoreError> {
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir)?,
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant)?;
  Store::open(
    root,
    Sizing {
      memory,
      disk: extents * (32 << 10),
      extent_bytes: 32 << 10,
      fanout: 2,
    },
  )
}

/// Lands changesets of 25 texts each into `store` from sequence 2 until one is refused, up to
/// `most`: the refused sequence, the log's end before it, and the refusal.
fn r20_land_until_refused(store: &mut Store, most: u64) -> Option<(u64, u64, StoreError)> {
  for sequence in 2..most {
    let end = store.log().end();
    let payload = format!("r20 p1a payload {sequence:04}").into_bytes();
    let entries: Vec<TextEntry> = (0..25)
      .map(|index| {
        let path = format!("f-{sequence}-{index}").into_bytes();
        let tool = format!("n-{sequence}-{index}").into_bytes();
        let text = r19b_id(format!("t-{sequence}-{index}").as_bytes());
        r19b_entry(&path, &tool, text, None, &payload)
      })
      .collect();
    if let Err(refused) = r19b_land(store, (1, sequence), Some(&payload), &entries) {
      return Some((sequence, end, refused));
    }
  }
  None
}

/// A-946 R20 (the R19 review's `p1a`, in tree): Do: in a store whose rows file holds five extents
/// and whose memtable holds 2 KiB, land changesets of 25 texts each until the rows refuse one,
/// then scrub the store and reopen it larger.
///
/// Expect: the refusal is the engine's `LimitExceeded`, the log's end did not move, the scrub
/// passes, and the reopened store holds no changeset of the refused sequence: the engine refused
/// before the log's trailer was written, so no row of a refused landing was ever written.
#[test]
fn r20_a_landing_the_rows_refuse_moves_neither_the_log_nor_a_row() {
  let dir = ScratchDir::new("r20-p1a");
  let mut store = r20_store_sized(dir.path(), (2 << 10, 5)).unwrap();
  let first = [r19b_entry(
    b"init",
    b"n0",
    r19b_id(b"r20-init"),
    None,
    b"r20 init",
  )];
  r19b_land(&mut store, (1, 1), Some(b"r20 init"), &first).unwrap();
  let (sequence, end, refused) = r20_land_until_refused(&mut store, 400).unwrap();
  assert!(
    matches!(
      refused,
      StoreError::Engine(mantle_engine::error::Error::LimitExceeded { .. })
    ),
    "{refused:?}"
  );
  assert_eq!(store.log().end(), end, "the refused landing moved the log");
  store.scrub().unwrap();
  let held = store.changesets(1, 0, 1000).unwrap();
  assert!(held.iter().all(|c| c.sequence != sequence));
  drop(store);
  let mut reopened = r20_store_sized(dir.path(), (8 << 20, 1 << 15)).unwrap();
  assert_eq!(reopened.log().end(), end, "the reopened log");
  let held = reopened.changesets(1, 0, 1000).unwrap();
  assert!(held.iter().all(|c| c.sequence != sequence));
}

/// A-946 R20 (the R19 review's `p4`, in tree; R21 reopens the first section, not the last): Do:
/// land a text, checkpoint, damage its `T` row at rest, then land a changeset whose `Texts`
/// section names the text and whose last section is a payload, which the damaged row refuses.
///
/// Expect: `BadRow`, the log's end unmoved, and the refused record's first section head open on
/// disk (its `SECTION_OPEN_FLAG`), declaring `u64::MAX`, so the next open stops at the unwritten
/// tail at once whatever the file's length.
#[test]
fn r21_a_refused_landing_reopens_its_first_section_head_past_every_file_end() {
  let dir = ScratchDir::new("r20-p4");
  let text = r19b_id(b"r20-p4-text");
  let end = {
    let mut store = open_store(dir.path());
    let first = [r19b_entry(b"a", b"n1", text, None, b"r20 p4 base")];
    r19b_land(&mut store, (1, 1), Some(b"r20 p4 base"), &first).unwrap();
    store.checkpoint().unwrap();
    store.log().end()
  };
  edit_dir_rows_with_applied(dir.path(), None, |db, _| {
    let mut key = vec![b'T'];
    key.extend_from_slice(&1u128.to_be_bytes());
    key.extend_from_slice(&text);
    db.put(&key, b"corrupt").unwrap();
  });
  let payload = vec![0xAB; 64 << 10];
  let manifest = texts::encode(&[r19b_entry(b"a", b"n2", text, None, &payload)]);
  let mut store = open_store(dir.path());
  let refused = store.land(
    Header {
      tool: Tool::Mercurial,
      repository: 1,
      sequence: 2,
      judged_over: 1,
      grant: store.grant().id,
      work: 2,
      time_ns: 2,
      sections: 2,
    },
    &[
      (SectionKind::Texts, Contents::Bytes(&manifest)),
      (SectionKind::Payload, Contents::Bytes(&payload)),
    ],
    &Staging::new(0),
  );
  assert!(matches!(refused, Err(StoreError::BadRow)), "{refused:?}");
  assert_eq!(store.log().end(), end);
  let first_head = end + to_u64(HEADER_BYTES);
  let mut head = [0u8; SECTION_HEAD_BYTES];
  store
    .log()
    .file()
    .read_exact_at(&mut head, first_head)
    .unwrap();
  // Format (log.rs module doc): kind, flags (`SECTION_OPEN_FLAG` 0x80 open), a zero tag (u16),
  // the declared length (u64, little-endian), the head's CRC (u32).
  assert_eq!(
    head.get(1),
    Some(&0x80),
    "the first section head was closed"
  );
  let declared = head.get(4..12).map(|len| len.to_vec());
  assert_eq!(declared, Some(u64::MAX.to_le_bytes().to_vec()));
  drop(store);
  assert_eq!(open_store(dir.path()).log().end(), end);
}

/// Lands at `sequence` a changeset of `count` texts over one payload of its own.
fn r21_land_texts(
  store: &mut Store,
  sequence: u64,
  count: u64,
) -> Result<crate::log::Located, StoreError> {
  let payload = format!("r21 payload {sequence:04}").into_bytes();
  let entries: Vec<TextEntry> = (0..count)
    .map(|index| {
      let path = format!("r21-f-{sequence}-{index}").into_bytes();
      let tool = format!("r21-n-{sequence}-{index}").into_bytes();
      r19b_entry(&path, &tool, r19b_id(&path), None, &payload)
    })
    .collect();
  r19b_land(store, (1, sequence), Some(&payload), &entries)
}

/// A store of five extents with a 2 KiB memtable whose rows refused a landing of 25 texts, then
/// took a one-text landing into its memtable: that landing's sequence, and what the store holds.
fn r21_full_store_with_a_held_landing(dir: &Path) -> (Store, u64, Vec<super::Changeset>) {
  let mut store = r20_store_sized(dir, (2 << 10, 5)).unwrap();
  r21_land_texts(&mut store, 1, 1).unwrap();
  let (sequence, _, refused) = r20_land_until_refused(&mut store, 400).unwrap();
  assert!(
    matches!(
      refused,
      StoreError::Engine(mantle_engine::error::Error::LimitExceeded { .. })
    ),
    "{refused:?}"
  );
  r21_land_texts(&mut store, sequence, 1).unwrap();
  store.scrub().unwrap();
  let held = store.changesets(1, 0, 1000).unwrap();
  assert!(held.iter().any(|c| c.sequence == sequence));
  (store, sequence, held)
}

/// A-946 R21 (the R20 review's `p1b`, in tree): Do: in a full store holding a one-text landing in
/// its memtable ([`r21_full_store_with_a_held_landing`]), land 25 texts, whose rows must flush the
/// memtable into extents the store has none of; then scrub.
///
/// Expect: the landing is refused the engine's `LimitExceeded` with the log's end unmoved; every
/// changeset held before is held still, the one-text landing's payload read; the scrub passes.
/// Before, the refused flush dropped the memtable's rows: the landing vanished and the scrub refused.
#[test]
fn r21_a_landing_refused_at_its_flush_keeps_the_landings_the_memtable_holds() {
  let dir = ScratchDir::new("r21-p1b");
  let (mut store, sequence, held) = r21_full_store_with_a_held_landing(dir.path());
  let end = store.log().end();
  let refused = r21_land_texts(&mut store, sequence + 1, 25);
  assert!(
    matches!(
      refused,
      Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded { .. }
      ))
    ),
    "{refused:?}"
  );
  assert_eq!(store.log().end(), end);
  assert_eq!(store.changesets(1, 0, 1000).unwrap(), held);
  let payload = format!("r21 payload {sequence:04}").into_bytes();
  let staging = Staging::new(0);
  let read = store.piece(&staging, &r19b_id(&payload), to_u64(payload.len()), 0);
  assert_eq!(read.unwrap().map(|bytes| bytes.to_vec()), Some(payload));
  store.scrub().unwrap();
}

/// A-946 R21 (the R20 review's `p1f`, in tree): Do: in a full store holding a one-text landing in
/// its memtable ([`r21_full_store_with_a_held_landing`]), forget sequence 1, whose checkpoint must
/// flush the memtable into extents the store has none of; then scrub.
///
/// Expect: the forget is refused the engine's `LimitExceeded`; the one-text landing is held still;
/// the scrub passes. Before, the refused checkpoint dropped the memtable's rows: the landing
/// vanished and the scrub refused (`a checkpoint offset not at a record boundary`).
#[test]
fn r21_a_forget_refused_at_its_checkpoint_keeps_the_landings_the_memtable_holds() {
  let dir = ScratchDir::new("r21-p1f");
  let (mut store, sequence, _) = r21_full_store_with_a_held_landing(dir.path());
  let forgot = store.forget(1, 1);
  assert!(
    matches!(
      forgot,
      Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded { .. }
      ))
    ),
    "{forgot:?}"
  );
  let held = store.changesets(1, 0, 1000).unwrap();
  assert!(held.iter().any(|c| c.sequence == sequence), "{held:?}");
  store.scrub().unwrap();
}

/// A texts changeset's shape ([`texts_changeset`]): the bytes its payload is padded with, and
/// the texts its manifest names.
#[derive(Clone, Copy)]
struct TextsShape {
  pad: usize,
  texts: u64,
}

/// The shape [`tight_store`] lands: a 200-byte pad and six texts.
const SIX_TEXTS: TextsShape = TextsShape { pad: 200, texts: 6 };

/// The shape the R27 review's moved-store probe landed (`a946-r27-gemini`, p3): a 40-byte pad
/// and four texts.
const FOUR_TEXTS: TextsShape = TextsShape { pad: 40, texts: 4 };

/// Lands, on `store`, changeset `sequence` of repository 1 shaped `shape` ([`texts_changeset`]).
fn land_texts_changeset(
  store: &mut Store,
  sequence: u64,
  shape: TextsShape,
) -> Result<(), StoreError> {
  let (header, body, manifest) = texts_changeset(store.grant().id, sequence, shape);
  let sections = [
    (SectionKind::Payload, Contents::Bytes(body.as_slice())),
    (SectionKind::Texts, Contents::Bytes(manifest.as_slice())),
  ];
  store.land(header, &sections, &Staging::new(0)).map(|_| ())
}

/// Changeset `sequence` of repository 1 under `grant`: its header, a payload padded with
/// `shape.pad` bytes, and a `Texts` manifest of `shape.texts` texts naming it, spread over four
/// key ranges.
fn texts_changeset(grant: u64, sequence: u64, shape: TextsShape) -> (Header, Vec<u8>, Vec<u8>) {
  let body = format!("payload-{sequence:05}-{}", "x".repeat(shape.pad)).into_bytes();
  let payload = *blake3::hash(&body).as_bytes();
  let len = u64::try_from(body.len()).unwrap();
  let side = |n: u64| ["a", "g", "n", "z"][usize::try_from(n % 4).unwrap()];
  let entries: Vec<TextEntry> = (0..shape.texts)
    .map(|text| {
      let path = format!("{}-{sequence:04}-{text}", side(sequence + text)).into_bytes();
      TextEntry {
        text: *blake3::hash(&path).as_bytes(),
        tool_id: format!("n-{sequence:04}-{text}").into_bytes(),
        path,
        len,
        base: None,
        place: Place {
          payload,
          offset: 0,
          len,
        },
        form: texts::Form::Raw,
      }
    })
    .collect();
  let manifest = texts::encode(&entries);
  let header = Header {
    tool: Tool::Mercurial,
    repository: 1,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant,
    work: sequence,
    time_ns: sequence,
    sections: 2,
  };
  (header, body, manifest)
}

/// Whether `result` is a refusal for want of the engine's extents.
fn wants_extents<T>(result: &Result<T, StoreError>) -> bool {
  matches!(
    result,
    Err(StoreError::Engine(
      mantle_engine::error::Error::LimitExceeded { .. }
    ))
  )
}

/// A store of `extents` extents of 32 KiB (a 2 KiB memtable, fanout 2) at `dir`, landed with
/// changesets of a payload and six texts until one is refused for want of extents, checkpointed,
/// scrubbed and dropped: its sizing, the changesets it lists, and whether its checkpoint was
/// refused for want of extents. Any other refusal fails the test.
fn tight_store(dir: &Path, extents: u64) -> (Sizing, Vec<super::Changeset>, bool) {
  let sizing = Sizing {
    memory: 2 << 10,
    disk: extents * (32 << 10),
    extent_bytes: 32 << 10,
    fanout: 2,
  };
  let mut store = try_open_store_with(dir, sizing).unwrap();
  let mut landed = 0;
  for sequence in 1..=80u64 {
    let admitted = land_texts_changeset(&mut store, sequence, SIX_TEXTS);
    if wants_extents(&admitted) {
      break;
    }
    admitted.unwrap_or_else(|e| panic!("{extents}: changeset {sequence}: {e:?}"));
    landed += 1;
  }
  assert!(landed > 0, "{extents}: no changeset landed");
  let listed = store.changesets(1, 0, 1000).unwrap();
  assert_eq!(listed.len(), landed, "{extents}");
  let checkpointed = store.checkpoint();
  let refused = wants_extents(&checkpointed);
  if !refused {
    checkpointed.unwrap();
  }
  store.scrub().unwrap();
  (sizing, listed, refused)
}

/// Reopens the tight store at `dir` three times under `sizing`, asserting each open lists
/// `expected`, scrubs cleanly, and checkpoints with `Ok` or `LimitExceeded`.
fn assert_tight_store_reopens_cleanly(
  dir: &Path,
  sizing: Sizing,
  extents: u64,
  expected: &[super::Changeset],
) {
  for open in 0..3 {
    let mut store = try_open_store_with(dir, sizing)
      .unwrap_or_else(|e| panic!("{extents} extents, open {open}: {e:?}"));
    assert_eq!(
      store.changesets(1, 0, 1000).unwrap(),
      expected,
      "{extents}: open {open}"
    );
    store.scrub().unwrap();
    let checkpointed = store.checkpoint();
    assert!(
      checkpointed.is_ok() || wants_extents(&checkpointed),
      "{extents}: open {open}: {checkpointed:?}"
    );
  }
}

/// A946-R24-B1. Do: on stores of 16, 20 and 24 extents of 32 KiB (a 2 KiB memtable, fanout 2), land
/// changesets of a payload and six texts until one is refused, checkpoint (refused for want of
/// extents at least once), scrub, then three times over: drop, open at the same sizing, compare,
/// scrub and checkpoint.
/// Expect: every open is admitted, and lists the changesets landed before the first drop, each
/// followed by a clean scrub; each checkpoint answers `Ok` or `LimitExceeded` (A-946 R25, the R24
/// review's b6: before, the open replayed each record a row at a time, whose packing was refused
/// for want of extents with the trunk's maintenance never paid, and the store could not open at its
/// own sizing: `Engine(LimitExceeded)` at 16, 20 and 24 extents).
#[test]
fn a_tight_store_reopens_after_its_checkpoint_was_refused() {
  let mut refused_checkpoints = 0;
  for extents in [16u64, 20, 24] {
    let dir = ScratchDir::new(&format!("r25-b6-{extents}"));
    let (sizing, listed, refused) = tight_store(dir.path(), extents);
    refused_checkpoints += usize::from(refused);
    assert_tight_store_reopens_cleanly(dir.path(), sizing, extents, &listed);
  }
  assert!(
    refused_checkpoints > 0,
    "no checkpoint was refused: the replay was not exercised"
  );
}

/// Do: on stores of 16, 20 and 24 extents built as [`tight_store`] builds them, copy the log alone
/// into a fresh directory, open it at the same sizing, then reopen it three times.
/// Expect: the open rebuilds the index from the log, listing the changesets landed, and scrubs
/// cleanly; each reopen holds as [`assert_tight_store_reopens_cleanly`] asserts (A-946, the R25
/// review's p1b: before, the rebuild replayed every record and only then checkpointed its seal
/// and grant rows, refused `Engine(LimitExceeded)` at 16 extents).
#[test]
fn a_tight_store_rebuilds_its_missing_rows_at_its_own_sizing() {
  for extents in [16u64, 20, 24] {
    let dir = ScratchDir::new(&format!("r26-p1b-{extents}"));
    let (sizing, listed, _) = tight_store(dir.path(), extents);
    let rebuilt = ScratchDir::new(&format!("r26-p1b-{extents}-rebuilt"));
    let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
    create_file_with(&rebuilt.path().join(LOG_FILE), &log_bytes);
    let mut store = try_open_store_with(rebuilt.path(), sizing)
      .unwrap_or_else(|e| panic!("{extents} extents, rebuild: {e:?}"));
    assert_eq!(store.changesets(1, 0, 1000).unwrap(), listed, "{extents}");
    store.scrub().unwrap();
    drop(store);
    assert_tight_store_reopens_cleanly(rebuilt.path(), sizing, extents, &listed);
  }
}

/// A store of `extents` extents of 8 KiB (a 2 KiB memtable, fanout 2), the R27 review's
/// moved-store probe's sizing (`a946-r27-gemini`, p3).
fn small_extent_sizing(extents: u64) -> Sizing {
  Sizing {
    memory: 2 << 10,
    disk: extents * (8 << 10),
    extent_bytes: 8 << 10,
    fanout: 2,
  }
}

/// A store at `dir` under `sizing`, landed with [`FOUR_TEXTS`] changesets and checkpointed after
/// each until a landing or a checkpoint is refused for want of extents: the changesets it lists,
/// and whether the last of them lies past its last checkpoint (`applied < log.end()`).
fn checkpointed_each(dir: &Path, sizing: Sizing) -> (Vec<super::Changeset>, bool) {
  let mut store = try_open_store_with(dir, sizing).unwrap();
  let mut tail = false;
  for sequence in 1..=40u64 {
    let landed = land_texts_changeset(&mut store, sequence, FOUR_TEXTS);
    if wants_extents(&landed) {
      break;
    }
    landed.unwrap();
    let checkpointed = store.checkpoint();
    tail = wants_extents(&checkpointed);
    if tail {
      break;
    }
    checkpointed.unwrap();
  }
  (store.changesets(1, 0, 1000).unwrap(), tail)
}

/// A store at `dir` under `sizing` landed with `count` [`FOUR_TEXTS`] changesets and then
/// checkpointed once: the changesets it lists, or `None` when a landing or the checkpoint was
/// refused.
fn checkpointed_whole(dir: &Path, sizing: Sizing, count: u64) -> Option<Vec<super::Changeset>> {
  let mut store = try_open_store_with(dir, sizing).unwrap();
  for sequence in 1..=count {
    land_texts_changeset(&mut store, sequence, FOUR_TEXTS).ok()?;
  }
  store.checkpoint().ok()?;
  Some(store.changesets(1, 0, 1000).unwrap())
}

/// The most [`FOUR_TEXTS`] changesets a store of `extents` 8 KiB extents takes before one
/// checkpoint (`applied == log.end()`), at most 30, built at `dir`: the changesets it lists, or
/// `None` when not even one fits.
fn fullest_checkpointed_whole(dir: &Path, extents: u64) -> Option<Vec<super::Changeset>> {
  let sizing = small_extent_sizing(extents);
  let fits = |count: u64| {
    let probe = ScratchDir::new(&format!("r28-b2-whole-{extents}-probe-{count}"));
    checkpointed_whole(probe.path(), sizing, count).is_some()
  };
  let most = (1..=30u64).take_while(|&count| fits(count)).last()?;
  checkpointed_whole(dir, sizing, most)
}

/// Copies the log and the rows at `from` into a fresh directory named `name` (a new standing
/// grant), opens it under `sizing`, and asserts it lists `listed` and scrubs cleanly, then
/// reopens it as [`assert_tight_store_reopens_cleanly`] asserts.
fn assert_moved_store_opens(from: &Path, name: &str, sizing: Sizing, listed: &[super::Changeset]) {
  let moved = ScratchDir::new(name);
  for file in [LOG_FILE, ROWS_FILE] {
    let bytes = std::fs::read(from.join(file)).unwrap();
    create_file_with(&moved.path().join(file), &bytes);
  }
  let mut store =
    try_open_store_with(moved.path(), sizing).unwrap_or_else(|e| panic!("{name}: {e:?}"));
  assert_eq!(store.changesets(1, 0, 1000).unwrap(), listed, "{name}");
  store.scrub().unwrap();
  drop(store);
  let extents = sizing.disk.checked_div(sizing.extent_bytes).unwrap();
  assert_tight_store_reopens_cleanly(moved.path(), sizing, extents, listed);
}

/// Do: on every store size from 10 through 32 extents, build a store three ways: as
/// [`tight_store`] builds it (32 KiB extents); checkpointed after each changeset until one is
/// refused ([`checkpointed_each`], 8 KiB extents), so its last changeset may lie past its last
/// checkpoint; and holding the most changesets one checkpoint takes
/// ([`fullest_checkpointed_whole`], 8 KiB extents, `applied == log.end()`). Copy each one's log
/// and rows into a fresh directory (a new standing grant), open it at the same sizing, scrub it,
/// and reopen it three times.
/// Expect: every store opens cleanly, lists every landed changeset, scrubs cleanly, and passes
/// every subsequent reopen check in [`assert_tight_store_reopens_cleanly`] without
/// `LimitExceeded` or `InvalidArgument`; some store had a changeset past its last checkpoint
/// (A-946 R26 b4, R27b, R28 b2: before, a moved store with a tail refused `LimitExceeded` at
/// 10, 21 and 30 extents, and the fullest checkpointed one at 30).
#[test]
fn a_tight_store_moved_under_a_new_grant_opens_at_its_own_sizing() {
  let (mut tails, mut wholes) = (0usize, 0usize);
  for extents in 10..=32u64 {
    let dir = ScratchDir::new(&format!("r27-b4-{extents}"));
    let (sizing, listed, _) = tight_store(dir.path(), extents);
    assert_moved_store_opens(
      dir.path(),
      &format!("r27-b4-{extents}-moved"),
      sizing,
      &listed,
    );
    let each = ScratchDir::new(&format!("r28-b2-each-{extents}"));
    let (listed, tail) = checkpointed_each(each.path(), small_extent_sizing(extents));
    tails += usize::from(tail);
    let name = format!("r28-b2-each-{extents}-moved");
    assert_moved_store_opens(each.path(), &name, small_extent_sizing(extents), &listed);
    let whole = ScratchDir::new(&format!("r28-b2-whole-{extents}"));
    if let Some(listed) = fullest_checkpointed_whole(whole.path(), extents) {
      wholes += 1;
      let name = format!("r28-b2-whole-{extents}-moved");
      assert_moved_store_opens(whole.path(), &name, small_extent_sizing(extents), &listed);
    }
  }
  assert!(
    tails > 0,
    "no moved store had a changeset past its checkpoint"
  );
  assert!(
    wholes > 0,
    "no store took a changeset before one checkpoint"
  );
}

/// Do: on a populated store with a committed tail past its checkpoint, tamper a `C` row that the
/// tail's replay replaces so replay refuses `StoreError::BadRow`, then invoke `open_and_replay`
/// with `consolidate_until = Some(u64::MAX)` on a tight sizing where consolidation wants extents.
/// Expect: `open_and_replay` returns `ReplayRefusal::Other(StoreError::BadRow)` rather than
/// misclassifying `BadRow` as `ReplayRefusal::WantExtents` (A-946 R29 S1).
#[test]
fn r29_s1_open_and_replay_does_not_misclassify_bad_row_as_want_extents() {
  let dir = ScratchDir::new("r29-s1-bad-row-replay");
  let sizing = small_extent_sizing(10);
  let mut store = try_open_store_with(dir.path(), sizing).unwrap();
  // Land 1 changeset and checkpoint so `applied > preamble_len`.
  land_texts_changeset(&mut store, 1, FOUR_TEXTS).unwrap();
  store.checkpoint().unwrap();
  let applied = store.log().end();
  // Commit 2 more changesets to the log tail without checkpointing `rows`.
  land_texts_changeset(&mut store, 2, FOUR_TEXTS).unwrap();
  land_texts_changeset(&mut store, 3, FOUR_TEXTS).unwrap();
  drop(store);
  // Tamper `C[1, 3]` in `ROWS_FILE` and re-checkpoint at `applied` so replaying record 3 hits BadRow.
  {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(dir.path()).unwrap(),
      issued_ns: 0,
    };
    let root = StoreRoot::open(dir.path(), &grant).unwrap();
    let rows_file = adopt(&root, ROWS_FILE).unwrap();
    let (config, mem, trunk) = engine_sizing(&rows_file, sizing).unwrap();
    let (mut db, _) =
      mantle_engine::shard_db::ShardDb::open(rows_file, config, mem, trunk).unwrap();
    db.put(&changeset_key(1, 3), b"corrupt-c-row").unwrap();
    db.checkpoint(applied).unwrap();
  }
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir.path()).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir.path(), &grant).unwrap();
  let res = super::open_and_replay(&root, sizing, Some(u64::MAX));
  assert!(
    matches!(res, Err(super::ReplayRefusal::Other(StoreError::BadRow))),
    "expected Other(BadRow), got {:?}",
    res.err().map(super::ReplayRefusal::into_store_error)
  );
  assert!(matches!(
    try_open_store_with(dir.path(), sizing),
    Err(StoreError::BadRow)
  ));
}

/// S4 simulated store harness holding paired `SimFile`-backed `ChangesetLog`, `ShardDb`,
/// `PendingBuffered`, and `StoreIndexState` for power-loss & checkpoint-fence oracle testing.
struct S4SimStore {
  seal: [u8; SEAL_BYTES],
  log: ChangesetLog<hyper_block::sim::SimFile>,
  rows: mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  pending: super::PendingBuffered,
  applied_spans: super::AppliedSpans,
  index_state: super::StoreIndexState,
  value: Vec<u8>,
  corrupt_rows_skipped: u64,
  buffered_landings_synced: u64,
  page_size: usize,
  memory_budget: usize,
  pending_memory_budget: usize,
}

impl S4SimStore {
  fn new(seed: u64, seal: [u8; SEAL_BYTES], initial_grant_dir: &Path) -> Self {
    let align = hyper_block::buf::Alignment::BYTE;
    let log_sim = hyper_block::sim::SimFile::new(align, align, seed).unwrap();
    log_sim
      .write_all_at(&encode_seal_preamble(&seal), 0)
      .unwrap();
    log_sim.sync_data().unwrap();
    let rows_sim = hyper_block::sim::SimFile::new(align, align, seed + 1).unwrap();
    let page_size = mantle_engine::store::MIN_PAGE;
    let config = mantle_engine::store::Config {
      page_size,
      extent_pages: 4,
      max_extents: 256,
    };
    let trunk = mantle_engine::trunk::TrunkConfig {
      fanout: 8,
      leaf_entries: 64,
    };
    let mut rows =
      mantle_engine::shard_db::ShardDb::create(rows_sim, config, 1 << 20, trunk).unwrap();
    rows.put(&[SEAL_ROW], &seal).unwrap();
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(initial_grant_dir).unwrap(),
      issued_ns: 0,
    };
    let root = StoreRoot::open(initial_grant_dir, &grant).unwrap();
    let mut value = Vec::new();
    let _ = super::grant_row(&root, &mut rows, &mut value).unwrap();
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
    rows.checkpoint(preamble_len).unwrap();
    let log = ChangesetLog::recover_sealed(log_sim, preamble_len, seal, |_, _| {}).unwrap();
    let applied_through = log.durable_end();
    Self {
      seal,
      log,
      rows,
      pending: super::PendingBuffered::default(),
      applied_spans: super::AppliedSpans::new(applied_through),
      index_state: super::StoreIndexState::default(),
      value,
      corrupt_rows_skipped: 0,
      buffered_landings_synced: 0,
      page_size,
      memory_budget: 1 << 24,
      pending_memory_budget: 1 << 20,
    }
  }

  fn land_buffered_with_text(
    &mut self,
    repository: u128,
    sequence: u64,
    payload: &[u8],
    text_body: &[u8],
    base: Option<[u8; 32]>,
  ) -> (crate::log::Located, [u8; 32]) {
    let payload_id = *blake3::hash(payload).as_bytes();
    let text_id = *blake3::hash(text_body).as_bytes();
    let entries = vec![TextEntry {
      path: format!("dir/file-{sequence}.txt").into_bytes(),
      tool_id: format!("rev-{sequence}").into_bytes(),
      text: text_id,
      len: u64::try_from(text_body.len()).unwrap(),
      base,
      place: Place {
        payload: payload_id,
        offset: 0,
        len: u64::try_from(payload.len()).unwrap(),
      },
      form: texts::Form::Raw,
    }];
    let texts_section = texts::encode(&entries);
    let header = Header {
      tool: Tool::Mercurial,
      repository,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 1,
      work: 100 + sequence,
      time_ns: sequence,
      sections: 3,
    };
    self.log.open_record(header).unwrap();
    let mut open_payloads = super::OpenPayloads::default();
    for (kind, bytes) in [
      (SectionKind::Record, b"heads".as_slice()),
      (SectionKind::Payload, payload),
      (SectionKind::Texts, texts_section.as_slice()),
    ] {
      let len = u64::try_from(bytes.len()).unwrap();
      self.log.open_section(kind, len).unwrap();
      let off = self.log.open_section_offset().unwrap();
      open_payloads
        .begin_section(kind, off, len, self.seal)
        .unwrap();
      self.log.open_piece(bytes).unwrap();
      open_payloads.push_bytes(bytes).unwrap();
    }
    let synced_before = self.buffered_landings_synced;
    let located = super::commit_open_landing_in(
      &mut self.log,
      &mut self.rows,
      (
        &mut open_payloads,
        &mut self.pending,
        &mut self.applied_spans,
      ),
      crate::log::SyncPolicy::Buffered,
      (
        self.page_size,
        self.memory_budget,
        self.pending_memory_budget,
      ),
      &mut self.value,
      (
        &mut self.corrupt_rows_skipped,
        &mut self.index_state,
        &mut self.buffered_landings_synced,
      ),
    )
    .unwrap();
    assert_eq!(self.buffered_landings_synced, synced_before);
    (located, text_id)
  }

  fn sync(&mut self) -> Result<u64, StoreError> {
    super::sync_pending_in(
      &mut self.log,
      &mut self.rows,
      (&mut self.pending, &mut self.applied_spans),
      (self.page_size, self.memory_budget),
      &mut self.value,
      (
        &mut self.corrupt_rows_skipped,
        &mut self.index_state,
        &mut self.buffered_landings_synced,
      ),
    )
  }

  fn checkpoint(&mut self) {
    let fence = self.pending.checkpoint_fence(&self.log);
    super::checkpoint_at_fence(&mut self.rows, fence, &mut self.index_state).unwrap();
    self.index_state.settle(Ok(())).unwrap();
  }

  fn record_second_grant(&mut self, other_grant_dir: &Path) {
    let grant = StoreGrant {
      repository: 2,
      target: StoreRoot::identify(other_grant_dir).unwrap(),
      issued_ns: 99,
    };
    let root = StoreRoot::open(other_grant_dir, &grant).unwrap();
    let (_, put) = super::grant_row(&root, &mut self.rows, &mut self.value).unwrap();
    assert!(put, "second grant must actually write a new G row");
    self.checkpoint();
  }

  fn scrub(&mut self) {
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
    let rows_end = self
      .index_state
      .anchor
      .map_or(preamble_len, |anchor| anchor.offset + anchor.len);
    super::scrub_rows_in(
      &mut self.rows,
      self.log.file(),
      (rows_end, &self.seal, self.page_size),
    )
    .unwrap();
    crate::log::verify_committed_frames_between(
      self.log.file(),
      (rows_end, self.log.end()),
      &self.seal,
      self.log.last_frame(),
    )
    .unwrap();
  }
}

/// Writes `bytes` to `path` via `OpenOptions` (no `std::fs::write` allow required).
fn s4_write_file_bytes(path: &Path, bytes: &[u8]) {
  let mut file = std::fs::OpenOptions::new()
    .create(true)
    .write(true)
    .truncate(true)
    .open(path)
    .unwrap();
  file.write_all(bytes).unwrap();
  file.sync_all().unwrap();
}

/// Extracts the durable byte image from a `SimFile`-backed `ShardDb`.
fn s4_rows_durable_bytes(
  rows: mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
) -> Vec<u8> {
  match rows.into_file() {
    mantle_engine::store::IntoFile::Finished { file, result } => {
      result.unwrap();
      file.durable_image().unwrap()
    }
    mantle_engine::store::IntoFile::Refused { error, .. } => {
      panic!("ShardDb::into_file refused: {error}")
    }
  }
}

/// Reads the full visible byte image of a `SimFile` after crash/sync.
fn s4_read_sim_bytes(sim: &hyper_block::sim::SimFile) -> Vec<u8> {
  let len = usize::try_from(sim.len().unwrap()).unwrap();
  let mut out = vec![0u8; len];
  if len > 0 {
    sim.read_exact_at(&mut out, 0).unwrap();
  }
  out
}

/// Materializes `log_bytes` and `rows_bytes` into `dir` and verifies BOTH `ChangesetLog::recover_sealed`
/// AND fresh `Store::open` + `Store::scrub` agree strictly on expected sequences and payloads.
fn s4_verify_reopen_agreement(
  dir: &Path,
  seal: [u8; SEAL_BYTES],
  (log_bytes, rows_bytes): (&[u8], &[u8]),
  expected_log_seqs: &[u64],
  expected_store_seqs: &[u64],
  (p1, p2): (&[u8], &[u8]),
) {
  s4_write_file_bytes(&dir.join(LOG_FILE), log_bytes);
  s4_write_file_bytes(&dir.join(ROWS_FILE), rows_bytes);

  // 1. Unmodified FORMAT=3 ChangesetLog::recover_sealed check.
  let log_sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    999,
  )
  .unwrap();
  log_sim.write_all_at(log_bytes, 0).unwrap();
  log_sim.sync_data().unwrap();
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let mut log_found = Vec::new();
  let recovered_log =
    ChangesetLog::recover_sealed(log_sim, preamble_len, seal, |_, loc| log_found.push(*loc))
      .unwrap();
  let got_log_seqs: Vec<u64> = log_found.iter().map(|loc| loc.header.sequence).collect();
  assert_eq!(got_log_seqs, expected_log_seqs);

  // 2. Real fresh Store::open + scrub check.
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).unwrap();
  let mut reopened = Store::open(
    root,
    Sizing {
      memory: 1 << 20,
      disk: 4 * u64::try_from(mantle_engine::store::MIN_PAGE).unwrap() * 256,
      extent_bytes: 4 * u64::try_from(mantle_engine::store::MIN_PAGE).unwrap(),
      fanout: 8,
    },
  )
  .unwrap();
  assert_eq!(reopened.durable_end(), recovered_log.end());
  let rows = reopened.changesets(7, 0, 10).unwrap();
  let got_store_seqs: Vec<u64> = rows.iter().map(|row| row.sequence).collect();
  assert_eq!(got_store_seqs, expected_store_seqs);
  let has_1 = expected_store_seqs.contains(&1);
  let has_2 = expected_store_seqs.contains(&2);
  assert_eq!(
    read_piece_whole(&mut reopened, p1).as_deref(),
    has_1.then_some(p1)
  );
  assert_eq!(
    read_piece_whole(&mut reopened, p2).as_deref(),
    has_2.then_some(p2)
  );
  reopened.scrub().unwrap();
}

/// Pre-barrier checkpoint interleaving operations exercised by the S4 checkpoint-fence oracle.
#[derive(Clone, Copy, Debug)]
enum S4Interleaving {
  Scrub,
  RecordGrant,
  ExplicitCheckpoint,
  Shutdown,
}

/// Applies `interleaving` on `sim_store` while `seq=2` is buffered before `sync()`.
fn s4_apply_interleaving(
  sim_store: &mut S4SimStore,
  interleaving: S4Interleaving,
  other_grant_dir: &Path,
) {
  match interleaving {
    S4Interleaving::Scrub => {
      sim_store.scrub();
      sim_store.checkpoint();
    }
    S4Interleaving::RecordGrant => sim_store.record_second_grant(other_grant_dir),
    S4Interleaving::ExplicitCheckpoint => sim_store.checkpoint(),
    S4Interleaving::Shutdown => {
      sim_store.scrub();
      sim_store.log.abandon_open();
      sim_store.checkpoint();
    }
  }
}

/// Computes `(expected_log_seqs, expected_store_seqs)` after `crash`.
fn s4_expected_post_crash_seqs(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  log_bytes: &[u8],
  crash: hyper_block::sim::Crash,
) -> (Vec<u64>, Vec<u64>) {
  let log_seqs = match crash {
    hyper_block::sim::Crash::LoseAll => vec![1],
    hyper_block::sim::Crash::KeepAll => vec![1, 2],
    hyper_block::sim::Crash::Random => {
      let probe = hyper_block::sim::SimFile::new(
        hyper_block::buf::Alignment::BYTE,
        hyper_block::buf::Alignment::BYTE,
        seed + 99,
      )
      .unwrap();
      probe.write_all_at(log_bytes, 0).unwrap();
      probe.sync_data().unwrap();
      let mut found = Vec::new();
      let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
      ChangesetLog::recover_sealed(probe, preamble_len, seal, |_, loc| {
        found.push(loc.header.sequence);
      })
      .unwrap();
      found
    }
  };
  (log_seqs.clone(), log_seqs)
}

/// Runs one `(interleaving, crash)` scenario of the S4 pre-barrier checkpoint-fence oracle.
fn s4_run_fence_case(seed: u64, interleaving: S4Interleaving, crash: hyper_block::sim::Crash) {
  let seal = [0x51u8; SEAL_BYTES];
  let grant_dir = ScratchDir::new("s4-fence-grant");
  let other_grant_dir = ScratchDir::new("s4-fence-grant-2");
  let mut sim_store = S4SimStore::new(seed, seal, grant_dir.path());
  let p1 = pattern_bytes(2_048, 13, 5);
  let p2 = pattern_bytes(3_072, 29, 9);
  let (r1, t1) = sim_store.land_buffered_with_text(7, 1, &p1, &p1, None);
  assert_eq!(
    (
      sim_store.sync().unwrap(),
      sim_store.buffered_landings_synced
    ),
    (r1.end(), 1)
  );
  let (r2, _) = sim_store.land_buffered_with_text(7, 2, &p2, &p2, Some(t1));
  assert_eq!(
    (
      sim_store.log.durable_end(),
      sim_store.log.buffered_end(),
      sim_store.pending.len()
    ),
    (r1.end(), r2.end(), 1)
  );

  s4_apply_interleaving(&mut sim_store, interleaving, other_grant_dir.path());
  assert_eq!(
    (sim_store.log.durable_end(), sim_store.pending.len()),
    (r1.end(), 1)
  );

  let rows_bytes = s4_rows_durable_bytes(sim_store.rows);
  let log_sim = sim_store.log.into_file();
  log_sim.crash(crash).unwrap();
  let log_bytes = s4_read_sim_bytes(&log_sim);

  let reopen_dir = ScratchDir::new("s4-fence-reopen");
  let (log_seqs, store_seqs) = s4_expected_post_crash_seqs(seed, seal, &log_bytes, crash);
  s4_verify_reopen_agreement(
    reopen_dir.path(),
    seal,
    (&log_bytes, &rows_bytes),
    &log_seqs,
    &store_seqs,
    (&p1, &p2),
  );
}

/// S4 Power-Loss + Pre-Barrier Checkpoint-Fence Oracle Case 4 (A-904):
/// Do: `land_buffered(seq=1)`, `sync()`, `land_buffered(seq=2)`, then EVERY ONE of
/// `{Scrub, RecordGrant, ExplicitCheckpoint, Shutdown}` BEFORE `sync()`, then power loss
/// (`LoseAll`, `KeepAll`, and `Random` across seeds).
/// Expect: BOTH unmodified `FORMAT=3` `ChangesetLog::recover_sealed` AND fresh `Store::open`
/// agree strictly on `[1]` when `seq=2` is lost, replay `[1, 2]` when `seq=2` survived, and
/// NEVER return phantom `[2]` or fail with `BadRow`/anchor mismatch.
#[test]
fn s4_sim_pre_barrier_checkpoint_fence_oracle_all_four_interleavings() {
  let interleavings = [
    S4Interleaving::Scrub,
    S4Interleaving::RecordGrant,
    S4Interleaving::ExplicitCheckpoint,
    S4Interleaving::Shutdown,
  ];
  for (idx, interleaving) in interleavings.into_iter().enumerate() {
    let base = 600 + u64::try_from(idx * 20).unwrap();
    s4_run_fence_case(base, interleaving, hyper_block::sim::Crash::LoseAll);
    s4_run_fence_case(base + 2, interleaving, hyper_block::sim::Crash::KeepAll);
    for round in 0..4u64 {
      s4_run_fence_case(
        base + 4 + round * 2,
        interleaving,
        hyper_block::sim::Crash::Random,
      );
    }
  }
}

/// Seeds `[1]` synced + `[2, 3]` buffered, injects `Fault::SyncError`, and asserts the failed
/// `sync()` leaves `durable_end`, `buffered_landings_synced`, and `pending` untouched.
fn s4_seed_failed_sync_store(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  grant_dir: &Path,
  payloads: (&[u8], &[u8], &[u8]),
) -> (S4SimStore, crate::log::Located, crate::log::Located) {
  let mut store = S4SimStore::new(seed, seal, grant_dir);
  let (r1, t1) = store.land_buffered_with_text(7, 1, payloads.0, payloads.0, None);
  assert_eq!(store.sync().unwrap(), r1.end());
  let (_, t2) = store.land_buffered_with_text(7, 2, payloads.1, payloads.1, Some(t1));
  let (r3, _) = store.land_buffered_with_text(7, 3, payloads.2, payloads.2, Some(t2));
  store
    .log
    .file()
    .inject(hyper_block::sim::Fault::SyncError)
    .unwrap();
  assert!(matches!(
    store.sync(),
    Err(StoreError::Log(LogError::Disk(_)))
  ));
  assert_eq!(
    (
      store.log.durable_end(),
      store.buffered_landings_synced,
      store.pending.len()
    ),
    (r1.end(), 1, 2)
  );
  (store, r1, r3)
}

/// S4 Power-Loss Case 5 (A-904): Do: `land_buffered(seq=1)` + `sync()`, buffer `seq=2` and
/// `seq=3`, inject `Fault::SyncError` on `sync()`, and verify BOTH (a) immediate power loss
/// leaves zero phantom rows and recovers `[1]` cleanly, AND (b) retrying `sync()` persists `[1, 2, 3]`
/// cleanly across `Crash::LoseAll` with `buffered_landings_synced == 3`.
#[test]
fn s4_sim_failed_sync_leaves_zero_phantom_rows_and_recovers_on_retry_or_reopen() {
  let seal = [0x52u8; SEAL_BYTES];
  let p1 = pattern_bytes(1_500, 11, 3);
  let p2 = pattern_bytes(2_200, 17, 7);
  let p3 = pattern_bytes(1_800, 23, 11);
  let payloads = (p1.as_slice(), p2.as_slice(), p3.as_slice());

  // Branch A: failed sync followed by immediate power loss.
  let grant_a = ScratchDir::new("s4-sync-fail-a");
  let (mut store_a, _, _) = s4_seed_failed_sync_store(700, seal, grant_a.path(), payloads);
  store_a.checkpoint();
  let rows_a = s4_rows_durable_bytes(store_a.rows);
  let log_a = store_a.log.into_file();
  log_a.crash(hyper_block::sim::Crash::LoseAll).unwrap();
  let reopen_a = ScratchDir::new("s4-sync-fail-reopen-a");
  s4_verify_reopen_agreement(
    reopen_a.path(),
    seal,
    (&s4_read_sim_bytes(&log_a), &rows_a),
    &[1],
    &[1],
    (&p1, &p2),
  );

  // Branch B: failed sync followed by retry and Crash::LoseAll -> all 3 survive!
  let grant_b = ScratchDir::new("s4-sync-fail-b");
  let (mut store_b, _, r3) = s4_seed_failed_sync_store(710, seal, grant_b.path(), payloads);
  assert_eq!(store_b.sync().unwrap(), r3.end());
  assert_eq!(
    (store_b.buffered_landings_synced, store_b.pending.len()),
    (3, 0)
  );
  store_b.checkpoint();
  let rows_b = s4_rows_durable_bytes(store_b.rows);
  let log_b = store_b.log.into_file();
  log_b.crash(hyper_block::sim::Crash::LoseAll).unwrap();
  let reopen_b = ScratchDir::new("s4-sync-fail-reopen-b");
  s4_verify_reopen_agreement(
    reopen_b.path(),
    seal,
    (&s4_read_sim_bytes(&log_b), &rows_b),
    &[1, 2, 3],
    &[1, 2, 3],
    (&p1, &p2),
  );
}

/// Dumps every `(key, value)` row in `store` into an ordered map for byte-exact replay comparison.
fn s4_dump_all_rows(store: &mut Store) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
  let mut out = std::collections::BTreeMap::new();
  let mut start = Vec::new();
  loop {
    let ((batch, next), more) = store
      .scan_rows((&start, None, 128), |rows, next| {
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = rows
          .iter()
          .map(|(key, val)| (key.to_vec(), val.to_vec()))
          .collect();
        (pairs, next.to_vec())
      })
      .unwrap();
    for (key, val) in batch {
      out.insert(key, val);
    }
    if !more {
      return out;
    }
    start = next;
  }
}

/// Encodes a single-entry `Texts` section pointing into `payload` at offset 0 for `len` bytes.
fn s4_single_text_section(
  path: &[u8],
  tool_id: &[u8],
  payload: &[u8],
  base: Option<[u8; 32]>,
) -> (Vec<u8>, [u8; 32]) {
  let payload_id = *blake3::hash(payload).as_bytes();
  let text_id = *blake3::hash(&payload[..1024]).as_bytes();
  let section = texts::encode(&[TextEntry {
    path: path.to_vec(),
    tool_id: tool_id.to_vec(),
    text: text_id,
    len: 1024,
    base,
    place: Place {
      payload: payload_id,
      offset: 0,
      len: 1024,
    },
    form: texts::Form::Raw,
  }]);
  (section, text_id)
}

/// Drops `GRANTS` (`G`) rows when comparing a live store against a cold-replayed copy in a fresh dir.
fn s4_non_grant_rows(
  map: &std::collections::BTreeMap<Vec<u8>, Vec<u8>>,
) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
  map
    .iter()
    .filter(|(key, _)| key.first() != Some(&super::GRANTS))
    .map(|(key, val)| (key.clone(), val.clone()))
    .collect()
}

/// Verifies `Store::record_grant()` checkpoints strictly at `durable_end` while a trailing record
/// is buffered, and survives simulated power-loss truncation to a torn tail past `durable_end`.
fn s4_verify_real_record_grant_fence(p2: &[u8], p3: &[u8]) {
  let staging = Staging::new(0);
  let fence_dir = ScratchDir::new("s4-real-record-grant-fence");
  let durable_end = {
    let mut store = open_store(fence_dir.path());
    let grant_id = store.grant().id;
    let hdr = |sequence: u64| Header {
      tool: Tool::Git,
      repository: 99,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: grant_id,
      work: sequence,
      time_ns: sequence,
      sections: 0,
    };
    let r1 = store
      .land_buffered(
        hdr(1),
        &[(SectionKind::Payload, Contents::Bytes(p2))],
        &staging,
      )
      .unwrap();
    assert_eq!(store.sync().unwrap(), r1.end());
    let _ = store
      .land_buffered(
        hdr(2),
        &[(SectionKind::Payload, Contents::Bytes(p3))],
        &staging,
      )
      .unwrap();
    let mut gkey = [0u8; super::GRANT_KEY_BYTES];
    super::put(&mut gkey, 0, &[super::GRANTS]);
    super::put(&mut gkey, super::AFTER_TAG, &grant_id.to_be_bytes());
    store.rows.delete(&gkey).unwrap();
    assert!(store.record_grant().unwrap().1);
    r1.end()
  };
  let mut log_disk = std::fs::read(fence_dir.path().join(LOG_FILE)).unwrap();
  log_disk.truncate(usize::try_from(durable_end).unwrap() + 32);
  s4_write_file_bytes(&fence_dir.path().join(LOG_FILE), &log_disk);
  let mut reopened = open_store(fence_dir.path());
  assert_eq!(reopened.durable_end(), durable_end);
  let rows = reopened.changesets(99, 0, 10).unwrap();
  assert_eq!((rows.len(), rows[0].sequence), (1, 1));
  assert_eq!(
    (
      read_piece_whole(&mut reopened, p2).as_deref(),
      read_piece_whole(&mut reopened, p3)
    ),
    (Some(p2), None)
  );
  reopened.scrub().unwrap();
}

/// S4 real-disk `Store` oracle (A-904): Do: batch multi-segment buffered landings carrying
/// multi-piece `Payload` (`> PIECE_BYTES`), cross-segment `Texts`, and a mixed buffered +
/// synchronous landing, plus real-disk `Store::record_grant()` while a trailing record is buffered.
/// Expect: `buffered_landings_synced` moves, `log_sync_barriers` counts exact barriers (1 preamble
/// plus 1 batch sync), `Store::sync()` produces byte-identical rows to cold `Store::open` replay
/// after deleting `ROWS_FILE`, and truncating an unsynced tail after `record_grant()` reopens
/// cleanly with zero phantom rows.
#[test]
fn s4_real_store_buffered_batch_matches_cold_replay_and_enforces_record_grant_fence() {
  let dir = ScratchDir::new("s4-real-batch-replay");
  let staging = Staging::new(0);
  let large_p1 = pattern_bytes(PIECE_BYTES + 4_096, 19, 3);
  let p2 = pattern_bytes(8_192, 31, 7);
  let p3 = pattern_bytes(4_096, 43, 11);
  let (texts1, t1) = s4_single_text_section(b"src/a.rs", b"v1", &large_p1, None);
  let (texts2, _) = s4_single_text_section(b"src/a.rs", b"v2", &p2, Some(t1));

  let live_rows = {
    let mut store = open_store(dir.path());
    assert_eq!(
      (store.preamble_sync_barriers(), store.log_sync_barriers()),
      (1, 1)
    );
    let grant_id = store.grant().id;
    let hdr = |sequence: u64| Header {
      tool: Tool::Mercurial,
      repository: 42,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: grant_id,
      work: 1_000 + sequence,
      time_ns: sequence,
      sections: 0,
    };
    let r1 = store
      .land_buffered(
        hdr(1),
        &[
          (SectionKind::Record, Contents::Bytes(b"r1")),
          (SectionKind::Payload, Contents::Bytes(&large_p1)),
          (SectionKind::Texts, Contents::Bytes(&texts1)),
        ],
        &staging,
      )
      .unwrap();
    let r2 = store
      .land_buffered(
        hdr(2),
        &[
          (SectionKind::Record, Contents::Bytes(b"r2")),
          (SectionKind::Payload, Contents::Bytes(&p2)),
          (SectionKind::Texts, Contents::Bytes(&texts2)),
        ],
        &staging,
      )
      .unwrap();
    assert_eq!(
      (
        store.buffered_landings_pending(),
        store.buffered_landings_synced()
      ),
      (2, 0)
    );
    assert!(store.changesets(42, 0, 10).unwrap().is_empty());
    assert_eq!(store.sync().unwrap(), r2.end());
    assert_eq!(
      (
        store.durable_end(),
        store.buffered_landings_synced(),
        store.log_sync_barriers()
      ),
      (r2.end(), 2, 2)
    );
    let _ = store
      .land_buffered(
        hdr(3),
        &[(SectionKind::Payload, Contents::Bytes(&p3))],
        &staging,
      )
      .unwrap();
    let r4 = store
      .land(
        hdr(4),
        &[(SectionKind::Record, Contents::Bytes(b"r4"))],
        &staging,
      )
      .unwrap();
    assert_eq!(
      (
        r1.offset,
        store.durable_end(),
        store.buffered_landings_synced(),
        store.log_sync_barriers()
      ),
      (u64::try_from(SEAL_PREAMBLE_BYTES).unwrap(), r4.end(), 3, 3)
    );
    store.scrub().unwrap();
    store.checkpoint().unwrap();
    s4_dump_all_rows(&mut store)
  };

  let fresh_dir = ScratchDir::new("s4-real-cold-replay");
  let log_bytes = std::fs::read(dir.path().join(LOG_FILE)).unwrap();
  s4_write_file_bytes(&fresh_dir.path().join(LOG_FILE), &log_bytes);
  let mut replayed = open_store(fresh_dir.path());
  replayed.scrub().unwrap();
  assert_eq!(
    s4_non_grant_rows(&live_rows),
    s4_non_grant_rows(&s4_dump_all_rows(&mut replayed))
  );
  s4_verify_real_record_grant_fence(&p2, &p3);
}

/// Returns a standard S4 test `Header` with causal `judged_over = sequence.saturating_sub(1)`.
fn s4_header(grant: u64, repository: u128, sequence: u64, sections: u16) -> Header {
  Header {
    tool: Tool::Mercurial,
    repository,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant,
    work: 500 + sequence,
    time_ns: sequence,
    sections,
  }
}

/// Encodes `count` synthetic `TextEntry` records referencing `payload` for memory-budget and
/// tight-store fold tests.
fn s4_many_texts(sequence: u64, payload: &[u8], count: usize, path_pad: &str) -> Vec<u8> {
  let payload_id = *blake3::hash(payload).as_bytes();
  let mut entries = Vec::with_capacity(count);
  for idx in 0..count {
    let mut tag = [0u8; 16];
    tag[..8].copy_from_slice(&sequence.to_le_bytes());
    tag[8..].copy_from_slice(&to_u64(idx).to_le_bytes());
    let text_id = *blake3::hash(&tag).as_bytes();
    entries.push(TextEntry {
      path: format!("repo/deep/path/{path_pad}-{sequence:06}-{idx:04}.rs").into_bytes(),
      tool_id: format!("tool-{sequence:08}-{idx:04}").into_bytes(),
      text: text_id,
      len: 16,
      base: None,
      place: Place {
        payload: payload_id,
        offset: 0,
        len: 16,
      },
      form: texts::Form::Raw,
    });
  }
  texts::encode(&entries)
}

/// Returns the sorted sequence numbers stored for `repo`.
fn s4_sequences(store: &mut Store, repo: u128) -> Vec<u64> {
  store
    .changesets(repo, 0, 16)
    .unwrap()
    .into_iter()
    .map(|row| row.sequence)
    .collect()
}

/// Builds a fresh store with two synced records `(1, 1), (1, 2)` and three unsynced buffered
/// records `(1, 3), (1, 4), (2, 1)` using `payloads`, returning `r3`'s `(offset, len)` and `raw`.
fn s4_prepare_buffered_reordered_log(label: &str, payloads: &[Vec<u8>]) -> (ScratchDir, u64, u64) {
  let dir = ScratchDir::new(label);
  let staging = Staging::new(0);
  let (offset3, len3) = {
    let mut store = open_store(dir.path());
    let grant = store.grant().id;
    let _ = store
      .land(
        s4_header(grant, 1, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[0]))],
        &staging,
      )
      .unwrap();
    let _ = store
      .land(
        s4_header(grant, 1, 2, 0),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[1]))],
        &staging,
      )
      .unwrap();
    let r3 = store
      .land_buffered(
        s4_header(grant, 1, 3, 0),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[2]))],
        &staging,
      )
      .unwrap();
    let _ = store
      .land_buffered(
        s4_header(grant, 1, 4, 0),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[3]))],
        &staging,
      )
      .unwrap();
    let _ = store
      .land_buffered(
        s4_header(grant, 2, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[4]))],
        &staging,
      )
      .unwrap();
    (r3.offset, r3.len)
  };
  (dir, offset3, len3)
}

/// Verifies `Store::open` enforces exact `FORMAT = 4` strict-prefix recovery when unsynced
/// buffered record 3 is lost to zeroed sectors, stale non-zero bytes, or an interior torn page
/// (`Verify::Damaged`), refusing both dependent `r4` and independent sibling `(2, 1)`.
#[test]
fn s4_power_loss_reordered_buffered_records_preserve_causal_prefix() {
  let payloads: Vec<Vec<u8>> = (1u8..=5).map(|byte| vec![byte; 24_000]).collect();
  for (label, fill_byte, interior_page_only) in [
    ("s4-r3-zeroed", 0x00u8, false),
    ("s4-r3-stale-nonzero", 0x66u8, false),
    ("s4-r3-torn-page-damaged", 0x77u8, true),
  ] {
    let (dir, offset3, len3) = s4_prepare_buffered_reordered_log(label, &payloads);
    let log_path = dir.path().join(LOG_FILE);
    let mut raw = std::fs::read(&log_path).unwrap();
    let start3 = usize::try_from(offset3).unwrap();
    let end3 = usize::try_from(offset3 + len3).unwrap();
    if interior_page_only {
      raw[start3 + 4_096..start3 + 12_288].fill(fill_byte);
    } else {
      raw[start3..end3].fill(fill_byte);
    }
    s4_write_file_bytes(&log_path, &raw);

    // Reopen 1 + Reopen 2 (idempotent): strict prefix ([1, 2], []), zero skips.
    for _ in 0..2 {
      let mut reopened = open_store(dir.path());
      assert_eq!(
        (
          s4_sequences(&mut reopened, 1),
          s4_sequences(&mut reopened, 2)
        ),
        (vec![1, 2], vec![]),
        "{label}: unsynced records after broken/damaged r3 must not survive"
      );
      assert_eq!(reopened.corrupt_rows_skipped(), 0, "{label}");
      assert_eq!(
        read_piece_whole(&mut reopened, &payloads[3]),
        None,
        "{label}"
      );
      assert_eq!(
        read_piece_whole(&mut reopened, &payloads[4]),
        None,
        "{label}"
      );
      reopened.scrub().unwrap();
    }

    // Cold rebuild from LOG_FILE alone must match identically.
    let cold_dir = ScratchDir::new(&format!("{label}-cold"));
    s4_write_file_bytes(&cold_dir.path().join(LOG_FILE), &raw);
    let mut cold = open_store(cold_dir.path());
    assert_eq!(
      (s4_sequences(&mut cold, 1), s4_sequences(&mut cold, 2)),
      (vec![1, 2], vec![]),
      "{label}: cold rebuild must match"
    );
    assert_eq!(cold.corrupt_rows_skipped(), 0, "{label}");
    cold.scrub().unwrap();
  }
}

/// S4 R3 regression (B1 creation + Rule B exact-boundary rewrite): Do:
/// (a) buffer creation `seq = 0` (`judged_over = 0`) and `seq = 1` (`judged_over = 0`), overwrite
/// `seq = 0` with stale non-zero bytes, and reopen;
/// (b) sync `[r1, r2, r3]`, capture `r3` bytes, rebuild a branch from `r1` with an equal-length
/// `r2'` (different payload, synced), and splice stale `r3` at the exact byte offset `r2'.end()`.
/// Expect: (a) recovers empty `[]` (no orphan `seq = 1`); (b) Rule B (`H_PREV_ID`) rejects stale
/// `r3` cleanly despite `r3.durable_end_at_write == r2'.end()` passing Rule A.
#[test]
fn s4_creation_loss_and_exact_length_rewrite_chain_reject_orphans() {
  let staging = Staging::new(0);
  // (a) Creation seq = 0 lost to stale non-zero bytes; seq = 1 (judged_over = 0) must not survive.
  let dir_create = ScratchDir::new("s4-r3-creation");
  let (off0, len0) = {
    let mut store = open_store(dir_create.path());
    let g = store.grant().id;
    let r0 = store
      .land_buffered(
        s4_header(g, 1, 0, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0x11u8; 4_096]))],
        &staging,
      )
      .unwrap();
    let _ = store
      .land_buffered(
        s4_header(g, 1, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0x22u8; 4_096]))],
        &staging,
      )
      .unwrap();
    (r0.offset, r0.len)
  };
  let create_log = dir_create.path().join(LOG_FILE);
  let mut create_raw = std::fs::read(&create_log).unwrap();
  create_raw[usize::try_from(off0).unwrap()..usize::try_from(off0 + len0).unwrap()].fill(0x55);
  s4_write_file_bytes(&create_log, &create_raw);
  let mut reopened_create = open_store(dir_create.path());
  assert_eq!(s4_sequences(&mut reopened_create, 1), Vec::<u64>::new());
  assert_eq!(reopened_create.corrupt_rows_skipped(), 0);
  reopened_create.scrub().unwrap();

  // (b) Exact-length post-crash rewrite: synced r3 sits at exact boundary r2'.end() with matching
  // seal and durable_end_at_write == r3.offset; only H_PREV_ID catches the branch mismatch.
  let dir_a = ScratchDir::new("s4-r3-rule-b-orig");
  let (r1_end, r2_len, r3_off, r3_bytes, prefix_r1) = {
    let mut store = open_store(dir_a.path());
    let g = store.grant().id;
    let r1 = store
      .land(
        s4_header(g, 1, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0xA1u8; 1_024]))],
        &staging,
      )
      .unwrap();
    let r2 = store
      .land(
        s4_header(g, 1, 2, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0xA2u8; 1_024]))],
        &staging,
      )
      .unwrap();
    let r3 = store
      .land(
        s4_header(g, 1, 3, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0xA3u8; 1_024]))],
        &staging,
      )
      .unwrap();
    let raw = std::fs::read(dir_a.path().join(LOG_FILE)).unwrap();
    let p1 = raw[..usize::try_from(r1.end()).unwrap()].to_vec();
    let b3 = raw[usize::try_from(r3.offset).unwrap()..usize::try_from(r3.end()).unwrap()].to_vec();
    (r1.end(), r2.len, r3.offset, b3, p1)
  };
  let dir_b = ScratchDir::new("s4-r3-rule-b-rewrite");
  s4_write_file_bytes(&dir_b.path().join(LOG_FILE), &prefix_r1);
  let r2_prime = {
    let mut store = open_store(dir_b.path());
    let g = store.grant().id;
    store
      .land(
        s4_header(g, 1, 2, 0),
        &[(SectionKind::Payload, Contents::Bytes(&[0xB2u8; 1_024]))],
        &staging,
      )
      .unwrap()
  };
  assert_eq!(r2_prime.offset, r1_end);
  assert_eq!(r2_prime.len, r2_len);
  assert_eq!(r2_prime.end(), r3_off);
  let mut spliced = std::fs::read(dir_b.path().join(LOG_FILE)).unwrap();
  spliced.extend_from_slice(&r3_bytes);
  s4_write_file_bytes(&dir_b.path().join(LOG_FILE), &spliced);

  let mut reopened_b = open_store(dir_b.path());
  assert_eq!(s4_sequences(&mut reopened_b, 1), vec![1, 2]);
  assert_eq!(reopened_b.corrupt_rows_skipped(), 0);
  assert_eq!(
    read_piece_whole(&mut reopened_b, &[0xB2u8; 1_024]).as_deref(),
    Some([0xB2u8; 1_024].as_slice())
  );
  assert_eq!(read_piece_whole(&mut reopened_b, &[0xA3u8; 1_024]), None);
  reopened_b.scrub().unwrap();
}

/// S4 R3 regression (B2 A-946 media fault with 8 KiB all-zero payload): Do: land 4 synced
/// changesets on the same repository (`judged_over = sequence - 1`) via `Store::land` where
/// record 2 carries an 8 KiB all-zero payload; flip 1 bit inside record 2's payload (Damaged)
/// and separately inside record 2's header (Broken); rebuild/reopen.
/// Expect: because record 3 proves `durable_end_at_write == r3.offset > r2.offset`, records
/// `[1, 3, 4]` survive with readable payloads and clean `scrub()`.
#[test]
fn s4_same_repo_media_fault_with_zero_payload_preserves_later_synced_changesets() {
  let staging = Staging::new(0);
  let p1 = vec![0x11u8; 2_048];
  let p2 = vec![0x00u8; 8_192];
  let p3 = vec![0x33u8; 2_048];
  let p4 = vec![0x44u8; 2_048];
  for (label, flip_offset_in_r2) in [
    ("s4-r3-b2-payload-flip", 512usize),
    ("s4-r3-b2-header-flip", 10usize),
  ] {
    let dir = ScratchDir::new(label);
    let r2_off = {
      let mut store = open_store(dir.path());
      let g = store.grant().id;
      let _ = store
        .land(
          s4_header(g, 1, 1, 0),
          &[(SectionKind::Payload, Contents::Bytes(&p1))],
          &staging,
        )
        .unwrap();
      let r2 = store
        .land(
          s4_header(g, 1, 2, 0),
          &[(SectionKind::Payload, Contents::Bytes(&p2))],
          &staging,
        )
        .unwrap();
      let _ = store
        .land(
          s4_header(g, 1, 3, 0),
          &[(SectionKind::Payload, Contents::Bytes(&p3))],
          &staging,
        )
        .unwrap();
      let _ = store
        .land(
          s4_header(g, 1, 4, 0),
          &[(SectionKind::Payload, Contents::Bytes(&p4))],
          &staging,
        )
        .unwrap();
      r2.offset
    };
    let log_path = dir.path().join(LOG_FILE);
    let mut raw = std::fs::read(&log_path).unwrap();
    let bit_pos = usize::try_from(r2_off).unwrap() + flip_offset_in_r2;
    raw[bit_pos] ^= 0x01;
    let cold_dir = ScratchDir::new(&format!("{label}-cold"));
    s4_write_file_bytes(&cold_dir.path().join(LOG_FILE), &raw);

    let mut reopened = open_store(cold_dir.path());
    assert_eq!(
      s4_sequences(&mut reopened, 1),
      vec![1, 3, 4],
      "{label}: durable synced records [3, 4] must survive 1-bit media fault in zero-payload r2"
    );
    assert_eq!(reopened.corrupt_rows_skipped(), 0, "{label}");
    assert_eq!(
      read_piece_whole(&mut reopened, &p1).as_deref(),
      Some(p1.as_slice())
    );
    assert_eq!(
      read_piece_whole(&mut reopened, &p3).as_deref(),
      Some(p3.as_slice())
    );
    assert_eq!(
      read_piece_whole(&mut reopened, &p4).as_deref(),
      Some(p4.as_slice())
    );
    reopened.scrub().unwrap();
  }
}

/// S4 R3 regression (P5 `Store::applied` after `sync` + `forget`): Do: land `(1, 1)`, commit
/// `(1, 2)` via `begin().commit_buffered()`, call `sync()` (which adopts and applies `r2`), call
/// `forget(1, 2)`, then call `applied(&r2)` and also `applied(&forged)` with a tampered identity.
/// Expect: `applied(&r2)` succeeds without resurrecting `seq = 2` (live and reopened stay `[1]`),
/// while `applied(&forged)` still refuses `LogError::Corrupt`.
#[test]
fn s4_store_applied_after_sync_and_forget_does_not_resurrect() {
  let dir = ScratchDir::new("s4-r3-p5-applied-forget");
  let staging = Staging::new(0);
  let p1 = vec![0x11u8; 512];
  let p2 = vec![0x22u8; 512];
  {
    let mut store = open_store(dir.path());
    let g = store.grant().id;
    let _ = store
      .land(
        s4_header(g, 1, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&p1))],
        &staging,
      )
      .unwrap();
    let mut app = store.begin(s4_header(g, 1, 2, 1)).unwrap();
    app.section(SectionKind::Payload, to_u64(p2.len())).unwrap();
    app.piece(&p2).unwrap();
    let r2 = app.commit_buffered().unwrap();
    assert_eq!(store.sync().unwrap(), r2.end());
    assert!(store.forget(1, 2).unwrap() > 0);
    assert_eq!(s4_sequences(&mut store, 1), vec![1]);

    // Calling applied(&r2) after sync() + forget() must NOT re-apply or resurrect seq = 2.
    store.applied(&r2).unwrap();
    assert_eq!(s4_sequences(&mut store, 1), vec![1]);

    // A forged Located inside the synced span must still fail log verification.
    let mut forged = r2;
    forged.identity[0] ^= 0xFF;
    assert!(matches!(
      store.applied(&forged),
      Err(StoreError::Log(LogError::Corrupt(_)))
    ));
    store.scrub().unwrap();
  }
  let mut reopened = open_store(dir.path());
  assert_eq!(s4_sequences(&mut reopened, 1), vec![1]);
  assert_eq!(read_piece_whole(&mut reopened, &p2), None);
  reopened.scrub().unwrap();
}

/// S4 R2 regression (Claude B2): Do: `land_buffered(1, 1)` then `forget(1, 1)`, followed by
/// `sync()` and reopen.
/// Expect: `forget(1, 1)` syncs and removes the buffered changeset (`Ok(3)`), `changesets(1)` is
/// empty both live and after reopen, and `sync()` never resurrects `(1, 1)`.
#[test]
fn s4_forget_of_buffered_landing_syncs_and_never_resurrects() {
  let dir = ScratchDir::new("s4-r2-b2-forget");
  let staging = Staging::new(0);
  {
    let mut store = open_store(dir.path());
    let grant = store.grant().id;
    let sections = [
      (SectionKind::Record, Contents::Bytes(b"refs")),
      (SectionKind::Payload, Contents::Bytes(b"payload-one")),
    ];
    let r1 = store
      .land_buffered(s4_header(grant, 1, 1, 0), &sections, &staging)
      .unwrap();
    assert_eq!(store.forget(1, 1).unwrap(), 3);
    assert_eq!(store.buffered_landings_pending(), 0);
    assert_eq!(store.buffered_landings_synced(), 1);
    assert_eq!(store.sync().unwrap(), r1.end());
    assert!(store.changesets(1, 0, 16).unwrap().is_empty());
    store.scrub().unwrap();
  }
  let mut reopened = open_store(dir.path());
  assert!(reopened.changesets(1, 0, 16).unwrap().is_empty());
  reopened.scrub().unwrap();
}

/// S4 R2 regression (Gemini B1): Do: exercise (1A) `land_buffered` -> `begin().commit()` ->
/// `applied()` -> `checkpoint()` -> reopen, (1B) `begin().commit_buffered()` -> `land_buffered()`
/// -> `sync()` -> `checkpoint()` -> reopen, and (1C) `applied()` on an unsynced buffered record.
/// Expect: (1A) reopens cleanly with `[1, 2, 3]` and `scrub() == Ok(())`; (1B) adopts `seq=1` so
/// reopen sees `[1, 2]` and `p1` readable; (1C) refuses `OutOfOrder`.
#[test]
fn s4_begin_commit_and_commit_buffered_stay_unified_with_pending_buffered() {
  let staging = Staging::new(0);
  let p0 = vec![0x10u8; 1_024];
  let p1 = vec![0x21u8; 1_024];
  let p2 = vec![0x32u8; 1_024];

  // 1A: land_buffered -> begin().commit() -> applied() -> checkpoint() -> reopen.
  let dir_a = ScratchDir::new("s4-r2-b1a-begin");
  {
    let mut store = open_store(dir_a.path());
    let g = store.grant().id;
    let _ = store
      .land(
        s4_header(g, 1, 1, 0),
        &[(SectionKind::Payload, Contents::Bytes(&p0))],
        &staging,
      )
      .unwrap();
    let _ = store
      .land_buffered(
        s4_header(g, 1, 2, 0),
        &[(SectionKind::Payload, Contents::Bytes(&p1))],
        &staging,
      )
      .unwrap();
    let mut app = store.begin(s4_header(g, 1, 3, 1)).unwrap();
    app.section(SectionKind::Payload, to_u64(p2.len())).unwrap();
    app.piece(&p2).unwrap();
    let r2 = app.commit().unwrap();
    store.applied(&r2).unwrap();
    store.checkpoint().unwrap();
  }
  let mut reopened_a = open_store(dir_a.path());
  let seqs_a: Vec<u64> = reopened_a
    .changesets(1, 0, 10)
    .unwrap()
    .into_iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(seqs_a, vec![1, 2, 3]);
  reopened_a.scrub().unwrap();

  // 1B + 1C: begin().commit_buffered() -> applied() refused -> land_buffered() -> sync() -> reopen.
  let dir_b = ScratchDir::new("s4-r2-b1b-commit-buf");
  {
    let mut store = open_store(dir_b.path());
    let g = store.grant().id;
    let mut app = store.begin(s4_header(g, 1, 1, 1)).unwrap();
    app.section(SectionKind::Payload, to_u64(p1.len())).unwrap();
    app.piece(&p1).unwrap();
    let r1 = app.commit_buffered().unwrap();
    assert!(matches!(
      store.applied(&r1),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    let r2 = store
      .land_buffered(
        s4_header(g, 1, 2, 0),
        &[(SectionKind::Payload, Contents::Bytes(&p2))],
        &staging,
      )
      .unwrap();
    assert_eq!(store.sync().unwrap(), r2.end());
    store.checkpoint().unwrap();
  }
  let mut reopened_b = open_store(dir_b.path());
  let seqs_b: Vec<u64> = reopened_b
    .changesets(1, 0, 10)
    .unwrap()
    .into_iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(seqs_b, vec![1, 2]);
  assert_eq!(
    read_piece_whole(&mut reopened_b, &p1).as_deref(),
    Some(p1.as_slice())
  );
  reopened_b.scrub().unwrap();
}

/// S4 R2 regression (Claude S1 + Gemini B3): Do: (a) open a store with `Sizing::memory = 64 KiB`
/// and `Sizing::disk = 32 MiB` and push buffered landings carrying 50 `TextEntry`s each; (b) on a
/// tight-extent store (`64 * 8 KiB` extents, `Sizing::memory = 512 KiB`), buffer a multi-landing
/// batch on twin stores and compare `sync() + land()` vs direct `land()` over the same state.
/// Expect: (a) refuses with `LimitExceeded(BUFFERED_LANDINGS)` well under 200 landings; (b) direct
/// `land()` succeeds identically to `sync() + land()` via per-entry `commit_to_base_with_fold`.
#[test]
fn s4_pending_buffered_respects_sizing_memory_and_tight_sync_land_folds() {
  let staging = Staging::new(0);
  let payload = vec![0x5Au8; 64];

  // (a) Sizing::memory = 64 KiB strictly bounds PendingBuffered despite 32 MiB disk allowance.
  let dir_mem = ScratchDir::new("s4-r2-s1-mem-bound");
  let mut store_mem = try_open_store_with(
    dir_mem.path(),
    Sizing {
      memory: 64 << 10,
      disk: 32 << 20,
      extent_bytes: 16 << 10,
      fanout: 4,
    },
  )
  .unwrap();
  let g = store_mem.grant().id;
  let mut refused = None;
  for seq in 1u64..=200 {
    let txt = s4_many_texts(seq, &payload, 50, "mem");
    if let Err(err) = store_mem.land_buffered(
      s4_header(g, 1, seq, 0),
      &[
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&txt)),
      ],
      &staging,
    ) {
      refused = Some((seq, err));
      break;
    }
  }
  assert!(
    matches!(
      refused,
      Some((
        seq,
        StoreError::Engine(mantle_engine::error::Error::LimitExceeded {
          what: super::BUFFERED_LANDINGS,
          limit: 65_536,
        })
      )) if seq < 32
    ),
    "expected early Sizing::memory refusal, got {refused:?}"
  );

  // (b) Tight-extent store: direct land() after buffered batch folds just like sync() + land().
  let tight_sizing = Sizing {
    memory: 512 << 10,
    disk: 64 * (8 << 10),
    extent_bytes: 8 << 10,
    fanout: 4,
  };
  let dir_t1 = ScratchDir::new("s4-r2-b3-twin1");
  let dir_t2 = ScratchDir::new("s4-r2-b3-twin2");
  let mut s1 = try_open_store_with(dir_t1.path(), tight_sizing).unwrap();
  let mut s2 = try_open_store_with(dir_t2.path(), tight_sizing).unwrap();
  let (g1, g2) = (s1.grant().id, s2.grant().id);
  let pad = "a".repeat(96);
  for step in 1u64..=40 {
    let mut body = vec![0u8; 64];
    body[..8].copy_from_slice(&step.to_le_bytes());
    let txt = s4_many_texts(step, &body, 15, &pad);
    let secs = [
      (SectionKind::Payload, Contents::Bytes(&body)),
      (SectionKind::Texts, Contents::Bytes(&txt)),
    ];
    s1.land_buffered(s4_header(g1, 100, step, 0), &secs, &staging)
      .unwrap();
    s2.land_buffered(s4_header(g2, 100, step, 0), &secs, &staging)
      .unwrap();
  }
  let repo_b = [(SectionKind::Payload, Contents::Bytes(&[0xEEu8; 32]))];
  s1.sync().unwrap();
  s1.land(s4_header(g1, 200, 1, 0), &repo_b, &staging)
    .unwrap();
  s2.land(s4_header(g2, 200, 1, 0), &repo_b, &staging)
    .unwrap();
  assert_eq!(s2.buffered_landings_pending(), 0);
  assert_eq!(s2.buffered_landings_synced(), 40);
  s2.scrub().unwrap();
}

/// Reads all bytes of `path` via `OpenOptions` (no `std::fs::read` allow required).
fn s4_read_file_bytes(path: &Path) -> Vec<u8> {
  use std::io::Read;
  let mut file = std::fs::OpenOptions::new().read(true).open(path).unwrap();
  let mut out = Vec::new();
  file.read_to_end(&mut out).unwrap();
  out
}

/// Builds a real store with `r1` sync, `r2..=r5` `land_buffered` + `sync()`, and optional `r6`
/// sync, returning `(log_bytes, rows_bytes_at_r2_midbatch_checkpoint, located_records, payloads)`.
fn s4_r3_seed_store_midbatch(
  label: &str,
  with_r6: bool,
) -> (Vec<u8>, Vec<u8>, Vec<crate::log::Located>, Vec<Vec<u8>>) {
  let dir = ScratchDir::new(label);
  let staging = Staging::new(1 << 20);
  let payloads: Vec<Vec<u8>> = (1u8..=6)
    .map(|seq| pattern_bytes(3_000, seq.wrapping_mul(17), 7))
    .collect();
  let mut located = Vec::new();
  let seal;
  {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    seal = store.log.seal();
    let r1 = store
      .land(
        s4_header(gid, 1, 1, 1),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[0]))],
        &staging,
      )
      .unwrap();
    located.push(r1);
    for seq in 2u64..=5 {
      let body = &payloads[usize::try_from(seq - 1).unwrap()];
      let r = store
        .land_buffered(
          s4_header(gid, 1, seq, 1),
          &[(SectionKind::Payload, Contents::Bytes(body))],
          &staging,
        )
        .unwrap();
      located.push(r);
    }
    store.sync().unwrap();
    if with_r6 {
      let r6 = store
        .land(
          s4_header(gid, 1, 6, 1),
          &[(SectionKind::Payload, Contents::Bytes(&payloads[5]))],
          &staging,
        )
        .unwrap();
      located.push(r6);
    }
  }
  let log_bytes = s4_read_file_bytes(&dir.path().join(LOG_FILE));
  // Build a mid-batch `rows` checkpoint at `r2.end()` (as `drain_pending_entries` + `checkpoint()`
  // produces when an apply fails mid-batch) containing `S`, `A(r2)`, and `r1..=r2` indexed rows.
  let r1 = located[0];
  let r2 = located[1];
  let log_sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    801,
  )
  .unwrap();
  log_sim.write_all_at(&log_bytes, 0).unwrap();
  log_sim.sync_data().unwrap();
  let rows_bytes = build_real_rows_image(&format!("{label}-mid-rows"), Some(r2.end()), |db| {
    db.put(&[SEAL_ROW], &seal).unwrap();
    db.put(&[super::CONTENTS], &[]).unwrap();
    db.put(&[super::BLOCK_DIGESTS], &[]).unwrap();
    let mut val = Vec::new();
    let mut buf = Vec::new();
    let mut skipped = 0u64;
    let mut idx = super::StoreIndexState::default();
    for rec in [r1, r2] {
      super::put_rows_from_log(
        db,
        &log_sim,
        (r2.end(), &seal, mantle_engine::store::MIN_PAGE),
        &rec,
        (&mut val, &mut buf),
        None,
        (&mut skipped, &mut idx),
      )
      .unwrap();
    }
  });
  (log_bytes, rows_bytes, located, payloads)
}

/// Reopens a store from `(log_bytes, optional rows_bytes)` after flipping the bits at `flips`,
/// asserting recovered sequences, exact payload readback for every surviving record, and `scrub`.
fn s4_r3_assert_store_recovery(
  label: &str,
  log_bytes: &[u8],
  rows_bytes: Option<&[u8]>,
  flips: &[u64],
  expected_seqs: &[u64],
  payloads: &[Vec<u8>],
) {
  let dir = ScratchDir::new(label);
  let mut faulted = log_bytes.to_vec();
  for &at in flips {
    faulted[usize::try_from(at).unwrap()] ^= 0x01;
  }
  s4_write_file_bytes(&dir.path().join(LOG_FILE), &faulted);
  if let Some(rows) = rows_bytes {
    s4_write_file_bytes(&dir.path().join(ROWS_FILE), rows);
  }
  let mut store = open_store(dir.path());
  let got_seqs: Vec<u64> = store
    .changesets(1, 0, 16)
    .unwrap()
    .iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(got_seqs, expected_seqs, "{label}");
  for &seq in expected_seqs {
    let body = &payloads[usize::try_from(seq - 1).unwrap()];
    assert_eq!(
      read_piece_whole(&mut store, body).as_deref(),
      Some(body.as_slice()),
      "{label}: payload mismatch for seq={seq}"
    );
  }
  store.scrub().unwrap();
}

/// S4 R3 end-to-end Store oracle (P2 / P3 / P4): Do: exercise real `Store::open` + `Store::scrub`
/// over (a) a mid-batch persisted `ANCHOR_ROW` checkpoint (`r2.end()`) with 1-bit flips in `r3`'s
/// header, `r2`'s trailer, AND BOTH simultaneously (both with `r6` and with `r2..r5` as the tail
/// batch), and (b) a tail synced buffered batch (`r1` sync, `r2..r5` `land_buffered` + `sync()`)
/// with `rows` rebuilt from the log after 1-bit flips in `r3`'s payload or header.
/// Expect: every durable record past the fault survives with verified payload bytes and clean
/// `Store::scrub()`.
#[test]
fn s4_r3_store_midbatch_checkpoint_anchor_and_tail_batch_media_faults() {
  let (log_r6, rows_r6, locs_r6, payloads_r6) = s4_r3_seed_store_midbatch("s4-r3-mb-r6", true);
  let (r2, r3) = (locs_r6[1], locs_r6[2]);
  let hdr_bit = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let trl_bit = r2.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;

  s4_r3_assert_store_recovery(
    "s4-r3-mb-r6-hdr",
    &log_r6,
    Some(&rows_r6),
    &[hdr_bit],
    &[1, 2, 4, 5, 6],
    &payloads_r6,
  );
  s4_r3_assert_store_recovery(
    "s4-r3-mb-r6-trl",
    &log_r6,
    Some(&rows_r6),
    &[trl_bit],
    &[1, 2, 3, 4, 5, 6],
    &payloads_r6,
  );
  s4_r3_assert_store_recovery(
    "s4-r3-mb-r6-both",
    &log_r6,
    Some(&rows_r6),
    &[trl_bit, hdr_bit],
    &[1, 2, 4, 5, 6],
    &payloads_r6,
  );

  let (log_eof, rows_eof, locs_eof, payloads_eof) =
    s4_r3_seed_store_midbatch("s4-r3-mb-eof", false);
  let (r2_e, r3_e) = (locs_eof[1], locs_eof[2]);
  let hdr_e = r3_e.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let pay_e = r3_e.end() - 200;
  let trl_e = r2_e.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;

  s4_r3_assert_store_recovery(
    "s4-r3-mb-eof-hdr",
    &log_eof,
    Some(&rows_eof),
    &[hdr_e],
    &[1, 2, 4, 5],
    &payloads_eof,
  );
  s4_r3_assert_store_recovery(
    "s4-r3-mb-eof-both",
    &log_eof,
    Some(&rows_eof),
    &[trl_e, hdr_e],
    &[1, 2, 4, 5],
    &payloads_eof,
  );
  s4_r3_assert_store_recovery(
    "s4-r3-tail-pay",
    &log_eof,
    None,
    &[pay_e],
    &[1, 2, 4, 5],
    &payloads_eof,
  );
  s4_r3_assert_store_recovery(
    "s4-r3-tail-hdr",
    &log_eof,
    None,
    &[hdr_e],
    &[1, 2, 4, 5],
    &payloads_eof,
  );
}

/// Runs one `stale_fence_hole_store` power-loss variant (`zero_five_prime = false` restores
/// pre-session-2 bytes over `5'`, `true` zeroes `5'`), asserting `Store::open` recovers
/// `[1, 2, 3, 4]` with zero hole and clean `Store::scrub()`.
fn s4_r4_assert_stale_fence_store_variant(label: &str, zero_five_prime: bool) {
  let dir = ScratchDir::new(label);
  let staging = Staging::new(1 << 20);
  let p1 = pattern_bytes(2_000, 11, 3);
  let p2 = pattern_bytes(2_000, 22, 3);
  let p3 = pattern_bytes(2_000, 33, 3);
  let p4 = pattern_bytes(2_000, 44, 3);
  let p5 = pattern_bytes(40_000, 55, 5);
  let (r5_offset, fence_at) = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    store
      .land(
        s4_header(gid, 1, 1, 1),
        &[(SectionKind::Payload, Contents::Bytes(&p1))],
        &staging,
      )
      .unwrap();
    for (seq, body) in [(2, &p2), (3, &p3), (4, &p4)] {
      store
        .land_buffered(
          s4_header(gid, 1, seq, 1),
          &[(SectionKind::Payload, Contents::Bytes(body))],
          &staging,
        )
        .unwrap();
    }
    let r5 = store
      .land_buffered(
        s4_header(gid, 1, 5, 1),
        &[(SectionKind::Payload, Contents::Bytes(&p5))],
        &staging,
      )
      .unwrap();
    let fence = store.sync().unwrap();
    (r5.offset, fence)
  };

  let log_path = dir.path().join(LOG_FILE);
  let mut before_s2 = s4_read_file_bytes(&log_path);
  let flip_at = usize::try_from(r5_offset).unwrap() + HEADER_BYTES / 2;
  before_s2[flip_at] ^= 0x01;
  s4_write_file_bytes(&log_path, &before_s2);

  let (a_offset, a_len) = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    let seqs2: Vec<u64> = store
      .changesets(1, 0, 16)
      .unwrap()
      .iter()
      .map(|row| row.sequence)
      .collect();
    assert_eq!(seqs2, vec![1, 2, 3, 4], "{label}: session2 open");
    assert_eq!(store.durable_end(), r5_offset);
    let a = store
      .land_buffered(
        s4_header(gid, 1, 5, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x5Au8; 5_000]))],
        &staging,
      )
      .unwrap();
    let b = store
      .land_buffered(
        s4_header(gid, 1, 6, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x66u8; 1_000]))],
        &staging,
      )
      .unwrap();
    assert!(b.end() < fence_at);
    (a.offset, a.len)
  };

  let mut after_loss = s4_read_file_bytes(&log_path);
  let from = usize::try_from(a_offset).unwrap();
  let to = from + usize::try_from(a_len).unwrap();
  if zero_five_prime {
    after_loss[from..to].fill(0);
  } else {
    after_loss[from..to].copy_from_slice(&before_s2[from..to]);
  }
  s4_write_file_bytes(&log_path, &after_loss);

  let mut store = open_store(dir.path());
  let seqs3: Vec<u64> = store
    .changesets(1, 0, 16)
    .unwrap()
    .iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(
    seqs3,
    vec![1, 2, 3, 4],
    "{label}: stale fence must never admit seq 6 without seq 5"
  );
  assert_eq!(store.durable_end(), r5_offset);
  store.scrub().unwrap();
}

/// S4 R4 Store-level regression (P2 — `stale_fence_hole_store`): Do: sync `1`, buffer `2..=5`
/// (`5` is 40 KiB) + `Store::sync()`, flip 1 bit in `5`'s header, reopen in Session 2 (ending at
/// `5.offset < F`), append unsynced `5'` (5 KiB) and `6'` (1 KiB) ending before `F`, simulate
/// power loss losing `5'` (both restored to pre-session-2 bytes and zeroed) while `6'` persists.
/// Expect: Session 3 `Store::open` returns `[1, 2, 3, 4]` (never `[1, 2, 3, 4, 6]`), `durable_end`
/// stays at `5.offset`, and `Store::scrub()` returns `Ok(())`.
#[test]
fn s4_r4_store_stale_fence_never_admits_power_loss_hole() {
  s4_r4_assert_stale_fence_store_variant("s4-r4-stale-restore", false);
  s4_r4_assert_stale_fence_store_variant("s4-r4-stale-zero", true);
}

/// S4 R4 Store-level regression (P3 — `sync_land_closes_batch_store`): Do: `land(1)`,
/// `land_buffered(2..=4)`, and close the pending batch with synchronous `land(5)` (asserting
/// `landing_sync_barriers == 2`, zero extra barrier), then flip 1 bit in `3`'s header or payload
/// and reopen both with `rows` kept and with `rows` removed (full log rebuild).
/// Expect: every reopen recovers `[1, 2, 4, 5]` with exact payload readback and clean `scrub()`.
#[test]
fn s4_r4_store_sync_land_closing_buffered_batch_survives_media_fault() {
  let dir = ScratchDir::new("s4-r4-sync-closes-seed");
  let staging = Staging::new(1 << 20);
  let payloads: Vec<Vec<u8>> = (1u8..=5)
    .map(|seq| pattern_bytes(2_500, seq.wrapping_mul(19), 5))
    .collect();
  let r3 = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    store
      .land(
        s4_header(gid, 1, 1, 1),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[0]))],
        &staging,
      )
      .unwrap();
    let mut r3_loc = None;
    for seq in 2u64..=4 {
      let body = &payloads[usize::try_from(seq - 1).unwrap()];
      let loc = store
        .land_buffered(
          s4_header(gid, 1, seq, 1),
          &[(SectionKind::Payload, Contents::Bytes(body))],
          &staging,
        )
        .unwrap();
      if seq == 3 {
        r3_loc = Some(loc);
      }
    }
    store
      .land(
        s4_header(gid, 1, 5, 1),
        &[(SectionKind::Payload, Contents::Bytes(&payloads[4]))],
        &staging,
      )
      .unwrap();
    assert_eq!(store.buffered_landings_pending(), 0);
    assert_eq!(store.buffered_landings_synced(), 3);
    assert_eq!(
      store.log_sync_barriers() - store.preamble_sync_barriers(),
      2
    );
    r3_loc.unwrap()
  };

  let log_bytes = s4_read_file_bytes(&dir.path().join(LOG_FILE));
  let rows_bytes = s4_read_file_bytes(&dir.path().join(ROWS_FILE));
  let hdr_bit = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let pay_bit = r3.offset + r3.len / 2;

  for (label, rows, flip) in [
    (
      "s4-r4-sync-close-hdr-rows",
      Some(rows_bytes.as_slice()),
      hdr_bit,
    ),
    ("s4-r4-sync-close-hdr-rebuild", None, hdr_bit),
    (
      "s4-r4-sync-close-pay-rows",
      Some(rows_bytes.as_slice()),
      pay_bit,
    ),
    ("s4-r4-sync-close-pay-rebuild", None, pay_bit),
  ] {
    s4_r3_assert_store_recovery(label, &log_bytes, rows, &[flip], &[1, 2, 4, 5], &payloads);
  }
}

/// Seeds a real store with `1` sync, `2..=5` buffered (`5` is 40 KiB), `Store::sync()` -> `F1`,
/// and unsynced buffered `6` and `7`, returning `(r5.offset, r6.offset, F1)`.
fn s4_r5_seed_stale_record_store(dir: &Path, staging: &Staging) -> (u64, u64, u64) {
  let mut store = open_store(dir);
  let gid = store.grant().id;
  let p1 = pattern_bytes(2_000, 11, 3);
  store
    .land(
      s4_header(gid, 1, 1, 1),
      &[(SectionKind::Payload, Contents::Bytes(&p1))],
      staging,
    )
    .unwrap();
  for seq in 2u64..=4 {
    let body = pattern_bytes(2_000, u8::try_from(seq * 11).unwrap(), 3);
    store
      .land_buffered(
        s4_header(gid, 1, seq, 1),
        &[(SectionKind::Payload, Contents::Bytes(&body))],
        staging,
      )
      .unwrap();
  }
  let p5 = pattern_bytes(40_000, 55, 5);
  let r5 = store
    .land_buffered(
      s4_header(gid, 1, 5, 1),
      &[(SectionKind::Payload, Contents::Bytes(&p5))],
      staging,
    )
    .unwrap();
  let f1 = store.sync().unwrap();
  let p6 = pattern_bytes(2_000, 66, 3);
  let r6 = store
    .land_buffered(
      s4_header(gid, 1, 6, 1),
      &[(SectionKind::Payload, Contents::Bytes(&p6))],
      staging,
    )
    .unwrap();
  let p7 = pattern_bytes(2_000, 77, 3);
  store
    .land_buffered(
      s4_header(gid, 1, 7, 1),
      &[(SectionKind::Payload, Contents::Bytes(&p7))],
      staging,
    )
    .unwrap();
  (r5.offset, r6.offset, f1)
}

/// S4 R5 Store-level regression (P2 / P4 — `stale_record_hole_store` + read-only `scrub()`): Do:
/// land `1` sync, `2..=5` buffered (`5` is 40 KiB), `Store::sync()` -> `F1`, and unsynced buffered
/// `6` and `7`; flip 1 bit in `5`'s and `6`'s headers; verify read-only `Store::open` + `scrub()`
/// never mutates `LOG_FILE`; then open Session 2, land unsynced `5'` and `6'` ending before `F1`,
/// simulate power loss restoring `5'` only, and reopen Session 3.
/// Expect: read-only open + `scrub()` leaves `LOG_FILE` byte-identical with 0 log sync barriers;
/// first Session-2 append clears the stale tail once (`log_sync_barriers == 1`, unchanged on `6'`);
/// Session 3 recovers strictly `[1, 2, 3, 4]` at `r5.offset` with `scrub() == Ok(())`.
#[test]
fn s4_r5_store_stale_record_cleared_before_append_and_scrub_is_readonly() {
  let dir = ScratchDir::new("s4-r5-stale-record");
  let staging = Staging::new(1 << 20);
  let (r5_offset, r6_offset, f1) = s4_r5_seed_stale_record_store(dir.path(), &staging);

  let log_path = dir.path().join(LOG_FILE);
  let mut before_s2 = s4_read_file_bytes(&log_path);
  for offset in [r5_offset, r6_offset] {
    let flip = usize::try_from(offset).unwrap() + HEADER_BYTES / 2;
    before_s2[flip] ^= 0x01;
  }
  s4_write_file_bytes(&log_path, &before_s2);

  // Read-only open + scrub must never mutate LOG_FILE or invoke sync_data on LOG_FILE.
  {
    let mut ro = open_store(dir.path());
    let seqs: Vec<u64> = ro
      .changesets(1, 0, 16)
      .unwrap()
      .iter()
      .map(|row| row.sequence)
      .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4]);
    assert_eq!((ro.durable_end(), ro.log_sync_barriers()), (r5_offset, 0));
    ro.scrub().unwrap();
  }
  assert_eq!(s4_read_file_bytes(&log_path), before_s2);

  // Session 2: first append durably zeroes the stale tail once; second buffered append does 0 syncs.
  let (a_offset, a_len) = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    let a = store
      .land_buffered(
        s4_header(gid, 1, 5, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x5Au8; 5_000]))],
        &staging,
      )
      .unwrap();
    assert_eq!(store.log_sync_barriers(), 1);
    let b = store
      .land_buffered(
        s4_header(gid, 1, 6, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x66u8; 1_000]))],
        &staging,
      )
      .unwrap();
    assert_eq!(store.log_sync_barriers(), 1);
    assert!(b.end() < f1);
    (a.offset, a.len)
  };

  let mut after_loss = s4_read_file_bytes(&log_path);
  let from = usize::try_from(a_offset).unwrap();
  let to = from + usize::try_from(a_len).unwrap();
  after_loss[from..to].copy_from_slice(&before_s2[from..to]);
  s4_write_file_bytes(&log_path, &after_loss);

  let mut store3 = open_store(dir.path());
  let seqs3: Vec<u64> = store3
    .changesets(1, 0, 16)
    .unwrap()
    .iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(seqs3, vec![1, 2, 3, 4]);
  assert_eq!(store3.durable_end(), r5_offset);
  store3.scrub().unwrap();
}

/// Verifies clean `Store::open` after `Store::sync()` (with or without `checkpoint()`) performs 0
/// extra `sync_data` barriers on open, `sync()`, and `land_buffered()`, and 1 on final `sync()`.
fn s4_r5_assert_clean_store_reopen(label: &str, checkpoint_before_reopen: bool) {
  let dir = ScratchDir::new(label);
  let staging = Staging::new(1 << 20);
  let synced_end = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    store
      .land(
        s4_header(gid, 1, 1, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x11u8; 2_000]))],
        &staging,
      )
      .unwrap();
    for seq in 2u64..=4 {
      store
        .land_buffered(
          s4_header(gid, 1, seq, 1),
          &[(SectionKind::Payload, Contents::Bytes(&[0x22u8; 2_000]))],
          &staging,
        )
        .unwrap();
    }
    let end = store.sync().unwrap();
    if checkpoint_before_reopen {
      store.checkpoint().unwrap();
    }
    end
  };

  let next_end = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    assert_eq!(
      (store.durable_end(), store.log_sync_barriers()),
      (synced_end, 0)
    );
    assert_eq!(store.sync().unwrap(), synced_end);
    assert_eq!(store.log_sync_barriers(), 0);
    let r5 = store
      .land_buffered(
        s4_header(gid, 1, 5, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x55u8; 2_000]))],
        &staging,
      )
      .unwrap();
    assert_eq!((r5.offset, store.log_sync_barriers()), (synced_end, 0));
    let end = store.sync().unwrap();
    assert_eq!((end, store.log_sync_barriers()), (r5.end(), 1));
    end
  };

  let mut verify = open_store(dir.path());
  let seqs: Vec<u64> = verify
    .changesets(1, 0, 16)
    .unwrap()
    .iter()
    .map(|row| row.sequence)
    .collect();
  assert_eq!(
    (seqs, verify.durable_end()),
    (vec![1, 2, 3, 4, 5], next_end)
  );
  verify.scrub().unwrap();
}

/// S4 R5 Store-level performance invariant: Do: reopen a cleanly synced buffered store both with
/// and without a preceding `Store::checkpoint()`, call `sync()`, append `land_buffered(5)`, and
/// call `sync()`.
/// Expect: 0 log `sync_data` barriers on open, idle `sync()`, and `land_buffered(5)`, and exactly
/// 1 barrier on batch `sync()`, reopening cleanly to `[1, 2, 3, 4, 5]` with `scrub() == Ok(())`.
#[test]
fn s4_r5_store_clean_reopen_after_sync_has_zero_extra_sync_barriers() {
  s4_r5_assert_clean_store_reopen("s4-r5-clean-unckpt", false);
  s4_r5_assert_clean_store_reopen("s4-r5-clean-ckpt", true);
}

/// S4 R5 Store-level regression (P3 — `tail_double_fault_drop`): Do: `land(1)`,
/// `land_buffered(2..=5)`, `Store::sync()`, then flip 1 bit in both `3`'s header and `5`'s header
/// and reopen both with `rows` kept and with `rows` removed.
/// Expect: both reopens recover `[1, 2, 4]` with exact payload readback and clean `Store::scrub()`.
#[test]
fn s4_r5_store_tail_batch_double_fault_recovers_intact_records() {
  let (log_bytes, rows_bytes, locs, payloads) =
    s4_r3_seed_store_midbatch("s4-r5-tail-dbl-seed", false);
  let (r3, r5) = (locs[2], locs[4]);
  let flips = [
    r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
    r5.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
  ];
  s4_r3_assert_store_recovery(
    "s4-r5-tail-dbl-rows",
    &log_bytes,
    Some(&rows_bytes),
    &flips,
    &[1, 2, 4],
    &payloads,
  );
  s4_r3_assert_store_recovery(
    "s4-r5-tail-dbl-rebuild",
    &log_bytes,
    None,
    &flips,
    &[1, 2, 4],
    &payloads,
  );
}

/// Opens `dir` read-only, verifies `changesets()` and `scrub()` leave `LOG_FILE` byte-identical
/// with `0` log sync barriers, and returns the opened `Store`.
fn s4_r6_open_readonly_checked(dir: &Path, expected_seqs: &[u64]) -> Store {
  let log_path = dir.join(LOG_FILE);
  let before = s4_read_file_bytes(&log_path);
  let mut store = open_store(dir);
  assert_eq!(s4_sequences(&mut store, 1), expected_seqs);
  assert_eq!(store.log_sync_barriers(), 0);
  store.scrub().unwrap();
  assert_eq!(store.log_sync_barriers(), 0);
  assert_eq!(s4_read_file_bytes(&log_path), before);
  store
}

/// Reopens `dir` cleanly (`0` barriers on open, `scrub()`, idle `sync()`, and `land_buffered()`),
/// lands `next_seq` with `payload`, and asserts `1` barrier on batch `Store::sync()`, returning
/// the new durable end.
fn s4_r6_assert_clean_reopen_and_land(
  dir: &Path,
  expected_seqs: &[u64],
  expected_end: u64,
  next_seq: u64,
  payload: &[u8],
  staging: &Staging,
) -> u64 {
  let mut store = s4_r6_open_readonly_checked(dir, expected_seqs);
  let gid = store.grant().id;
  assert_eq!(store.durable_end(), expected_end);
  assert_eq!(store.sync().unwrap(), expected_end);
  assert_eq!(store.log_sync_barriers(), 0);
  let landed = store
    .land_buffered(
      s4_header(gid, 1, next_seq, 1),
      &[(SectionKind::Payload, Contents::Bytes(payload))],
      staging,
    )
    .unwrap();
  assert_eq!(
    (landed.offset, store.log_sync_barriers()),
    (expected_end, 0)
  );
  assert_eq!(store.sync().unwrap(), landed.end());
  assert_eq!(store.log_sync_barriers(), 1);
  landed.end()
}

/// Corrupts the final byte of `LOG_FILE` in `dir` to a non-zero value and asserts that reopening
/// stays read-only while the first `land_buffered()` pays `1` clearing barrier before the batch
/// `Store::sync()` barrier (`2` total).
fn s4_r6_assert_partial_tail_clears_before_write(
  dir: &Path,
  expected_seqs: &[u64],
  next_seq: u64,
  staging: &Staging,
) {
  let log_path = dir.join(LOG_FILE);
  let mut partial = s4_read_file_bytes(&log_path);
  let last = partial.len() - 1;
  partial[last] = 0x42;
  s4_write_file_bytes(&log_path, &partial);

  let mut store = s4_r6_open_readonly_checked(dir, expected_seqs);
  let gid = store.grant().id;
  let landed = store
    .land_buffered(
      s4_header(gid, 1, next_seq, 1),
      &[(SectionKind::Payload, Contents::Bytes(&[0xAAu8; 64]))],
      staging,
    )
    .unwrap();
  assert_eq!(store.log_sync_barriers(), 1);
  assert_eq!(store.sync().unwrap(), landed.end());
  assert_eq!(store.log_sync_barriers(), 2);
}

/// Verifies the cleared 48-byte stale-fence case at the `Store` level: corrupting 1 byte of the
/// EOF `SLSF` fence clears once (`1` barrier -> 48 zero bytes), and reopening pays `0` on idle
/// `Store::sync()` and `1` on `land_buffered + Store::sync()`.
fn s4_r6_assert_store_cleared_stale_fence(staging: &Staging) {
  let dir = ScratchDir::new("s4-r6-cleared-fence");
  let log_path = dir.path().join(LOG_FILE);
  let synced_end = {
    let mut store = open_store(dir.path());
    let gid = store.grant().id;
    store
      .land(
        s4_header(gid, 1, 1, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x11u8; 1_024]))],
        staging,
      )
      .unwrap();
    store
      .land_buffered(
        s4_header(gid, 1, 2, 1),
        &[(SectionKind::Payload, Contents::Bytes(&[0x22u8; 1_024]))],
        staging,
      )
      .unwrap();
    store.sync().unwrap()
  };

  let mut corrupt = s4_read_file_bytes(&log_path);
  assert_eq!(
    u64::try_from(corrupt.len()).unwrap(),
    synced_end + u64::try_from(crate::log::SYNC_FENCE_BYTES).unwrap()
  );
  let last = corrupt.len() - 1;
  corrupt[last] ^= 0x01;
  s4_write_file_bytes(&log_path, &corrupt);

  // Session 2 clears the 48-byte stale fence once.
  {
    let mut store2 = s4_r6_open_readonly_checked(dir.path(), &[1, 2]);
    assert_eq!(store2.sync().unwrap(), synced_end);
    assert_eq!(store2.log_sync_barriers(), 1);
  }
  let cleared = s4_read_file_bytes(&log_path);
  assert_eq!(cleared.len(), corrupt.len());
  assert!(
    cleared[usize::try_from(synced_end).unwrap()..]
      .iter()
      .all(|b| *b == 0)
  );

  // Session 3 reopens the all-zero 48-byte tail with 0 idle barriers and 1 batch barrier.
  let _ =
    s4_r6_assert_clean_reopen_and_land(dir.path(), &[1, 2], synced_end, 3, &[0x33u8; 128], staging);
}

/// S4 R6 Store-level polish (P3 — `restale_store`): Do: seed a faulted stale post-cut tail, clear
/// it once via idle `Store::sync()`, then reopen across three sessions (exercising both all-zero
/// `[end, len)` and subsequent `bound SLSF + all-zero [fence_end, len)`), check a single non-zero
/// byte left in `[end, len)` still clears durably before write, and check the cleared 48-byte
/// stale-fence case.
/// Expect: every `Store::open` + `changesets()` + `scrub()` leaves `LOG_FILE` byte-identical with
/// `0` barriers; every session after the finished clear pays `0` barriers on idle `Store::sync()`
/// and `1` barrier on `land_buffered() + Store::sync()`; a single non-zero byte in `[end, len)`
/// still triggers `1` clearing barrier before write.
#[test]
fn s4_r6_store_reopen_after_cleared_stale_tail_is_clean_and_readonly() {
  let dir = ScratchDir::new("s4-r6-restale-store");
  let staging = Staging::new(1 << 20);
  let (r5_offset, r6_offset, _) = s4_r5_seed_stale_record_store(dir.path(), &staging);

  let log_path = dir.path().join(LOG_FILE);
  let mut faulted = s4_read_file_bytes(&log_path);
  for offset in [r5_offset, r6_offset] {
    let flip = usize::try_from(offset).unwrap() + HEADER_BYTES / 2;
    faulted[flip] ^= 0x01;
  }
  s4_write_file_bytes(&log_path, &faulted);

  // Session 2: read-only check, then idle Store::sync() clears [r5_offset, len) once.
  {
    let mut store2 = s4_r6_open_readonly_checked(dir.path(), &[1, 2, 3, 4]);
    assert_eq!(store2.sync().unwrap(), r5_offset);
    assert_eq!(store2.log_sync_barriers(), 1);
  }
  let cleared_image = s4_read_file_bytes(&log_path);
  assert!(
    cleared_image[usize::try_from(r5_offset).unwrap()..]
      .iter()
      .all(|b| *b == 0)
  );

  // Sessions 3..=5: 0 barriers on open+scrub, 0 on idle sync(), 1 on land_buffered + sync().
  let mut expected = vec![1u64, 2, 3, 4];
  let mut end = r5_offset;
  for next_seq in 5u64..=7 {
    end = s4_r6_assert_clean_reopen_and_land(
      dir.path(),
      &expected,
      end,
      next_seq,
      &[0x99u8; 64],
      &staging,
    );
    expected.push(next_seq);
  }

  s4_r6_assert_partial_tail_clears_before_write(dir.path(), &expected, 8, &staging);
  s4_r6_assert_store_cleared_stale_fence(&staging);
}

/// R1 V1 Blocker #2 + P3 #1 + P4 #1 (`span_scratch_retain_cap` vs `Sizing::memory`, `scan.rows`
/// cleanup, `verified_block` invalidation on changeset replacement):
/// Do: open a `Store` with small `sizing.memory` (`256 KiB`, below `slates_mem::large::floor()`)
/// and large `sizing.disk` (`1 GiB`), land a multi-piece payload (`6 * PIECE_BYTES + 123`), read a
/// `512 KiB` span via `places_bytes_flat`, read adjacent spans across a `PIECE_BYTES` boundary,
/// replace the changeset (retiring its old payload), and also delete a middle `B` row on a fresh
/// store.
/// Expect: `span_scratch.capacity() <= sizing.memory` after the large span read, `block_scan_batches`
/// and `boundary_block_hits` both advance, `scan.rows` is empty after both healthy and corrupt
/// scans, replacing a changeset clears `verified_block`, and missing middle `B` row refuses
/// `LogError::Corrupt`.
#[test]
fn r1_blocker2_span_scratch_respects_sizing_memory_not_disk_and_clears_scan_scratch() {
  let dir = ScratchDir::new("r1-blocker2-span-scratch");
  let small_memory = 256 << 10;
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(dir.path()).unwrap(),
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir.path(), &grant).unwrap();
  let mut store = Store::open(
    root,
    Sizing {
      memory: small_memory,
      disk: 1 << 30,
      extent_bytes: 64 << 10,
      fanout: 4,
    },
  )
  .unwrap();

  let payload_len = PIECE_BYTES * 6 + 123;
  let payload = pattern_bytes(payload_len, 29, 5);
  let id = *blake3::hash(&payload).as_bytes();
  let _r1 = land_for(&mut store, Tool::Mercurial, 1, 1, &payload);
  let staging = Staging::new(0);

  // Large span read (> small_memory = 256 KiB): excess capacity must be released <= small_memory.
  let big_len = u64::try_from(PIECE_BYTES * 5).unwrap();
  let big = store
    .places_bytes_flat(
      &staging,
      &[Place {
        payload: id,
        offset: 0,
        len: big_len,
      }],
      big_len,
    )
    .unwrap();
  assert_eq!(big.data.as_slice(), &payload[..PIECE_BYTES * 5]);
  assert!(
    store.span_scratch.capacity() <= small_memory,
    "span_scratch retained {} bytes past sizing.memory ({small_memory})",
    store.span_scratch.capacity()
  );
  assert!(store.block_scan_batches() >= 1);
  assert!(
    store.scan.rows.is_empty(),
    "scan.rows must be cleared after verify_aligned_blocks_scan"
  );
  assert_r1_blocker2_boundary_and_corrupt_scan(&mut store, &staging, id, &payload, small_memory);
}

fn assert_r1_blocker2_boundary_and_corrupt_scan(
  store: &mut Store,
  staging: &Staging,
  id: [u8; 32],
  payload: &[u8],
  small_memory: usize,
) {
  // Adjacent span reads sharing boundary block 1 must hit verified_block and stay <= small_memory.
  let b0 = store
    .places_bytes_flat(
      staging,
      &[Place {
        payload: id,
        offset: 100,
        len: u64::try_from(PIECE_BYTES + 200).unwrap(),
      }],
      u64::try_from(PIECE_BYTES * 2).unwrap(),
    )
    .unwrap();
  assert_eq!(b0.data.as_slice(), &payload[100..100 + PIECE_BYTES + 200]);
  let hits_before = store.boundary_block_hits();
  let b1 = store
    .places_bytes_flat(
      staging,
      &[Place {
        payload: id,
        offset: u64::try_from(PIECE_BYTES + 500).unwrap(),
        len: u64::try_from(PIECE_BYTES + 100).unwrap(),
      }],
      u64::try_from(PIECE_BYTES * 2).unwrap(),
    )
    .unwrap();
  assert_eq!(
    b1.data.as_slice(),
    &payload[PIECE_BYTES + 500..PIECE_BYTES * 2 + 600]
  );
  assert!(
    store.boundary_block_hits() > hits_before,
    "adjacent spans sharing boundary block must hit verified_block"
  );
  assert!(store.span_scratch.capacity() <= small_memory);
  assert!(store.scan.rows.is_empty());
  assert_r1_blocker2_replace_and_corrupt_scan(store, staging);
}

fn assert_r1_blocker2_replace_and_corrupt_scan(store: &mut Store, staging: &Staging) {
  // P3 #1: replacing sequence 1 must clear verified_block.
  assert!(store.verified_block.key.is_some());
  let replacement = pattern_bytes(PIECE_BYTES * 2 + 17, 17, 3);
  let _r1_replaced = land_for(store, Tool::Mercurial, 1, 1, &replacement);
  assert!(
    store.verified_block.key.is_none(),
    "replacing a changeset must invalidate verified_block"
  );

  // Corrupt/missing middle B row on a live multi-piece payload must refuse LogError::Corrupt and
  // still clear scan.rows on the error return path (P4 #1).
  let rep_id = *blake3::hash(&replacement).as_bytes();
  let mut raw_place = Vec::new();
  assert!(
    store
      .rows
      .get(&super::content_key(&rep_id), &mut raw_place)
      .unwrap()
  );
  let (rep_at, rep_len) = super::decode_content(&raw_place).unwrap();
  store.rows.delete(&block_key(rep_at, 1)).unwrap();
  let err = store.places_bytes_flat(
    staging,
    &[Place {
      payload: rep_id,
      offset: 0,
      len: rep_len,
    }],
    rep_len,
  );
  assert!(
    matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
    "missing middle B row must refuse LogError::Corrupt, got {err:?}"
  );
  assert!(
    store.scan.rows.is_empty(),
    "scan.rows must be cleared even when verify_aligned_blocks_scan errors"
  );
}

/// Fixture artifacts returned by [`land_raw_text_plan_fixture`].
struct RawTextPlanFixture {
  id_a: [u8; 32],
  raw_a: Vec<u8>,
  id_b: [u8; 32],
  raw_b: Vec<u8>,
  id_empty: [u8; 32],
  id_delta: [u8; 32],
  id_chunk: [u8; 32],
  payload_id: [u8; 32],
  payload: Vec<u8>,
}

/// Lands a mixed changeset containing two raw texts sharing one payload, an empty raw text, a
/// delta text, and a chunk-form text for [`svn_plan_raw_texts_handles_empty_staged_delta_and_seal_checks`].
fn land_raw_text_plan_fixture(store: &mut Store, repository: u128) -> RawTextPlanFixture {
  let raw_a = pattern_bytes(11_317, 13, 5);
  let raw_b = pattern_bytes(7_919, 29, 9);
  let gap = vec![0xEEu8; 512];
  let mut payload = Vec::new();
  payload.extend_from_slice(&raw_a);
  payload.extend_from_slice(&gap);
  payload.extend_from_slice(&raw_b);
  let payload_id = *blake3::hash(&payload).as_bytes();
  let id_a = *blake3::hash(&raw_a).as_bytes();
  let id_b = *blake3::hash(&raw_b).as_bytes();
  let id_empty = *blake3::hash(&[]).as_bytes();
  let id_delta = *blake3::hash(b"delta-reconstructed-target").as_bytes();
  let id_chunk = *blake3::hash(b"chunk-form-target").as_bytes();
  let off_a = 0u64;
  let len_a = u64::try_from(raw_a.len()).unwrap();
  let off_b = len_a + u64::try_from(gap.len()).unwrap();
  let len_b = u64::try_from(raw_b.len()).unwrap();
  let texts_sec = texts::encode(&[
    TextEntry {
      path: b"a.txt".to_vec(),
      tool_id: b"t1".to_vec(),
      text: id_a,
      len: len_a,
      base: None,
      place: Place {
        payload: payload_id,
        offset: off_a,
        len: len_a,
      },
      form: texts::Form::Raw,
    },
    TextEntry {
      path: b"b.txt".to_vec(),
      tool_id: b"t2".to_vec(),
      text: id_b,
      len: len_b,
      base: None,
      place: Place {
        payload: payload_id,
        offset: off_b,
        len: len_b,
      },
      form: texts::Form::Raw,
    },
    TextEntry {
      path: b"empty.txt".to_vec(),
      tool_id: b"t3".to_vec(),
      text: id_empty,
      len: 0,
      base: None,
      place: Place {
        payload: payload_id,
        offset: off_a,
        len: 0,
      },
      form: texts::Form::Raw,
    },
    TextEntry {
      path: b"delta.txt".to_vec(),
      tool_id: b"t4".to_vec(),
      text: id_delta,
      len: 26,
      base: Some(id_a),
      place: Place {
        payload: payload_id,
        offset: off_a,
        len: 16,
      },
      form: texts::Form::Raw,
    },
    TextEntry {
      path: b"chunk.txt".to_vec(),
      tool_id: b"t5".to_vec(),
      text: id_chunk,
      len: 17,
      base: None,
      place: Place {
        payload: payload_id,
        offset: off_a,
        len: 17,
      },
      form: texts::Form::Chunk,
    },
  ]);
  let staging = Staging::new(0);
  store
    .land(
      Header {
        tool: Tool::Subversion,
        repository,
        sequence: 1,
        judged_over: 0,
        grant: store.grant().id,
        work: 1,
        time_ns: 1,
        sections: 0,
      },
      &[
        (SectionKind::Record, Contents::Bytes(b"svn-rev1")),
        (SectionKind::Payload, Contents::Bytes(&payload)),
        (SectionKind::Texts, Contents::Bytes(&texts_sec)),
      ],
      &staging,
    )
    .unwrap();
  RawTextPlanFixture {
    id_a,
    raw_a,
    id_b,
    raw_b,
    id_empty,
    id_delta,
    id_chunk,
    payload_id,
    payload,
  }
}

/// Verifies `Store::plan_raw_texts` with `need_reader = false` skips FD duplication, matches
/// `store.seal()`/`durable_end`, redacts `seal` in `Debug`, and classifies all row kinds.
fn assert_plan_raw_no_reader(
  store: &mut Store,
  staging: &Staging,
  repo: u128,
  asked: &[[u8; 32]],
  fixture: &RawTextPlanFixture,
) {
  let plan = store.plan_raw_texts(staging, repo, asked, false).unwrap();
  assert!(plan.reader.is_none());
  assert_eq!(plan.seal, store.seal());
  assert_eq!(plan.durable_end, store.log().end());
  assert!(format!("{plan:?}").contains("[redacted]"));
  assert_plan_raw_classification(&plan, fixture);
}

/// Verifies exact raw-span indices/identities and empty/fallback/missing classification on `plan`.
fn assert_plan_raw_classification(plan: &crate::verify::RawTextPlan, fixture: &RawTextPlanFixture) {
  assert_eq!(plan.spans.len(), 2);
  assert_eq!(
    (plan.spans[0].idx, plan.spans[0].expected_id),
    (0, fixture.id_a)
  );
  assert_eq!(
    (plan.spans[1].idx, plan.spans[1].expected_id),
    (5, fixture.id_b)
  );
  assert_eq!(plan.empty_indices, vec![1]);
  assert_eq!(plan.fallback_indices, vec![2, 3]);
  assert_eq!(plan.missing_indices, vec![4]);
}

/// Verifies `Store::plan_raw_texts` with `need_reader = true` clones a read-only reader and
/// coalesced `pread` matches exact raw text bytes.
fn assert_plan_raw_with_reader(
  store: &mut Store,
  staging: &Staging,
  repo: u128,
  asked: &[[u8; 32]],
  fixture: &RawTextPlanFixture,
) {
  let plan = store.plan_raw_texts(staging, repo, asked, true).unwrap();
  let reader = plan
    .reader
    .as_ref()
    .expect("need_reader=true with non-empty spans must clone reader");
  let runs = crate::verify::coalesce_raw_text_runs(
    &plan.spans,
    u64::try_from(PIECE_BYTES).unwrap(),
    u64::try_from(PIECE_BYTES * 4).unwrap(),
  )
  .unwrap();
  assert_eq!(runs.len(), 1, "512 B gap must coalesce into 1 pread run");
  let mut scratch = Vec::new();
  crate::verify::read_coalesced_raw_run(reader, plan.durable_end, &runs[0], &mut scratch).unwrap();
  let off_a_rel = usize::try_from(plan.spans[0].log_offset - runs[0].log_offset).unwrap();
  let off_b_rel = usize::try_from(plan.spans[1].log_offset - runs[0].log_offset).unwrap();
  assert_eq!(
    &scratch[off_a_rel..off_a_rel + fixture.raw_a.len()],
    fixture.raw_a.as_slice()
  );
  assert_eq!(
    &scratch[off_b_rel..off_b_rel + fixture.raw_b.len()],
    fixture.raw_b.as_slice()
  );
}

/// Verifies staged payloads route raw texts to `fallback_indices` and suppress reader cloning.
fn assert_plan_raw_staged(
  store: &mut Store,
  repo: u128,
  asked: &[[u8; 32]],
  fixture: &RawTextPlanFixture,
) {
  let mut staged = Staging::new(fixture.payload.len().saturating_mul(2));
  let staged_id = staged.stage(fixture.payload.clone()).unwrap();
  assert_eq!(staged_id, fixture.payload_id);
  let plan_staged = store.plan_raw_texts(&staged, repo, asked, true).unwrap();
  assert!(plan_staged.spans.is_empty());
  assert!(plan_staged.reader.is_none());
  assert!(plan_staged.empty_indices.is_empty());
  assert_eq!(plan_staged.fallback_indices, vec![0, 1, 2, 3, 5]);
  assert_eq!(plan_staged.missing_indices, vec![4]);
}

/// W13.2-D3a (`A-998`): Do: call `Store::plan_raw_texts` across two raw texts sharing one payload,
/// an empty raw text (genuine and forged), a staged payload, a deltified text, a `Form::Chunk`
/// text, a missing text, a mismatched `place.len != row.len` raw row, and both `need_reader =
/// false` and `need_reader = true`.
/// Expect: exact raw spans match disk bytes via coalesced `pread` + plain BLAKE3, empty authentic
/// text lands in `empty_indices` (forged empty refuses `Corrupt`), staged/delta/chunk route to
/// `fallback_indices`, missing lands in `missing_indices`, `place.len != row.len` refuses
/// `BadRow`, `seal` matches `store.seal()` while redacted in `Debug`, and `reader` is `Some` iff
/// `need_reader == true && !spans.is_empty()`.
#[test]
fn svn_plan_raw_texts_handles_empty_staged_delta_and_seal_checks() {
  let dir = ScratchDir::new("plan-raw-texts");
  let mut store = open_store(dir.path());
  let repo = 42u128;
  let fixture = land_raw_text_plan_fixture(&mut store, repo);
  let id_missing = [0xAAu8; 32];
  let asked = [
    fixture.id_a,
    fixture.id_empty,
    fixture.id_delta,
    fixture.id_chunk,
    id_missing,
    fixture.id_b,
  ];
  let empty_staging = Staging::new(0);
  assert_plan_raw_no_reader(&mut store, &empty_staging, repo, &asked, &fixture);
  assert_plan_raw_with_reader(&mut store, &empty_staging, repo, &asked, &fixture);
  assert_plan_raw_staged(&mut store, repo, &asked, &fixture);
  assert_plan_raw_texts_malformed_rows(
    &mut store,
    &empty_staging,
    repo,
    fixture.id_a,
    fixture.id_empty,
  );
}

/// Builds a 49-byte `T` row key `[b'T', repo_be_16, identity_32]` for test row tampering.
fn raw_text_row_key(repo: u128, identity: &[u8; 32]) -> [u8; 49] {
  let mut key = [0u8; 49];
  key[0] = b'T';
  key[1..17].copy_from_slice(&repo.to_be_bytes());
  key[17..49].copy_from_slice(identity);
  key
}

/// Verifies `Store::plan_raw_texts` refuses mismatched `place.len != row.len` (`BadRow`) and forged
/// empty-text identities (`LogError::Corrupt("a text's bytes")`).
fn assert_plan_raw_texts_malformed_rows(
  store: &mut Store,
  staging: &Staging,
  repo: u128,
  id_a: [u8; 32],
  id_empty: [u8; 32],
) {
  let mut bad_len_row = Vec::new();
  assert!(
    store
      .rows
      .get(&raw_text_row_key(repo, &id_a), &mut bad_len_row)
      .unwrap()
  );
  // Last 8 bytes of a `T` row value encode `place.len` (u64 LE).
  let tail = bad_len_row.len().saturating_sub(8);
  let orig_len = u64::from_le_bytes(bad_len_row[tail..].try_into().unwrap());
  bad_len_row[tail..].copy_from_slice(&orig_len.saturating_sub(1).to_le_bytes());
  let bad_len_id = [0x66u8; 32];
  store
    .rows
    .put(&raw_text_row_key(repo, &bad_len_id), &bad_len_row)
    .unwrap();
  let err_len = store.plan_raw_texts(staging, repo, &[bad_len_id], false);
  assert!(
    matches!(err_len, Err(StoreError::BadRow)),
    "place.len != row.len must return BadRow, got {err_len:?}"
  );

  let mut forged_empty_row = Vec::new();
  assert!(
    store
      .rows
      .get(&raw_text_row_key(repo, &id_empty), &mut forged_empty_row)
      .unwrap()
  );
  let forged_empty_id = [0x77u8; 32];
  store
    .rows
    .put(&raw_text_row_key(repo, &forged_empty_id), &forged_empty_row)
    .unwrap();
  let err_empty = store.plan_raw_texts(staging, repo, &[forged_empty_id], false);
  assert!(
    matches!(
      err_empty,
      Err(StoreError::Log(LogError::Corrupt("a text's bytes")))
    ),
    "forged empty identity must return Corrupt, got {err_empty:?}"
  );
}

/// Lands one whole raw text at `sequence` on `path` and returns its BLAKE3 identity.
fn land_whole_raw_text(
  store: &mut Store,
  repo: u128,
  sequence: u64,
  path: &[u8],
  bytes: &[u8],
) -> [u8; 32] {
  let id = *blake3::hash(bytes).as_bytes();
  let len = u64::try_from(bytes.len()).unwrap();
  let sec = texts::encode(&[TextEntry {
    path: path.to_vec(),
    tool_id: Vec::new(),
    text: id,
    len,
    base: None,
    place: Place {
      payload: id,
      offset: 0,
      len,
    },
    form: texts::Form::Raw,
  }]);
  let staging = Staging::new(0);
  store
    .land(
      Header {
        tool: Tool::Subversion,
        repository: repo,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: store.grant().id,
        work: sequence,
        time_ns: sequence,
        sections: 0,
      },
      &[
        (SectionKind::Record, Contents::Bytes(b"svn-rev")),
        (SectionKind::Payload, Contents::Bytes(bytes)),
        (SectionKind::Texts, Contents::Bytes(&sec)),
      ],
      &staging,
    )
    .unwrap();
  id
}

/// Reads each `(id, expected)` text via `Store::text_whole` and asserts exact byte parity.
fn assert_whole_reads_match(
  store: &mut Store,
  staging: &Staging,
  repo: u128,
  items: &[(&[u8; 32], &[u8])],
  cache: &mut TextCache,
) {
  for &(id, expected) in items {
    let got = store.text_whole(staging, repo, id, cache).unwrap().unwrap();
    assert_eq!(got, expected);
  }
}

/// Asserts that `cache.reserved_bytes() <= cache.bound()`.
fn assert_cache_within_bound(cache: &TextCache, context: &str) {
  assert!(
    cache.reserved_bytes() <= cache.bound(),
    "{context}: reserved {} past bound {}",
    cache.reserved_bytes(),
    cache.bound()
  );
}

/// C6 regression (`W13.2-D3a` blind review): Do: land a 2.6 MiB file (dedicated `whole` chunk
/// `>= slates_mem::large::floor()`) plus small files that append newer chunks, walk the 2.6 MiB
/// file with `Store::text_slice`, interleave reads of the small files so the dedicated chunk sits
/// at the oldest slot (and behind multiple newer chunks), then read the final slice via
/// `text_slice` and re-read via `text_whole`.
/// Expect: every `text_slice` and `text_whole` call returns the exact bytes (never `Err(BadRow)`
/// from `TextCache::read` self-evicting the dedicated chunk), and `cache.reserved_bytes() <=
/// cache.bound()` holds after every finished read.
#[test]
fn text_cache_read_dedicated_chunk_does_not_self_evict_on_finish() {
  let dir = ScratchDir::new("text-cache-dedicated-self-evict");
  let mut store = open_store(dir.path());
  let repo = 77u128;
  let big_len = slates_mem::large::floor()
    .saturating_mul(2)
    .saturating_add(500_000);
  let big = pattern_bytes(big_len, 41, 7);
  let big_id = land_whole_raw_text(&mut store, repo, 1, b"big.bin", &big);
  let small_len = slates_mem::large::floor() / 3 + 1;
  let small_a = pattern_bytes(small_len, 17, 3);
  let small_b = pattern_bytes(small_len, 19, 5);
  let small_c = pattern_bytes(small_len, 23, 11);
  let small_d = pattern_bytes(small_len, 29, 13);
  let id_a = land_whole_raw_text(&mut store, repo, 2, b"s_a.bin", &small_a);
  let id_b = land_whole_raw_text(&mut store, repo, 3, b"s_b.bin", &small_b);
  let id_c = land_whole_raw_text(&mut store, repo, 4, b"s_c.bin", &small_c);
  let id_d = land_whole_raw_text(&mut store, repo, 5, b"s_d.bin", &small_d);
  let staging = Staging::new(0);
  let mut cache = TextCache::for_reads(4);
  let slice_len = 102_400u64;

  // 1. Begin walk on `big`, then read second slice so `big` lives in a dedicated chunk.
  let first = store
    .text_slice(&staging, repo, (&big_id, 0, slice_len), &mut cache)
    .unwrap()
    .unwrap();
  assert_eq!(first, &big[..102_400]);
  let second = store
    .text_slice(&staging, repo, (&big_id, slice_len, slice_len), &mut cache)
    .unwrap()
    .unwrap();
  assert_eq!(second, &big[102_400..204_800]);
  assert!(
    cache.get(&big_id).is_some(),
    "non-vacuity: big text must be cached in a dedicated chunk before small reads"
  );

  // 2. Append one newer small chunk behind `big`, then finish `big` via `text_slice`.
  assert_whole_reads_match(&mut store, &staging, repo, &[(&id_a, &small_a)], &mut cache);
  let tail_off = u64::try_from(big_len - 50_000).unwrap();
  let tail = store
    .text_slice(&staging, repo, (&big_id, tail_off, slice_len), &mut cache)
    .expect("finishing a dedicated-chunk text_slice must never self-evict with BadRow")
    .unwrap();
  assert_eq!(tail, &big[big_len - 50_000..]);
  assert_cache_within_bound(&cache, "after finishing text_slice walk");

  // 3. Re-walk `big`, append multiple newer chunks behind it, then finish via `text_whole`.
  let _ = store
    .text_slice(&staging, repo, (&big_id, 0, slice_len), &mut cache)
    .unwrap()
    .unwrap();
  assert_whole_reads_match(
    &mut store,
    &staging,
    repo,
    &[
      (&id_a, &small_a),
      (&id_b, &small_b),
      (&id_c, &small_c),
      (&id_d, &small_d),
    ],
    &mut cache,
  );
  let whole = store
    .text_whole(&staging, repo, &big_id, &mut cache)
    .expect("text_whole on dedicated chunk behind newer chunks must never self-evict")
    .unwrap();
  assert_eq!(whole, big.as_slice());
  assert_cache_within_bound(&cache, "after text_whole");
}
