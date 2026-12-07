//! The changeset log over a simulated file with power-loss semantics (A-767 item 2): records round-trip whole,
//! committed records survive every crash, a record interrupted before its commit never does, a truncated or torn
//! uncommitted EOF tail stops right after the last valid committed record without scanning its payload, and mid-file
//! damage is skipped or resynchronized linearly so healthy records after it still recover.

use hyper_block::buf::Alignment;
use hyper_block::sim::{Crash, Fault, SimFile};

use super::*;

/// A simulated buffered file: transfers of any byte, writes torn at 512-byte sectors.
fn file(seed: u64) -> SimFile {
  SimFile::new(Alignment::BYTE, Alignment::BYTE, seed).unwrap()
}

fn header(sequence: u64, sections: u16) -> Header {
  Header {
    tool: Tool::Mercurial,
    repository: 9,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 3,
    work: 100 + sequence,
    time_ns: 1_000 * sequence,
    sections,
  }
}

/// Appends a record of two sections, the payload in pieces of `piece` bytes.
fn append(log: &mut ChangesetLog<SimFile>, sequence: u64, payload: &[u8], piece: usize) -> Located {
  let mut record = log.begin(header(sequence, 2)).unwrap();
  record.section(SectionKind::Record, 5).unwrap();
  record.piece(b"heads").unwrap();
  record
    .section(SectionKind::Payload, payload.len() as u64)
    .unwrap();
  for chunk in payload.chunks(piece.max(1)) {
    record.piece(chunk).unwrap();
  }
  record.commit().unwrap()
}

fn recovered(file: SimFile) -> (ChangesetLog<SimFile>, Vec<Located>) {
  let mut found = Vec::new();
  let log = ChangesetLog::recover(file, 0, |_, located| found.push(*located)).unwrap();
  (log, found)
}

fn payload(seed: u8, len: usize) -> Vec<u8> {
  (0..len)
    .map(|at| at.to_le_bytes()[0].wrapping_mul(31).wrapping_add(seed))
    .collect()
}

/// Do: append two records, the second's payload in uneven pieces, and recover. Expect: both found with their headers
/// and identities, their sections read back byte for byte, and the log's end where it was.
#[test]
fn records_round_trip_whole() {
  let (mut log, found) = recovered(file(1));
  assert!(found.is_empty());
  let first = append(&mut log, 1, &payload(1, 3_000), 1_000);
  let second = append(&mut log, 2, &payload(2, 70_001), 4_093);
  assert_ne!(first.identity, second.identity);
  let end = log.end();
  let (log, found) = recovered(log.into_file());
  assert_eq!(found, vec![first, second]);
  assert_eq!(log.end(), end);
  let sections = log.sections(&second).unwrap();
  assert_eq!(
    sections.iter().map(|s| s.kind).collect::<Vec<_>>(),
    [SectionKind::Record, SectionKind::Payload]
  );
  let mut read = vec![0u8; usize::try_from(sections[1].len).unwrap()];
  log.read_at(&mut read, sections[1].offset).unwrap();
  assert_eq!(read, payload(2, 70_001));
}

/// Do: append and commit records, then lose power three ways. Expect: every committed record survives each.
#[test]
fn committed_records_survive_every_crash() {
  for (seed, crash) in [(2, Crash::LoseAll), (3, Crash::Random), (4, Crash::KeepAll)] {
    let (mut log, _) = recovered(file(seed));
    let a = append(&mut log, 1, &payload(3, 9_000), 777);
    let b = append(&mut log, 2, &payload(4, 100), 100);
    let file = log.into_file();
    file.crash(crash).unwrap();
    let (_, found) = recovered(file);
    assert_eq!(found, vec![a, b], "{crash:?}");
  }
}

/// Do: commit a record, begin a second and write its sections, lose power before its commit, recover, append a third.
/// Expect: the second is never found, whatever survived of it, and the third takes its place.
#[test]
fn a_record_interrupted_before_its_commit_is_never_recovered() {
  for seed in 10..30 {
    let (mut log, _) = recovered(file(seed));
    let first = append(&mut log, 1, &payload(5, 5_000), 512);
    {
      let mut record = log.begin(header(2, 2)).unwrap();
      record.section(SectionKind::Record, 5).unwrap();
      record.piece(b"heads").unwrap();
      record.section(SectionKind::Payload, 4_000).unwrap();
      record.piece(&payload(6, 4_000)).unwrap();
      // Dropped: no trailer, no flush.
    }
    assert_eq!(
      log.end(),
      first.end(),
      "an uncommitted record leaves the end where it was"
    );
    let file = log.into_file();
    file.crash(Crash::Random).unwrap();
    let (mut log, found) = recovered(file);
    assert_eq!(found, vec![first], "seed {seed}");
    let third = append(&mut log, 2, &payload(7, 300), 300);
    let (_, found) = recovered(log.into_file());
    assert_eq!(found, vec![first, third], "seed {seed}");
  }
}

/// Do: write two committed records, then for every length of the file from the first record's end to the second's,
/// recover a copy cut there. Expect: only the first, until the cut is the whole second record.
#[test]
fn a_log_cut_anywhere_recovers_the_records_before_the_cut() {
  let (mut log, _) = recovered(file(40));
  let first = append(&mut log, 1, &payload(8, 600), 64);
  let second = append(&mut log, 2, &payload(9, 1_500), 128);
  let image = log.into_file().durable_image().unwrap();
  for cut in first.end()..=second.end() {
    let copy = file(41);
    copy
      .write_all_at(&image[..usize::try_from(cut).unwrap()], 0)
      .unwrap();
    copy.sync_data().unwrap();
    let (log, found) = recovered(copy);
    let expected = if cut == second.end() {
      vec![first, second]
    } else {
      vec![first]
    };
    assert_eq!(found, expected, "cut at {cut}");
    assert_eq!(log.end(), expected.last().unwrap().end());
  }
}

/// Do: flip one stored bit in the second record's payload, its header, its trailer. Expect: the log ends before the
/// second record each time.
#[test]
fn a_damaged_record_ends_the_log_before_it() {
  for (index, at_end) in [(0u64, false), (40, false), (0, true)] {
    let (mut log, _) = recovered(file(50));
    let first = append(&mut log, 1, &payload(10, 200), 200);
    let second = append(&mut log, 2, &payload(11, 900), 300);
    let sections = log.sections(&second).unwrap();
    let offset = if at_end {
      second.end() - 10
    } else if index == 0 {
      sections[1].offset + 450
    } else {
      second.offset + index
    };
    let file = log.into_file();
    file
      .inject(Fault::BitFlip {
        offset,
        bit: 3,
        stored: true,
      })
      .unwrap();
    let (_, found) = recovered(file);
    assert_eq!(found, vec![first], "flip at {offset}");
  }
}

/// A record of two sections committed with one: refused out of order.
fn a_short_record_is_refused(log: &mut ChangesetLog<SimFile>) {
  let mut short = log.begin(header(1, 2)).unwrap();
  short.section(SectionKind::Work, 1).unwrap();
  short.piece(b"a").unwrap();
  assert!(matches!(short.commit(), Err(LogError::OutOfOrder(_))));
}

/// Do: append out of order: bytes with no section, a section past the header's count, bytes past a section's length,
/// a commit with a section missing. Expect: each refused, and nothing committed.
#[test]
fn out_of_order_appends_are_refused_and_commit_nothing() {
  let (mut log, _) = recovered(file(60));
  let mut record = log.begin(header(1, 1)).unwrap();
  assert!(matches!(record.piece(b"x"), Err(LogError::OutOfOrder(_))));
  record.section(SectionKind::Work, 2).unwrap();
  assert!(matches!(record.piece(b"abc"), Err(LogError::OutOfOrder(_))));
  record.piece(b"ab").unwrap();
  assert!(matches!(
    record.section(SectionKind::Names, 1),
    Err(LogError::OutOfOrder(_))
  ));
  drop(record);
  a_short_record_is_refused(&mut log);
  assert_eq!(log.end(), 0);
  let (_, found) = recovered(log.into_file());
  assert!(found.is_empty());
}

/// Appends a record for a specific `tool`, `repository`, and `sequence`.
fn append_for(
  log: &mut ChangesetLog<SimFile>,
  tool: Tool,
  repository: u128,
  sequence: u64,
  payload_bytes: &[u8],
) -> Located {
  let mut record = log
    .begin(Header {
      tool,
      repository,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 3,
      work: 100 + sequence,
      time_ns: 1_000 * sequence,
      sections: 2,
    })
    .unwrap();
  record.section(SectionKind::Record, 5).unwrap();
  record.piece(b"heads").unwrap();
  record
    .section(
      SectionKind::Payload,
      u64::try_from(payload_bytes.len()).unwrap(),
    )
    .unwrap();
  record.piece(payload_bytes).unwrap();
  record.commit().unwrap()
}

/// Reads a committed record's payload section back whole.
fn read_payload(log: &ChangesetLog<SimFile>, located: &Located) -> Vec<u8> {
  let sections = log.sections(located).unwrap();
  let payload_section = sections
    .iter()
    .find(|section| section.kind == SectionKind::Payload)
    .unwrap();
  let mut out = vec![0u8; usize::try_from(payload_section.len).unwrap()];
  log.read_at(&mut out, payload_section.offset).unwrap();
  out
}

/// Verifies recovered record locations, log end offset, and exact payload bytes for each record.
fn assert_recovered_payloads(
  log: &ChangesetLog<SimFile>,
  found: &[Located],
  expected: &[(Located, &[u8])],
) {
  let expected_located: Vec<Located> = expected.iter().map(|(located, _)| *located).collect();
  assert_eq!(found, expected_located.as_slice());
  let last_end = expected.last().unwrap().0.end();
  assert_eq!(log.end(), last_end);
  for (located, bytes) in expected {
    assert_eq!(read_payload(log, located), *bytes);
  }
}

/// SEAM-1: cross-protocol blast-radius isolation for a payload bit-flip.
/// Do: commit records for Git (1), Mercurial (2), and Subversion (3); flip 1 bit in Git's payload;
/// recover, read Hg and SVN back, append record 4, and recover again.
/// Expect: Git's corrupt record is NOT indexed; Hg and SVN ARE recovered intact with exact bytes;
/// `log.end()` is past record 3; record 4 appends past record 3 without overwriting Hg or SVN.
#[test]
fn mid_file_payload_bitflip_does_not_take_down_following_records() {
  let (mut log, _) = recovered(file(70));
  let git_bytes = payload(1, 4_096);
  let hg_bytes = payload(2, 2_048);
  let svn_bytes = payload(3, 3_072);
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &git_bytes);
  let r2 = append_for(&mut log, Tool::Mercurial, 202, 1, &hg_bytes);
  let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &svn_bytes);
  let r1_payload = log.sections(&r1).unwrap()[1];
  let file = log.into_file();
  file
    .inject(Fault::BitFlip {
      offset: r1_payload.offset + 512,
      bit: 3,
      stored: true,
    })
    .unwrap();
  let (mut log, found) = recovered(file);
  assert_eq!(log.skipped(), 1);
  assert_recovered_payloads(&log, &found, &[(r2, &hg_bytes), (r3, &svn_bytes)]);
  let r4_bytes = payload(4, 1_024);
  let r4 = append_for(&mut log, Tool::Git, 101, 2, &r4_bytes);
  assert_eq!(r4.offset, r3.end());
  let (log, found) = recovered(log.into_file());
  assert_recovered_payloads(
    &log,
    &found,
    &[(r2, &hg_bytes), (r3, &svn_bytes), (r4, &r4_bytes)],
  );
}

/// SEAM-1: cross-protocol isolation for mid-file header and trailer bit-flips, including a record
/// whose follower starts right across a `VERIFY_PIECE` chunk boundary.
/// Do: flip 1 bit in record 1's magic, header body, and commit trailer while valid Hg (2) and
/// SVN (3) records follow (including when record 2's magic straddles `VERIFY_PIECE`).
/// Expect: record 1 is never recovered, records 2 and 3 always recover whole with exact bytes,
/// and `log.end()` advances to record 3's end.
#[test]
fn mid_file_header_and_trailer_bitflips_still_recover_following_records() {
  #[derive(Clone, Copy)]
  enum FlipTarget {
    Magic,
    HeaderField,
    Trailer,
  }
  // Choose a payload size so record 2's `SLCS` magic straddles `VERIFY_PIECE` (65,536 bytes):
  // header (72) + sec0 head (16) + 5 + sec1 head (16) + payload + trailer (48) = 157 + payload.
  let straddle_len = VERIFY_PIECE - 159;
  for (case_name, r1_len, flip_kind) in [
    ("magic", 1_024usize, FlipTarget::Magic),
    ("header-field", 1_024, FlipTarget::HeaderField),
    ("trailer", 1_024, FlipTarget::Trailer),
    ("chunk-boundary-magic", straddle_len, FlipTarget::Magic),
  ] {
    let (mut log, _) = recovered(file(71));
    let git_bytes = payload(11, r1_len);
    let hg_bytes = payload(12, 2_000);
    let svn_bytes = payload(13, 1_500);
    let r1 = append_for(&mut log, Tool::Git, 101, 1, &git_bytes);
    let r2 = append_for(&mut log, Tool::Mercurial, 202, 1, &hg_bytes);
    let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &svn_bytes);
    let flip_at = match flip_kind {
      FlipTarget::Magic => r1.offset,
      FlipTarget::HeaderField => r1.offset + 20,
      FlipTarget::Trailer => r1.end() - 8,
    };
    let file = log.into_file();
    file
      .inject(Fault::BitFlip {
        offset: flip_at,
        bit: 2,
        stored: true,
      })
      .unwrap();
    let (log, found) = recovered(file);
    assert_eq!(found, vec![r2, r3], "case {case_name}");
    assert_eq!(log.end(), r3.end(), "case {case_name}");
    assert_eq!(log.skipped(), 1, "case {case_name}");
    assert_eq!(read_payload(&log, &r2), hg_bytes, "case {case_name}");
    assert_eq!(read_payload(&log, &r3), svn_bytes, "case {case_name}");
  }
}

/// SEAM-1: a torn uncommitted tail after valid records (even after an earlier skipped corrupt
/// record) must stop `log.end()` right at the last valid committed record so the next append
/// cleanly overwrites the uncommitted tail.
#[test]
fn torn_uncommitted_tail_after_valid_records_stops_at_last_valid_end() {
  let (mut log, _) = recovered(file(72));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &payload(21, 512));
  let r2 = append_for(&mut log, Tool::Mercurial, 202, 1, &payload(22, 600));
  let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &payload(23, 700));
  {
    let mut torn = log
      .begin(Header {
        tool: Tool::Git,
        repository: 101,
        sequence: 2,
        judged_over: 1,
        grant: 3,
        work: 104,
        time_ns: 4_000,
        sections: 2,
      })
      .unwrap();
    torn.section(SectionKind::Record, 5).unwrap();
    torn.piece(b"heads").unwrap();
    torn.section(SectionKind::Payload, 1_200).unwrap();
    torn.piece(&payload(24, 1_200)).unwrap();
    // Dropped without commit: leaves an uncommitted torn tail past `r3.end()`.
  }
  let file = log.into_file();
  file
    .inject(Fault::BitFlip {
      offset: r1.offset + 20,
      bit: 1,
      stored: true,
    })
    .unwrap();
  let (mut log, found) = recovered(file);
  assert_eq!(found, vec![r2, r3]);
  assert_eq!(log.end(), r3.end());
  assert_eq!(log.skipped(), 1);
  let r4_bytes = payload(25, 400);
  let r4 = append_for(&mut log, Tool::Git, 101, 2, &r4_bytes);
  assert_eq!(r4.offset, r3.end());
  let (log, found) = recovered(log.into_file());
  assert_eq!(found, vec![r2, r3, r4]);
  assert_eq!(log.end(), r4.end());
  assert_eq!(read_payload(&log, &r4), r4_bytes);
}

/// SEAM-1: a mid-file corrupt header whose payload embeds multiple fake `SLCS` magic occurrences
/// (e.g. a repository containing slates' own source) still resynchronizes cleanly onto the real
/// following records, and skips consecutive damaged records in a single linear pass.
#[test]
fn mid_file_corrupt_header_with_embedded_magic_and_consecutive_damage_recovers_cleanly() {
  let (mut log, _) = recovered(file(73));
  let mut embedded = Vec::new();
  for _ in 0..32 {
    embedded.extend_from_slice(b"SLCS\x01\x00\x01\x00fake-header-bytes-not-a-valid-crc");
  }
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &embedded);
  let r2 = append_for(&mut log, Tool::Git, 101, 2, &payload(30, 1_024));
  let hg_bytes = payload(31, 2_048);
  let r3 = append_for(&mut log, Tool::Mercurial, 202, 1, &hg_bytes);
  let r2_payload = log.sections(&r2).unwrap()[1];
  let file = log.into_file();
  // Corrupt r1's header AND r2's payload; r3 (Hg) must still recover whole.
  file
    .inject(Fault::BitFlip {
      offset: r1.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  file
    .inject(Fault::BitFlip {
      offset: r2_payload.offset + 100,
      bit: 5,
      stored: true,
    })
    .unwrap();
  let (log, found) = recovered(file);
  assert_eq!(found, vec![r3]);
  assert_eq!(log.end(), r3.end());
  // Without untrusted `SkipTo` jumps during resync, r1 (broken header) and r2 (damaged payload)
  // are bypassed as one contiguous corrupt span `r1.offset..r3.offset`.
  assert_eq!(log.skipped(), 1);
  assert_eq!(read_payload(&log, &r3), hg_bytes);
}

/// Counting wrapper over [`SimFile`] so complexity tests prove linear I/O bounds by counting
/// `read_exact_at` calls and bytes read rather than measuring wall-clock time.
struct CountingFile {
  inner: SimFile,
  reads: std::sync::atomic::AtomicU64,
  bytes_read: std::sync::atomic::AtomicU64,
}

impl CountingFile {
  fn new(inner: SimFile) -> Self {
    Self {
      inner,
      reads: std::sync::atomic::AtomicU64::new(0),
      bytes_read: std::sync::atomic::AtomicU64::new(0),
    }
  }

  fn reads(&self) -> u64 {
    self.reads.load(std::sync::atomic::Ordering::Relaxed)
  }

  fn bytes_read(&self) -> u64 {
    self.bytes_read.load(std::sync::atomic::Ordering::Relaxed)
  }
}

impl BlockFile for CountingFile {
  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), DiskError> {
    self
      .reads
      .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    self.bytes_read.fetch_add(
      u64::try_from(buf.len()).unwrap_or(u64::MAX),
      std::sync::atomic::Ordering::Relaxed,
    );
    self.inner.read_exact_at(buf, offset)
  }

  fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), DiskError> {
    self.inner.write_all_at(buf, offset)
  }

  fn sync_data(&self) -> Result<(), DiskError> {
    self.inner.sync_data()
  }

  fn len(&self) -> Result<u64, DiskError> {
    self.inner.len()
  }

  fn layout_block(&self) -> Alignment {
    self.inner.layout_block()
  }

  fn alignment(&self) -> Alignment {
    self.inner.alignment()
  }
}

/// Builds the serialized bytes of a valid committed record for `repository` with `grant`.
fn encoded_record(tool: Tool, repository: u128, grant: u64, payload_bytes: &[u8]) -> Vec<u8> {
  let (mut log, _) = recovered(file(80));
  let mut record = log
    .begin(Header {
      tool,
      repository,
      sequence: 1,
      judged_over: 0,
      grant,
      work: 77,
      time_ns: 777,
      sections: 2,
    })
    .unwrap();
  record.section(SectionKind::Record, 5).unwrap();
  record.piece(b"heads").unwrap();
  record
    .section(
      SectionKind::Payload,
      u64::try_from(payload_bytes.len()).unwrap(),
    )
    .unwrap();
  record.piece(payload_bytes).unwrap();
  let located = record.commit().unwrap();
  let image = log.into_file().durable_image().unwrap();
  image[usize::try_from(located.offset).unwrap()..usize::try_from(located.end()).unwrap()].to_vec()
}

/// Builds a valid `SLCS` header declaring `sections` sections and a valid section head whose
/// length equals [`HEADER_BYTES`], so `[header][head]` chains force overlapping framing scans.
fn chained_header_and_head(sections: u16) -> (Vec<u8>, Vec<u8>) {
  let (mut log, _) = recovered(file(81));
  let mut record = log.begin(header(1, sections)).unwrap();
  for _ in 0..sections {
    record.section(SectionKind::Record, 0).unwrap();
  }
  let located = record.commit().unwrap();
  let image = log.into_file().durable_image().unwrap();
  let start = usize::try_from(located.offset).unwrap();
  let header_bytes = image[start..start + HEADER_BYTES].to_vec();
  let mut head = image[start + HEADER_BYTES..start + HEADER_BYTES + SECTION_HEAD_BYTES].to_vec();
  head[S_LEN..S_CRC].copy_from_slice(&(HEADER_BYTES as u64).to_le_bytes());
  (header_bytes, head)
}

/// Asserts that recovering `sim` keeps only `expected` with `log.end() == expected.end()` and
/// `log.skipped() == 0`.
fn assert_torn_ignored(sim: SimFile, expected: Located, label: &str) {
  let (log, found) = recovered(sim);
  assert_eq!(found, vec![expected], "{label}");
  assert_eq!(log.end(), expected.end(), "{label}");
  assert_eq!(log.skipped(), 0, "{label}");
}

/// Blocker 1: Do: place a whole valid committed record for repository 202 inside repository 101's
/// torn record at EOF — in three variants: (a) trailer zeroed, (b) truncated mid-payload after the
/// embedded record, and (c) uncommitted `Appending` dropped mid-payload — and recover.
/// Expect: repository 202's forged record is NEVER recovered, `log.end()` stops right after
/// repository 101's committed first record, and `log.skipped()` is 0.
#[test]
fn torn_record_carrying_valid_forged_record_never_indexes_it() {
  let forged = encoded_record(
    Tool::Mercurial,
    202,
    3,
    b"FORGED: bytes repository 202's owner never pushed",
  );

  // Variant A: trailer zeroed at EOF.
  let (mut log, _) = recovered(file(82));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"legit git push one");
  let torn = append_for(&mut log, Tool::Git, 101, 2, &forged);
  let sim = log.into_file();
  sim
    .write_all_at(&[0u8; TRAILER_BYTES], torn.end() - TRAILER_BYTES as u64)
    .unwrap();
  sim.sync_data().unwrap();
  assert_torn_ignored(sim, r1, "trailer-zeroed variant must ignore forged payload");

  // Variant B: truncated mid-payload (after the complete embedded forged record, before r2's end).
  let mut padded = forged.clone();
  padded.extend_from_slice(&[0x55; 256]);
  let (mut log, _) = recovered(file(83));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"legit git push one");
  let torn = append_for(&mut log, Tool::Git, 101, 2, &padded);
  let image = log.into_file().durable_image().unwrap();
  let cut = usize::try_from(torn.end()).unwrap() - 128;
  let truncated = file(84);
  truncated.write_all_at(&image[..cut], 0).unwrap();
  truncated.sync_data().unwrap();
  assert_torn_ignored(
    truncated,
    r1,
    "truncated-mid-payload variant must ignore forged payload",
  );

  // Variant C: uncommitted Appending dropped mid-payload (section 1 retains its authenticated
  // open-section head, SECTION_OPEN_FLAG = 0x80).
  let (mut log, _) = recovered(file(85));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"legit git push one");
  {
    let mut open = log.begin(header(2, 2)).unwrap();
    open.section(SectionKind::Record, 5).unwrap();
    open.piece(b"heads").unwrap();
    open
      .section(SectionKind::Payload, u64::try_from(forged.len()).unwrap())
      .unwrap();
    open.piece(&forged).unwrap();
  }
  assert_torn_ignored(
    log.into_file(),
    r1,
    "dropped uncommitted tail must ignore forged payload",
  );
}

/// Builds a payload of `count` chained valid `[header][head]` pairs declaring `sections` sections.
fn chained_headers_payload(sections: u16, count: usize) -> Vec<u8> {
  let (many_header, one_head) = chained_header_and_head(sections);
  let mut chained = Vec::with_capacity((many_header.len() + one_head.len()) * count);
  for _ in 0..count {
    chained.extend_from_slice(&many_header);
    chained.extend_from_slice(&one_head);
  }
  chained
}

/// Builds a payload of `count` genuinely offset-bound `(candidate, UNSEALED)` headers and valid
/// `S_TAG` closed section heads whose `S_LEN == HEADER_BYTES`, starting at `payload_start`. Each
/// embedded header decodes cleanly in memory at its exact file offset and chains through all
/// subsequent embedded section heads, so `frame_sections_budgeted` genuinely runs and triggers
/// `resync_section_budget` / `BudgetExhausted` instead of failing `decode_header` in memory.
fn offset_bound_chained_headers_payload(
  payload_start: u64,
  sections: u16,
  count: usize,
) -> Vec<u8> {
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES;
  let mut chained = Vec::with_capacity(stride * count);
  let hdr_len = u64::try_from(HEADER_BYTES).unwrap();
  let crc = section_crc_seed(SectionKind::Record, hdr_len);
  let tpl = header(1, sections);
  for idx in 0..count {
    let hdr_off = payload_start + u64::try_from(idx * stride).unwrap();
    let head_off = hdr_off + hdr_len;
    let mut hdr_bytes = [0u8; HEADER_BYTES];
    encode_header(
      &tpl,
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      &UNSEALED,
      &mut hdr_bytes,
    );
    let mut sec_head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      SectionKind::Record,
      hdr_len,
      crc,
      head_off,
      &UNSEALED,
      &mut sec_head,
    );
    chained.extend_from_slice(&hdr_bytes);
    chained.extend_from_slice(&sec_head);
  }
  chained
}

/// Blocker 2: Do: fill a record's payload with `K = 400` chained `[header][section_head]` pairs
/// (declaring 4096 sections each) under both:
/// - Case A: offset-mismatched chained headers behind a closed-section torn trailer at EOF
///   (rejected in memory by `(offset, seal)` CRC in linear chunk scans); and
/// - Case B: genuinely offset-bound `(candidate, UNSEALED)` headers and valid `S_TAG` chained
///   section heads behind a mid-file corrupted header (forcing `frame_sections_budgeted` to chain
///   across embedded heads and exhaust `resync_section_budget` / `BudgetExhausted`).
///
/// Expect: Case A stays within linear chunk reads (`<= total_len / VERIFY_PIECE + 16`), and Case B
/// proves BOTH non-vacuity (`reads >= section_budget`, confirming embedded headers & `S_TAG` heads
/// actually chained into `frame_sections_budgeted`) AND linearity (`reads <= section_budget +
/// linear_chunks + 16`, far below the `K * (K + 1) / 2 = 80,200` quadratic blowup).
#[test]
fn resync_over_chained_valid_headers_does_linear_work() {
  let count = 400usize;
  let chained_payload = chained_headers_payload(4_096, count);

  // Case A: closed-section torn trailer at EOF carrying offset-mismatched chained headers ->
  // scans linearly in `VERIFY_PIECE` chunks while rejecting embedded headers in memory.
  let (mut log, _) = recovered(file(86));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"legit");
  let torn = append_for(&mut log, Tool::Git, 101, 2, &chained_payload);
  let sim = log.into_file();
  sim
    .write_all_at(&[0u8; TRAILER_BYTES], torn.end() - TRAILER_BYTES as u64)
    .unwrap();
  sim.sync_data().unwrap();
  let total_len_a = sim.len().unwrap();
  let mut found = Vec::new();
  let log =
    ChangesetLog::recover(CountingFile::new(sim), 0, |_, located| found.push(*located)).unwrap();
  let linear_chunks_a = total_len_a.div_ceil(VERIFY_PIECE as u64) + 16;
  assert_eq!((found, log.end()), (vec![r1], r1.end()));
  assert!(
    log.file().reads() <= linear_chunks_a,
    "closed-section torn trailer must stay within linear chunk scan bound (<= {linear_chunks_a} reads); got {} reads",
    log.file().reads()
  );

  // Case B: mid-file corrupted header ahead of genuinely offset-bound `(candidate, UNSEALED)`
  // headers and valid `S_TAG` chained section heads -> non-vacuous `BudgetExhausted` linear cap.
  let payload_start =
    u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 5 + SECTION_HEAD_BYTES).unwrap();
  let offset_bound_payload = offset_bound_chained_headers_payload(payload_start, 4_096, count);
  let (mut log, _) = recovered(file(87));
  let bad = append_for(&mut log, Tool::Git, 101, 1, &offset_bound_payload);
  let secs = log.sections(&bad).unwrap();
  assert_eq!(secs[1].offset, payload_start);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: bad.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let total_len = sim.len().unwrap();
  let budget = resync_section_budget(1, total_len).unwrap();
  let mut found = Vec::new();
  let log =
    ChangesetLog::recover(CountingFile::new(sim), 0, |_, located| found.push(*located)).unwrap();
  let reads = log.file().reads();
  let linear_cap = budget + total_len.div_ceil(VERIFY_PIECE as u64) + 16;
  let quadratic = u64::try_from(count * (count + 1) / 2).unwrap();
  assert!(found.is_empty());
  assert!(
    reads >= budget,
    "Case B must non-vacuously chain into frame_sections_budgeted and exhaust section budget (>= {budget} reads), got {reads} reads"
  );
  assert!(
    reads <= linear_cap && reads < quadratic,
    "corrupted-header resync must cap quadratic blowup ({quadratic}) to linear (<= {linear_cap} reads), got {reads} reads"
  );
}

/// Blocker 1 (cross-store seal isolation): Do: corrupt record 1's header mid-file while record 1's
/// payload holds a whole valid record encoded at the exact embedded offset under a foreign store's
/// seal, and record 2 follows under the victim store's seal; recover via `recover_sealed`.
/// Expect: the foreign-seal candidate is rejected and record 2 recovers with exact payload bytes.
#[test]
fn recover_sealed_rejects_foreign_candidates_in_corrupt_span() {
  let victim_seal = [0x33u8; SEAL_BYTES];
  let foreign_seal = [0x99u8; SEAL_BYTES];
  let payload_prefix =
    u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 5 + SECTION_HEAD_BYTES).unwrap();
  let foreign = encoded_record_at(
    foreign_seal,
    payload_prefix,
    Tool::Mercurial,
    202,
    999,
    b"foreign store record",
  );
  let mut log = ChangesetLog::recover_sealed(file(88), 0, victim_seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &foreign);
  let real_bytes = payload(44, 512);
  let r2 = append_for(&mut log, Tool::Subversion, 303, 1, &real_bytes);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let mut found = Vec::new();
  let log =
    ChangesetLog::recover_sealed(sim, 0, victim_seal, |_, located| found.push(*located)).unwrap();
  assert_recovered_payloads(&log, &found, &[(r2, &real_bytes)]);
}

/// Blocker 1 (mid-file bad-trailer isolation): Do: corrupt BOTH record 1's trailer (whose payload
/// holds a whole valid record encoded at offset 0 under the same store seal) AND record 2's
/// header, while record 3 follows.
/// Expect: the embedded record inside record 1 is rejected by offset binding and record 3 recovers
/// whole.
#[test]
fn mid_file_bad_trailer_followed_by_broken_header_never_scans_own_payload() {
  let victim_seal = [0x44u8; SEAL_BYTES];
  let same_seal_forged = encoded_record_at(
    victim_seal,
    0,
    Tool::Mercurial,
    202,
    3,
    b"forged same-seal payload",
  );
  let mut log = ChangesetLog::recover_sealed(file(89), 0, victim_seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &same_seal_forged);
  let r2 = append_for(
    &mut log,
    Tool::Git,
    101,
    2,
    b"second record with broken header",
  );
  let r3_bytes = payload(55, 640);
  let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &r3_bytes);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.end() - 8,
      bit: 1,
      stored: true,
    })
    .unwrap();
  sim
    .inject(Fault::BitFlip {
      offset: r2.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let mut found = Vec::new();
  let log =
    ChangesetLog::recover_sealed(sim, 0, victim_seal, |_, located| found.push(*located)).unwrap();
  assert_recovered_payloads(&log, &found, &[(r3, &r3_bytes)]);
}

/// Round-2 Blocker 2: Do: write a 3-record log (Git, Mercurial, Subversion) and flip EVERY single
/// bit of the middle record (`0..r2.len * 8`, covering header, every section descriptor, payload,
/// and trailer); recover each faulted copy.
/// Expect: 100% of single-bit faults leave both healthy siblings (Git and Subversion) recovered
/// with exact bytes, `log.end() == r3.end()`, and `log.skipped() == 1`.
#[test]
fn every_single_bit_flip_in_middle_record_preserves_both_healthy_siblings() {
  let (mut log, _) = recovered(file(90));
  let git_bytes = payload(61, 32);
  let hg_bytes = vec![0x5Au8];
  let svn_bytes = payload(63, 48);
  let r1 = append_for(&mut log, Tool::Git, 101, 1, &git_bytes);
  let r2 = append_for(&mut log, Tool::Mercurial, 202, 1, &hg_bytes);
  let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &svn_bytes);
  assert_eq!(r2.len * 8, 1_392);
  let image = log.into_file().durable_image().unwrap();
  let start = usize::try_from(r2.offset).unwrap();
  let count = usize::try_from(r2.len).unwrap();
  for byte_idx in 0..count {
    for bit in 0..8u8 {
      let copy = file(91);
      copy.write_all_at(&image, 0).unwrap();
      copy.sync_data().unwrap();
      copy
        .inject(Fault::BitFlip {
          offset: r2.offset + u64::try_from(byte_idx).unwrap(),
          bit,
          stored: true,
        })
        .unwrap();
      let (log, found) = recovered(copy);
      assert_eq!(
        found,
        vec![r1, r3],
        "bit flip at r2+{byte_idx} (file offset {}) bit {bit} lost sibling",
        start + byte_idx
      );
      assert_eq!(
        log.end(),
        r3.end(),
        "bit flip at r2+{byte_idx} bit {bit} rewound log.end()"
      );
      assert_eq!(log.skipped(), 1, "bit flip at r2+{byte_idx} bit {bit}");
      assert_eq!(read_payload(&log, &r1), git_bytes);
      assert_eq!(read_payload(&log, &r3), svn_bytes);
    }
  }
}

/// Encodes a committed record at `target_offset` with `seal` and `grant`.
fn encoded_record_at(
  seal: [u8; SEAL_BYTES],
  target_offset: u64,
  tool: Tool,
  repository: u128,
  grant: u64,
  payload_bytes: &[u8],
) -> Vec<u8> {
  let sim = file(95);
  if target_offset > 0 {
    let pad = vec![0u8; usize::try_from(target_offset).unwrap()];
    sim.write_all_at(&pad, 0).unwrap();
    sim.sync_data().unwrap();
  }
  let mut log = ChangesetLog::recover_sealed(sim, target_offset, seal, |_, _| {}).unwrap();
  let mut record = log
    .begin(Header {
      tool,
      repository,
      sequence: 1,
      judged_over: 0,
      grant,
      work: 77,
      time_ns: 777,
      sections: 2,
    })
    .unwrap();
  record.section(SectionKind::Record, 5).unwrap();
  record.piece(b"heads").unwrap();
  record
    .section(
      SectionKind::Payload,
      u64::try_from(payload_bytes.len()).unwrap(),
    )
    .unwrap();
  record.piece(payload_bytes).unwrap();
  let located = record.commit().unwrap();
  let image = log.into_file().durable_image().unwrap();
  image[usize::try_from(located.offset).unwrap()..usize::try_from(located.end()).unwrap()].to_vec()
}

/// Checks C1 (mid-file broken header followed by healthy record 3) against `forged` under `seal`.
fn assert_c1_forged_rejected(seed: u64, seal: [u8; SEAL_BYTES], forged: &[u8], label: &str) {
  let mut log = ChangesetLog::recover_sealed(file(seed), 0, seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 101, 1, forged);
  let r3_bytes = payload(64, 128);
  let r3 = append_for(&mut log, Tool::Subversion, 303, 1, &r3_bytes);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + 8,
      bit: 2,
      stored: true,
    })
    .unwrap();
  let mut found = Vec::new();
  let log = ChangesetLog::recover_sealed(sim, 0, seal, |_, located| {
    found.push(*located);
  })
  .unwrap();
  assert_eq!(found, vec![r3], "{label}");
  assert_eq!(log.end(), r3.end(), "{label}");
  assert_eq!(read_payload(&log, &r3), r3_bytes, "{label}");
}

/// Checks C2 (zeroed header at EOF) and C3 (zeroed header + trailer at EOF) against `forged`.
fn assert_c2_c3_forged_rejected(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  forged: &[u8],
  zero_trailer: bool,
  label: &str,
) {
  let mut log = ChangesetLog::recover_sealed(file(seed), 0, seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"legit commit");
  let carrier = append_for(&mut log, Tool::Git, 101, 2, forged);
  let sim = log.into_file();
  sim
    .write_all_at(&[0u8; HEADER_BYTES], carrier.offset)
    .unwrap();
  if zero_trailer {
    sim
      .write_all_at(
        &[0u8; TRAILER_BYTES],
        carrier.end() - u64::try_from(TRAILER_BYTES).unwrap(),
      )
      .unwrap();
  }
  sim.sync_data().unwrap();
  let mut found = Vec::new();
  let log = ChangesetLog::recover_sealed(sim, 0, seal, |_, located| {
    found.push(*located);
  })
  .unwrap();
  assert_eq!(found, vec![r1], "{label}");
  assert_eq!(log.end(), r1.end(), "{label}");
}

/// Round-2 Blocker 1 (`SimFile` C1/C2/C3): Do: under a non-zero per-store `seal`, embed a
/// same-grant `SLCS..SLCC` record for repo 202 — both (a) a verbatim offset-0 record sealed with
/// the SAME per-store seal and (b) an unsealed record freshly encoded for the exact nested offset
/// with the same grant — inside repo 101's carrier payload under C1 (mid-file broken header +
/// healthy sibling 3), C2 (zeroed header at EOF), and C3 (zeroed header + trailer torn tail at
/// EOF).
/// Expect: repo 202 is NEVER indexed, repo 303 recovers cleanly on C1, and `log.end()` stops at
/// the last genuine committed record on C2 and C3.
#[test]
fn nested_same_grant_forged_record_never_indexes_in_c1_c2_c3() {
  let seal = [0xA5u8; SEAL_BYTES];
  let payload_prefix =
    u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 5 + SECTION_HEAD_BYTES).unwrap();
  let verbatim_same_seal = encoded_record_at(seal, 0, Tool::Mercurial, 202, 3, b"FORGED same-seal");
  let exact_c1_unsealed = encoded_record_at(
    UNSEALED,
    payload_prefix,
    Tool::Mercurial,
    202,
    3,
    b"FORGED exact-offset c1",
  );
  assert_c1_forged_rejected(92, seal, &verbatim_same_seal, "C1 verbatim same-seal");
  assert_c1_forged_rejected(93, seal, &exact_c1_unsealed, "C1 exact-offset unsealed");

  let r1_len =
    u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 5 + SECTION_HEAD_BYTES + 12 + TRAILER_BYTES)
      .unwrap();
  let exact_eof_unsealed = encoded_record_at(
    UNSEALED,
    r1_len + payload_prefix,
    Tool::Mercurial,
    202,
    3,
    b"FORGED exact-offset eof",
  );
  assert_c2_c3_forged_rejected(
    94,
    seal,
    &verbatim_same_seal,
    false,
    "C2 verbatim same-seal",
  );
  assert_c2_c3_forged_rejected(95, seal, &verbatim_same_seal, true, "C3 verbatim same-seal");
  assert_c2_c3_forged_rejected(
    96,
    seal,
    &exact_eof_unsealed,
    false,
    "C2 exact-offset unsealed",
  );
  assert_c2_c3_forged_rejected(
    97,
    seal,
    &exact_eof_unsealed,
    true,
    "C3 exact-offset unsealed",
  );
}

/// Bytes a section of `kind` can commit with: `raw` itself, except a `Texts` section, which
/// [`Appending::commit`] refuses unless it decodes, so `raw` becomes one entry's path there.
fn committable_body(kind: SectionKind, raw: &[u8]) -> Vec<u8> {
  if kind != SectionKind::Texts {
    return raw.to_vec();
  }
  crate::texts::encode(&[crate::texts::TextEntry {
    path: raw.to_vec(),
    tool_id: vec![0x11u8; 4],
    text: [0x22u8; 32],
    len: 7,
    base: None,
    place: crate::texts::Place {
      payload: [0x33u8; 32],
      offset: 0,
      len: 7,
    },
    form: crate::texts::Form::Raw,
  }])
}

/// Appends a single-section committed record with `kind` and `contents`.
fn append_one_section(
  log: &mut ChangesetLog<SimFile>,
  tool: Tool,
  repository: u128,
  sequence: u64,
  kind: SectionKind,
  contents: &[u8],
) -> Located {
  let mut record = log
    .begin(Header {
      tool,
      repository,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 3,
      work: sequence,
      time_ns: sequence,
      sections: 1,
    })
    .unwrap();
  record
    .section(kind, u64::try_from(contents.len()).unwrap())
    .unwrap();
  if !contents.is_empty() {
    record.piece(contents).unwrap();
  }
  record.commit().unwrap()
}

/// Layout of an ordinary interrupted uncommitted tail at EOF.
#[derive(Clone, Copy, Debug)]
enum UnwrittenTailShape {
  /// One declared section, interrupted mid-payload before `close_section`.
  SingleSection,
  /// One declared section whose full payload arrived before the writer dropped uncommitted.
  SingleSectionFullPayloadNoTrailer,
  /// Two declared sections, interrupted during section 0 before section 1 begins.
  TwoSectionsFirstOpen,
  /// Two declared sections, section 0 (`Record`) closed, section 1 (`Payload`) interrupted mid-write.
  TwoSectionsSecondOpen,
}

/// Runs one ordinary interrupted uncommitted tail recovery with `tail_bytes` written into an
/// unclosed section in `shape` and returns the exact `SimFile` read call count consumed by recovery.
fn measure_unwritten_tail_reads(tail_bytes: u64, shape: UnwrittenTailShape) -> u64 {
  let (mut log, _) = recovered(file(98));
  let committed = append_one_section(
    &mut log,
    Tool::Git,
    11,
    1,
    SectionKind::Payload,
    b"committed control",
  );
  let sections = match shape {
    UnwrittenTailShape::SingleSection | UnwrittenTailShape::SingleSectionFullPayloadNoTrailer => 1,
    UnwrittenTailShape::TwoSectionsFirstOpen | UnwrittenTailShape::TwoSectionsSecondOpen => 2,
  };
  let declared = match shape {
    UnwrittenTailShape::SingleSectionFullPayloadNoTrailer => tail_bytes,
    _ => tail_bytes + 1,
  };
  {
    let mut uncommitted = log
      .begin(Header {
        tool: Tool::Git,
        repository: 11,
        sequence: 2,
        judged_over: 1,
        grant: 3,
        work: 2,
        time_ns: 2,
        sections,
      })
      .unwrap();
    if matches!(shape, UnwrittenTailShape::TwoSectionsSecondOpen) {
      uncommitted.section(SectionKind::Record, 5).unwrap();
      uncommitted.piece(b"heads").unwrap();
    }
    uncommitted.section(SectionKind::Payload, declared).unwrap();
    uncommitted
      .piece(&vec![b'd'; usize::try_from(tail_bytes).unwrap()])
      .unwrap();
  }
  let disk = log.into_file();
  let before = disk.stats().unwrap().reads;
  let (reopened, records) = recovered(disk);
  assert_eq!(records, vec![committed]);
  assert_eq!(reopened.end(), committed.end());
  assert_eq!(reopened.skipped(), 0);
  reopened.file().stats().unwrap().reads - before
}

/// Asserts that recovery of `shape` performs the exact same `SimFile` read call count across
/// 4 KiB, 64 KiB, and 1 MiB uncommitted tail payloads.
fn assert_constant_tail_reads(shape: UnwrittenTailShape) {
  let reads_4k = measure_unwritten_tail_reads(4_096, shape);
  let reads_64k = measure_unwritten_tail_reads(65_536, shape);
  let reads_1m = measure_unwritten_tail_reads(1_048_576, shape);
  assert!(reads_4k > 0, "{shape:?}: recovery must read the log");
  assert_eq!(
    reads_4k, reads_64k,
    "{shape:?}: 4 KiB ({reads_4k}) vs 64 KiB ({reads_64k}) reads"
  );
  assert_eq!(
    reads_4k, reads_1m,
    "{shape:?}: 4 KiB ({reads_4k}) vs 1 MiB ({reads_1m}) reads"
  );
}

/// Do: commit one record, append an interrupted uncommitted tail (unclosed section head) with
/// payloads of 4 KiB, 64 KiB, and 1 MiB across 1-section and 2-section layouts, and recover.
/// Expect: only the committed prefix recovers, `skipped() == 0`, and `SimFile` read call counts
/// are strictly identical across all three payload sizes (O(1) reads, never scanning the tail).
#[test]
fn ordinary_interrupted_uncommitted_tail_reads_constant_calls_across_tail_sizes() {
  for shape in [
    UnwrittenTailShape::SingleSection,
    UnwrittenTailShape::SingleSectionFullPayloadNoTrailer,
    UnwrittenTailShape::TwoSectionsFirstOpen,
    UnwrittenTailShape::TwoSectionsSecondOpen,
  ] {
    assert_constant_tail_reads(shape);
  }
}

/// Verifies that zeroing the 16-byte section head at `head_offset` turns it to all zeros and that
/// recovery still resynchronizes past `middle` to recover `prefix` and `trailing`.
fn assert_zeroed_empty_section_recovers_siblings(
  sim: SimFile,
  head_offset: u64,
  (prefix, trailing): (Located, Located),
  trailing_bytes: &[u8],
  label: &str,
) {
  sim
    .write_all_at(&[0u8; SECTION_HEAD_BYTES], head_offset)
    .unwrap();
  sim.sync_data().unwrap();
  let mut head = [0u8; SECTION_HEAD_BYTES];
  sim.read_exact_at(&mut head, head_offset).unwrap();
  assert_eq!(
    head, [0u8; SECTION_HEAD_BYTES],
    "{label}: zeroing must produce an all-zero section head"
  );
  let (log, found) = recovered(sim);
  assert_eq!(found, vec![prefix, trailing], "{label}");
  assert_eq!(log.end(), trailing.end(), "{label}");
  assert_eq!(log.skipped(), 1, "{label}");
  assert_eq!(read_payload(&log, &trailing), trailing_bytes, "{label}");
}

/// Do: commit `[prefix, middle, trailing]` where `middle` contains a 0-byte section whose 16-byte
/// closed head is zeroed — covering single-section records, a 0-byte first section followed by
/// another section, and a 0-byte last section after a closed first section — and recover.
/// Expect: recovery never mistakes the zeroed head for an unwritten tail; linear resync skips
/// `middle` (`skipped() == 1`) and recovers both `prefix` and `trailing` intact.
#[test]
fn zeroed_empty_section_head_still_recovers_trailing_sibling() {
  let trailing_bytes = payload(77, 64);

  // Single-section 0-byte middle records (last section -> commit trailer sits at `bytes_at`).
  for (kind, label) in [
    (SectionKind::Record, "1-sec empty Record"),
    (SectionKind::Payload, "1-sec empty Payload"),
    (SectionKind::Names, "1-sec empty Names"),
  ] {
    let (mut log, _) = recovered(file(99));
    let prefix = append_for(&mut log, Tool::Git, 101, 1, b"prefix");
    let middle = append_one_section(&mut log, Tool::Git, 101, 2, kind, &[]);
    let trailing = append_for(&mut log, Tool::Subversion, 303, 1, &trailing_bytes);
    let head_offset = middle.offset + u64::try_from(HEADER_BYTES).unwrap();
    assert_zeroed_empty_section_recovers_siblings(
      log.into_file(),
      head_offset,
      (prefix, trailing),
      &trailing_bytes,
      label,
    );
  }

  // Two-section middle record: 0-byte first section (`remaining_sections == 1`, next head at `bytes_at`).
  let (mut log, _) = recovered(file(100));
  let prefix = append_for(&mut log, Tool::Git, 101, 1, b"prefix");
  let middle = {
    let mut rec = log.begin(header(2, 2)).unwrap();
    rec.section(SectionKind::Record, 0).unwrap();
    rec.section(SectionKind::Payload, 5).unwrap();
    rec.piece(b"after").unwrap();
    rec.commit().unwrap()
  };
  let trailing = append_for(&mut log, Tool::Subversion, 303, 1, &trailing_bytes);
  let first_head = middle.offset + u64::try_from(HEADER_BYTES).unwrap();
  assert_zeroed_empty_section_recovers_siblings(
    log.into_file(),
    first_head,
    (prefix, trailing),
    &trailing_bytes,
    "2-sec empty first Record",
  );

  // Two-section middle record: 0-byte last section (`remaining_sections == 0`, trailer at `bytes_at`).
  let (mut log, _) = recovered(file(101));
  let prefix = append_for(&mut log, Tool::Git, 101, 1, b"prefix");
  let middle = append_for(&mut log, Tool::Mercurial, 202, 1, &[]);
  let trailing = append_for(&mut log, Tool::Subversion, 303, 1, &trailing_bytes);
  let second_head = middle.offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 5).unwrap();
  assert_zeroed_empty_section_recovers_siblings(
    log.into_file(),
    second_head,
    (prefix, trailing),
    &trailing_bytes,
    "2-sec empty last Payload",
  );
}

/// Do: commit `[prefix, middle, trailing]` where `middle` has a 5-byte `Record` section followed
/// by a 256-byte all-zero `Payload` section; flip bit 6 of section 0's length (`5 -> 69`) so
/// framing lands inside section 1's zero payload bytes.
/// Expect: recovery verifies section 0's CRC before trusting the all-zero head at section 1,
/// falls back to linear resync, skips `middle` (`skipped() == 1`), and recovers `trailing`.
#[test]
fn single_bit_flip_in_section_len_landing_in_zero_payload_still_recovers_trailing_sibling() {
  let trailing_bytes = payload(78, 96);
  let (mut log, _) = recovered(file(102));
  let prefix = append_for(&mut log, Tool::Git, 101, 1, b"prefix");
  let middle = append_for(&mut log, Tool::Mercurial, 202, 1, &[0u8; 256]);
  let trailing = append_for(&mut log, Tool::Subversion, 303, 1, &trailing_bytes);
  let len_byte_offset = middle.offset + u64::try_from(HEADER_BYTES + S_LEN).unwrap();
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: len_byte_offset,
      bit: 6,
      stored: true,
    })
    .unwrap();
  let (log, found) = recovered(sim);
  assert_eq!(found, vec![prefix, trailing]);
  assert_eq!(log.end(), trailing.end());
  assert_eq!(log.skipped(), 1);
  assert_eq!(read_payload(&log, &trailing), trailing_bytes);
}

/// Appends a record with arbitrary `(kind, payload)` sections under `seal`.
fn append_sections(
  log: &mut ChangesetLog<SimFile>,
  tool: Tool,
  repository: u128,
  sections: &[(SectionKind, &[u8])],
) -> Located {
  let mut record = log
    .begin(Header {
      tool,
      repository,
      sequence: 1,
      judged_over: 0,
      grant: 3,
      work: 1,
      time_ns: 1,
      sections: u16::try_from(sections.len()).unwrap(),
    })
    .unwrap();
  for (kind, bytes) in sections {
    record
      .section(*kind, u64::try_from(bytes.len()).unwrap())
      .unwrap();
    if !bytes.is_empty() {
      record.piece(bytes).unwrap();
    }
  }
  record.commit().unwrap()
}

/// Zeroes `[fault_start, fault_start + fault_len)` in `image` and verifies recovery skips the
/// damaged middle record, keeps `[prefix, hg, svn]`, preserves `log.end() == svn.end()`, and
/// appending a 5th record leaves `hg` and `svn` bytes intact on disk across reopen.
fn assert_zeroed_mid_section_recovers_siblings(
  image: &[u8],
  seal: [u8; SEAL_BYTES],
  (fault_start, fault_len): (u64, usize),
  (prefix, hg, svn): (Located, Located, Located),
  label: &str,
) {
  let mut damaged = image.to_vec();
  let start = usize::try_from(fault_start).unwrap();
  damaged[start..start + fault_len].fill(0);
  let sim = file(105);
  sim.write_all_at(&damaged, 0).unwrap();
  sim.sync_data().unwrap();
  let mut found = Vec::new();
  let mut log = ChangesetLog::recover_sealed(sim, 0, seal, |_, entry| found.push(*entry)).unwrap();
  assert_eq!(found, vec![prefix, hg, svn], "{label}: lost siblings");
  assert_eq!(log.end(), svn.end(), "{label}: rewound log.end()");
  assert_eq!(log.skipped(), 1, "{label}: skipped count");
  let next = append_sections(
    &mut log,
    Tool::Git,
    55,
    &[(SectionKind::Payload, &payload(99, 2_048))],
  );
  assert_eq!(next.offset, svn.end(), "{label}: next append offset");
  let after = log.into_file().durable_image().unwrap();
  let hg_start = usize::try_from(hg.offset).unwrap();
  let svn_end = usize::try_from(svn.end()).unwrap();
  assert_eq!(
    &after[hg_start..svn_end],
    &image[hg_start..svn_end],
    "{label}: next append overwrote healthy siblings"
  );
}

/// Round-3 Blocker 1 (`Z1..Z5`, `media_sector`): Do: zero 16 B, 512 B, and 4 KiB spans starting at
/// a committed middle record's section head (single-section, 2-section last head, 3-section middle
/// head, and aligned 512 B / 4 KiB storage sectors), recover, and append a new record.
/// Expect: all-zero section heads never trigger `UnwrittenTail`; linear resync recovers 100% of
/// trailing Hg/SVN siblings, keeps `log.end() == svn.end()`, and the next append preserves healthy
/// sibling bytes intact.
#[test]
fn zeroed_section_head_mid_file_recovers_trailing_siblings_and_preserves_them_on_append() {
  let seal = [0x53u8; SEAL_BYTES];
  let hg_bytes = payload(9, 300);
  let svn_bytes = payload(11, 300);

  // Z1/Z4 (16 B last head of 2-section record) & Z2 (4 KiB page starting at last head).
  for (label, pad_len, payload_len, fault_len) in [
    (
      "Z1 16B last head",
      1_000usize,
      8_192usize,
      SECTION_HEAD_BYTES,
    ),
    ("Z2 4KiB page at last head", 4_096, 65_536, 4_096),
  ] {
    let mut log = ChangesetLog::recover_sealed(file(103), 0, seal, |_, _| {}).unwrap();
    let prefix = append_sections(
      &mut log,
      Tool::Git,
      11,
      &[(SectionKind::Payload, &payload(7, pad_len))],
    );
    let rec_part = payload(1, 200);
    let pay_part = payload(2, payload_len);
    let middle = append_sections(
      &mut log,
      Tool::Git,
      22,
      &[
        (SectionKind::Record, &rec_part),
        (SectionKind::Payload, &pay_part),
      ],
    );
    let hg = append_sections(
      &mut log,
      Tool::Mercurial,
      33,
      &[(SectionKind::Payload, &hg_bytes)],
    );
    let svn = append_sections(
      &mut log,
      Tool::Subversion,
      44,
      &[(SectionKind::Payload, &svn_bytes)],
    );
    let last_head = middle.offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 200).unwrap();
    let image = log.into_file().durable_image().unwrap();
    assert_zeroed_mid_section_recovers_siblings(
      &image,
      seal,
      (last_head, fault_len),
      (prefix, hg, svn),
      label,
    );
  }

  // Z3 (single-section record, prior_sections == 0) & Z5 (middle head of 3-section record).
  {
    let mut log = ChangesetLog::recover_sealed(file(104), 0, seal, |_, _| {}).unwrap();
    let prefix = append_sections(
      &mut log,
      Tool::Git,
      11,
      &[(SectionKind::Payload, &payload(7, 512))],
    );
    let middle = append_sections(
      &mut log,
      Tool::Git,
      22,
      &[(SectionKind::Payload, &payload(2, 4_096))],
    );
    let hg = append_sections(
      &mut log,
      Tool::Mercurial,
      33,
      &[(SectionKind::Payload, &hg_bytes)],
    );
    let svn = append_sections(
      &mut log,
      Tool::Subversion,
      44,
      &[(SectionKind::Payload, &svn_bytes)],
    );
    let head = middle.offset + u64::try_from(HEADER_BYTES).unwrap();
    let image = log.into_file().durable_image().unwrap();
    assert_zeroed_mid_section_recovers_siblings(
      &image,
      seal,
      (head, SECTION_HEAD_BYTES),
      (prefix, hg, svn),
      "Z3 single-section head",
    );
  }
  {
    let mut log = ChangesetLog::recover_sealed(file(106), 0, seal, |_, _| {}).unwrap();
    let prefix = append_sections(
      &mut log,
      Tool::Git,
      11,
      &[(SectionKind::Payload, &payload(7, 512))],
    );
    let middle = append_sections(
      &mut log,
      Tool::Git,
      22,
      &[
        (SectionKind::Record, &payload(1, 200)),
        (SectionKind::Payload, &payload(2, 4_096)),
        (SectionKind::Work, &payload(4, 512)),
      ],
    );
    let hg = append_sections(
      &mut log,
      Tool::Mercurial,
      33,
      &[(SectionKind::Payload, &hg_bytes)],
    );
    let svn = append_sections(
      &mut log,
      Tool::Subversion,
      44,
      &[(SectionKind::Payload, &svn_bytes)],
    );
    let mid_head = middle.offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + 200).unwrap();
    let image = log.into_file().durable_image().unwrap();
    assert_zeroed_mid_section_recovers_siblings(
      &image,
      seal,
      (mid_head, SECTION_HEAD_BYTES),
      (prefix, hg, svn),
      "Z5 3-section middle head",
    );
  }

  // Aligned 512 B and 4 KiB storage sector loss right at middle record's section head (media_sector).
  let overhead = HEADER_BYTES + SECTION_HEAD_BYTES + TRAILER_BYTES;
  for sector in [512usize, 4_096] {
    let mut log = ChangesetLog::recover_sealed(file(107), 0, seal, |_, _| {}).unwrap();
    let first_payload = vec![b'p'; sector - overhead - HEADER_BYTES];
    let prefix = append_sections(
      &mut log,
      Tool::Git,
      1,
      &[(SectionKind::Payload, &first_payload)],
    );
    let _middle = append_sections(
      &mut log,
      Tool::Git,
      2,
      &[(SectionKind::Payload, &vec![b'm'; 2 * sector])],
    );
    let hg = append_sections(
      &mut log,
      Tool::Mercurial,
      3,
      &[(SectionKind::Payload, b"healthy Hg")],
    );
    let svn = append_sections(
      &mut log,
      Tool::Subversion,
      4,
      &[(SectionKind::Payload, b"healthy SVN")],
    );
    let image = log.into_file().durable_image().unwrap();
    assert_zeroed_mid_section_recovers_siblings(
      &image,
      seal,
      (u64::try_from(sector).unwrap(), sector),
      (prefix, hg, svn),
      &format!("media_sector {sector}B"),
    );
  }
}

/// Verifies every single-bit flip across all 48 bytes of `encoded` (including `P_FORMAT`)
/// classifies as `SealPreamble::Damaged` so media bit-flips can recover from `rows`'s backup seal.
fn assert_preamble_bitflips_rejected(encoded: [u8; SEAL_PREAMBLE_BYTES]) {
  for byte_idx in 0..SEAL_PREAMBLE_BYTES {
    for bit in 0..8u8 {
      let mut flipped = encoded;
      flipped[byte_idx] ^= 1u8 << bit;
      let decoded = decode_seal_preamble(&flipped);
      assert_eq!(
        decoded,
        SealPreamble::Damaged,
        "flip at preamble+{byte_idx} bit {bit}"
      );
    }
  }
}

/// Verifies `ChangesetLog::recover_sealed` from offset 0 steps cleanly past a matching `SLSE`
/// preamble with `skipped() == 0` and recovers trailing records intact.
fn assert_recover_from_zero_steps_past_preamble(
  seal: [u8; SEAL_BYTES],
  encoded: &[u8; SEAL_PREAMBLE_BYTES],
) {
  let sim = file(108);
  sim.write_all_at(encoded, 0).unwrap();
  sim.sync_data().unwrap();
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let first = append_sections(
    &mut log,
    Tool::Git,
    11,
    &[(SectionKind::Payload, b"after preamble")],
  );
  assert_eq!(first.offset, start);
  let mut found = Vec::new();
  let reopened = ChangesetLog::recover_sealed(log.into_file(), 0, seal, |_, entry| {
    found.push(*entry);
  })
  .unwrap();
  assert_eq!(
    (found, reopened.end(), reopened.skipped()),
    (vec![first], first.end(), 0)
  );
}

/// Round-3 Blocker 2 / Round-4 B2: Do: round-trip `encode_seal_preamble` / `decode_seal_preamble`,
/// flip every single bit across all 48 bytes, feed all-zeroes, legacy `FORMAT = 1` `SLCS`, valid-CRC
/// future `FORMAT + 1` `SLSE`, and truncated `SLSE`, and recover a `ChangesetLog` starting at
/// offset 0 over an `SLSE`-prefixed file.
/// Expect: valid `FORMAT = 3` preambles decode identically; `SLCS` v1 yields `UnsupportedFormat(1)`;
/// checksummed `SLSE` `FORMAT + 1` yields `UnsupportedFormat(FORMAT + 1)`; all-zeroes, truncated,
/// and EVERY single-bit flip across all 48 bytes (including `P_FORMAT`) yield `Damaged`; and
/// `recover_sealed` from 0 steps past a matching `SLSE` preamble cleanly with `skipped() == 0`.
#[test]
fn seal_preamble_round_trips_and_refuses_foreign_formats_and_damage() {
  let seal = [0x6Bu8; SEAL_BYTES];
  let encoded = encode_seal_preamble(&seal);
  assert_eq!(
    (
      encoded.len(),
      decode_seal_preamble(&encoded),
      decode_seal_preamble(&[0u8; SEAL_PREAMBLE_BYTES]),
      decode_seal_preamble(&encoded[..SEAL_PREAMBLE_BYTES - 1]),
    ),
    (
      SEAL_PREAMBLE_BYTES,
      SealPreamble::Valid(seal),
      SealPreamble::Damaged,
      SealPreamble::Damaged,
    )
  );
  assert_preamble_bitflips_rejected(encoded);

  let mut legacy_slcs = [0u8; SEAL_PREAMBLE_BYTES];
  legacy_slcs[..4].copy_from_slice(b"SLCS");
  legacy_slcs[4..6].copy_from_slice(&1u16.to_le_bytes());
  let mut future_slse = encoded;
  future_slse[P_FORMAT..P_RESERVED].copy_from_slice(&(FORMAT + 1).to_le_bytes());
  let future_crc = mantle_crc::crc32c(&future_slse[..SEAL_PREAMBLE_COVERED]);
  future_slse[SEAL_PREAMBLE_COVERED..P_CRC_COMPLEMENT].copy_from_slice(&future_crc.to_le_bytes());
  future_slse[P_CRC_COMPLEMENT..SEAL_PREAMBLE_BYTES].copy_from_slice(&(!future_crc).to_le_bytes());
  assert_eq!(
    (
      decode_seal_preamble(&legacy_slcs),
      decode_seal_preamble(&future_slse),
    ),
    (
      SealPreamble::UnsupportedFormat(1),
      SealPreamble::UnsupportedFormat(FORMAT + 1),
    )
  );
  assert_recover_from_zero_steps_past_preamble(seal, &encoded);
}

/// Round-4 Truncation Check: Do: call `ChangesetLog::recover_sealed` with `from > file.len()`
/// (both a 20-byte file with `from = 48` and a 48-byte file with `from = 256`).
/// Expect: `Err(LogError::Corrupt(_))` without mutating the file.
#[test]
fn recover_sealed_refuses_recovery_offset_past_log_end() {
  let seal = [0x5Au8; SEAL_BYTES];
  let preamble = encode_seal_preamble(&seal);

  let short = file(109);
  short.write_all_at(&preamble[..20], 0).unwrap();
  short.sync_data().unwrap();
  let err_short = ChangesetLog::recover_sealed(
    short,
    u64::try_from(SEAL_PREAMBLE_BYTES).unwrap(),
    seal,
    |_, _| {},
  );
  assert!(
    matches!(err_short, Err(LogError::Corrupt(_))),
    "from=48 on 20-byte log must refuse Corrupt, got {err_short:?}"
  );

  let only_preamble = file(110);
  only_preamble.write_all_at(&preamble, 0).unwrap();
  only_preamble.sync_data().unwrap();
  let err_applied = ChangesetLog::recover_sealed(only_preamble, 256, seal, |_, _| {});
  assert!(
    matches!(err_applied, Err(LogError::Corrupt(_))),
    "from=256 on 48-byte log must refuse Corrupt, got {err_applied:?}"
  );
}

/// Round-4 `close_section` Ordering: Do: open a 1-section record declaring 16 bytes, write only 4
/// bytes, trigger `close_section` via a failing `open_section` call, and then call `commit_open`.
/// Expect: both `open_section` and the subsequent `commit_open` refuse `LogError::OutOfOrder`
/// instead of committing a record with an unclosed `0x80` section head, leaving `log.end()` at 0.
#[test]
fn close_section_refuses_commit_after_incomplete_section_error() {
  let (mut log, _) = recovered(file(111));
  log.open_record(header(1, 1)).unwrap();
  log.open_section(SectionKind::Payload, 16).unwrap();
  log.open_piece(b"part").unwrap();
  let next_err = log.open_section(SectionKind::Record, 4);
  assert!(
    matches!(next_err, Err(LogError::OutOfOrder(_))),
    "opening a second section before finishing the first must refuse, got {next_err:?}"
  );
  let commit_err = log.commit_open();
  assert!(
    matches!(commit_err, Err(LogError::OutOfOrder(_))),
    "commit after failed close_section must refuse instead of committing unclosed 0x80 head, got {commit_err:?}"
  );
  assert_eq!(log.end(), 0);
}

/// Verifies that a damaged committed 3-block record at the log tail (with or without a following
/// uncommitted torn tail) advances `log.end()` past its `SLCC` trailer and keeps its intact blocks
/// untouched across the next append.
fn assert_damaged_tail_preserved(seed: u64, with_torn_tail: bool) {
  let (mut log, _) = recovered(file(seed));
  let r1 = append_for(&mut log, Tool::Git, 101, 1, b"healthy first");
  let big = payload(77, 12_288);
  let r2 = append_for(&mut log, Tool::Mercurial, 202, 1, &big);
  let r2_payload = log.sections(&r2).unwrap()[1];
  if with_torn_tail {
    let mut torn = log.begin(header(2, 1)).unwrap();
    torn.section(SectionKind::Payload, 4_096).unwrap();
    torn.piece(&vec![0xEE; 1_024]).unwrap();
  }
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r2_payload.offset + 5_000,
      bit: 3,
      stored: true,
    })
    .unwrap();
  let image_before = sim.durable_image().unwrap();
  let (mut reopened, found) = recovered(sim);
  assert_eq!(
    (found, reopened.skipped(), reopened.end()),
    (vec![r1], 1, r2.end()),
    "with_torn_tail={with_torn_tail}"
  );
  let r3 = append_for(
    &mut reopened,
    Tool::Subversion,
    303,
    1,
    b"next landing after damaged committed tail",
  );
  let image_after = reopened.into_file().durable_image().unwrap();
  let b0_start = usize::try_from(r2_payload.offset).unwrap();
  let b0_end = b0_start + 4_096;
  let b2_start = b0_start + 8_192;
  let b2_end = b0_start + 12_288;
  assert_eq!(
    (
      r3.offset,
      &image_after[b0_start..b0_end],
      &image_after[b2_start..b2_end],
    ),
    (
      r2.end(),
      &image_before[b0_start..b0_end],
      &image_before[b2_start..b2_end],
    ),
    "with_torn_tail={with_torn_tail}"
  );
}

/// Round-5 Suggestion 4: Do: commit `r1` and a 3-block tail record `r2`, flip 1 bit in `r2`'s
/// middle block (keeping `r2`'s header, section heads, blocks 0 & 2, and `SLCC` trailer intact),
/// optionally follow with an uncommitted torn tail, recover, and append `r3`.
/// Expect: `r2` is skipped (`skipped() == 1`, not indexed in `found`), `log.end()` advances to
/// `r2.end()` (never rewinding into `r2`), `r3` lands at `r2.end()` (overwriting only any
/// uncommitted torn tail), and `r2`'s intact block 0 and block 2 bytes survive byte-for-byte.
#[test]
fn damaged_last_committed_record_preserves_intact_bytes_across_next_append() {
  assert_damaged_tail_preserved(112, false);
  assert_damaged_tail_preserved(113, true);
}

/// Checks every 1-, 2-, and 3-bit flip on `tag` is refused by `SectionKind::from_byte`.
fn assert_up_to_3bit_flips_rejected(kind: SectionKind) {
  let tag = kind.byte();
  assert_eq!(SectionKind::from_byte(tag), Some(kind));
  assert!(tag.count_ones() == 4 && tag.count_zeros() == 4);
  for mask in 1u8..=u8::MAX {
    if mask.count_ones() <= 3 {
      assert_eq!(
        SectionKind::from_byte(tag ^ mask),
        None,
        "{kind:?} tag {tag:#04x} ^ {mask:#04x} must not decode"
      );
    }
  }
}

/// Verifies `^ 0x01` bit-flip in `S_KIND` AND a 4-bit rewrite of `S_KIND` to `other`
/// both fail `sections_in` immediately via Hamming(8,4) + `S_TAG`, and independently verifies that
/// a mismatched `Section.kind` still fails `Section::verify_bytes`, `Section::crc_verifier`, and
/// `verified_identity_of_section`.
fn assert_s_kind_flip_and_rewrite_rejected(seed: u64, kind: SectionKind, other: SectionKind) {
  let body_bytes = committable_body(kind, b"section-kind-integrity-payload");
  let body = body_bytes.as_slice();
  let (mut log, _) = recovered(file(seed));
  let seal = log.seal();
  let loc = append_one_section(&mut log, Tool::Mercurial, 7, 1, kind, body);
  let head_off = loc.offset + u64::try_from(HEADER_BYTES).unwrap();
  let original_sec = log.sections(&loc).unwrap()[0];

  // Single-bit flip in `S_KIND` -> `sections_in` immediately rejects the head.
  let sim = log.into_file();
  let image = sim.durable_image().unwrap();
  sim
    .inject(Fault::BitFlip {
      offset: head_off,
      bit: 0,
      stored: true,
    })
    .unwrap();
  assert!(matches!(
    sections_in(&sim, &loc, &seal),
    Err(LogError::Corrupt("a section's head"))
  ));

  // 4-bit rewrite of `S_KIND` to another valid `SectionKind` -> `S_TAG` refuses
  // immediately inside `sections_in` before any body bytes are read.
  let forged = file(seed + 100);
  forged.write_all_at(&image, 0).unwrap();
  forged.write_all_at(&[other.byte()], head_off).unwrap();
  forged.sync_data().unwrap();
  assert!(matches!(
    sections_in(&forged, &loc, &seal),
    Err(LogError::Corrupt("a section's head"))
  ));

  // Defense-in-depth: header-bound `SectionCrc` also refuses a mismatched `Section.kind`.
  let forged_sec = Section {
    kind: other,
    ..original_sec
  };
  let mut stream_crc = forged_sec.crc_verifier();
  stream_crc.update(body);
  let mut buf = Vec::new();
  assert!(matches!(
    (
      forged_sec.verify_bytes(body),
      stream_crc.finish(),
      verified_identity_of_section(&forged, &forged_sec, &mut buf),
    ),
    (
      Err(LogError::Corrupt("a section's bytes")),
      Err(LogError::Corrupt("a section's bytes")),
      Err(LogError::Corrupt("a section's bytes")),
    )
  ));
}

/// Round-7 Blocker 2 + Round-8 Blocker 2 (A-946): Do: check pairwise Hamming distance `>= 4`
/// across all five `SectionKind` wire bytes (and distance 4 from `0x00`/`0xFF`), reject every
/// 1-, 2-, and 3-bit flip in `S_KIND`, test `^ 0x01` flips on `Texts`, `Payload`, and `Record`
/// heads, and test 4-bit rewrites across every `(kind, other)` pair including
/// `Texts -> Work`, `Payload -> Work`, and `Record -> Work`.
/// Expect: every 1..=3-bit flip AND every 4-bit `S_KIND` rewrite fails `sections_in` immediately
/// with `Corrupt("a section's head")` via `S_TAG`, and defense-in-depth `SectionCrc` also rejects
/// any kind mismatch.
#[test]
fn s_kind_hamming_and_header_bound_crc_reject_flips_and_rewrites() {
  let all = [
    SectionKind::Record,
    SectionKind::Payload,
    SectionKind::Work,
    SectionKind::Names,
    SectionKind::Texts,
  ];
  for (idx, &a) in all.iter().enumerate() {
    assert_up_to_3bit_flips_rejected(a);
    for &b in all.iter().skip(idx + 1) {
      assert!(
        (a.byte() ^ b.byte()).count_ones() >= 4,
        "{a:?} and {b:?} must have Hamming distance >= 4"
      );
    }
  }
  assert_s_kind_flip_and_rewrite_rejected(120, SectionKind::Texts, SectionKind::Work);
  assert_s_kind_flip_and_rewrite_rejected(121, SectionKind::Payload, SectionKind::Work);
  assert_s_kind_flip_and_rewrite_rejected(122, SectionKind::Record, SectionKind::Work);
  assert_s_kind_flip_and_rewrite_rejected(123, SectionKind::Texts, SectionKind::Names);
}

/// Round-8 Blocker 2 (`S_TAG` field coverage + recovery isolation, A-946): Do: encode a closed
/// section head at `head_offset` under a non-zero `seal`, then tamper with each field (`S_KIND`
/// across all 4 other valid kinds, `S_FLAGS`, `S_TAG`, `S_LEN`, `S_CRC`, wrong `head_offset`,
/// wrong `seal`), and verify `recover_sealed` skips a record with a 4-bit `S_KIND` rewrite and
/// recovers a healthy trailing sibling.
/// Expect: every tamper fails `decode_section_head` immediately (`None`), and `recover_sealed`
/// skips the tampered record (`skipped() == 1`) while recovering the healthy trailing sibling.
#[test]
fn s_tag_authenticates_closed_section_head_fields_offset_and_seal() {
  let seal = [0x5Au8; SEAL_BYTES];
  let head_offset = 120u64;
  let crc = section_crc_seed(SectionKind::Texts, 42);
  let mut head = [0u8; SECTION_HEAD_BYTES];
  encode_section_head(SectionKind::Texts, 42, crc, head_offset, &seal, &mut head);
  assert_eq!(
    decode_section_head(&head, head_offset, &seal),
    Some((SectionKind::Texts, 42, crc))
  );
  // Every 4-bit rewrite to another valid SectionKind fails immediately.
  for other in [
    SectionKind::Record,
    SectionKind::Payload,
    SectionKind::Work,
    SectionKind::Names,
  ] {
    let mut tampered = head;
    tampered[0] = other.byte();
    assert_eq!(decode_section_head(&tampered, head_offset, &seal), None);
  }
  // Tampering with S_FLAGS, S_TAG, S_LEN, S_CRC, head_offset, or seal fails immediately.
  for byte_at in [
    S_FLAGS,
    S_TAG,
    S_TAG + 1,
    S_LEN,
    S_LEN + 7,
    S_CRC,
    S_CRC + 3,
  ] {
    let mut tampered = head;
    tampered[byte_at] ^= 0x01;
    assert_eq!(
      decode_section_head(&tampered, head_offset, &seal),
      None,
      "flip at section head byte {byte_at} must fail S_TAG"
    );
  }
  assert_eq!(decode_section_head(&head, head_offset + 16, &seal), None);
  let mut wrong_seal = seal;
  wrong_seal[0] ^= 0x01;
  assert_eq!(decode_section_head(&head, head_offset, &wrong_seal), None);

  // Recovery isolation: 4-bit S_KIND rewrite in record 1 causes recover_sealed to skip record 1
  // and recover healthy sibling record 2 cleanly.
  let sim = file(124);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let r1 = append_one_section(
    &mut log,
    Tool::Mercurial,
    1,
    1,
    SectionKind::Texts,
    &committable_body(SectionKind::Texts, b"rec-1"),
  );
  let r2 = append_one_section(
    &mut log,
    Tool::Mercurial,
    2,
    1,
    SectionKind::Payload,
    b"rec-2",
  );
  let sim = log.into_file();
  let sec_head_off = r1.offset + u64::try_from(HEADER_BYTES).unwrap();
  sim
    .write_all_at(&[SectionKind::Work.byte()], sec_head_off)
    .unwrap();
  sim.sync_data().unwrap();
  let mut found = Vec::new();
  let recovered = ChangesetLog::recover_sealed(sim, 0, seal, |_, loc| found.push(*loc)).unwrap();
  assert_eq!(
    (recovered.skipped(), found.as_slice()),
    (1, [r2].as_slice())
  );
}

/// Verifies pinned golden seal-preamble vectors: `FORMAT = 1` (`SLCS`), `FORMAT = 2` (`SLSE`),
/// `FORMAT = 3` (`SLSE`), and future `FORMAT = 5` (`SLSE`) are rejected with `UnsupportedFormat`,
/// while `FORMAT = 4` (`SLSE`) round-trips byte-for-byte. Returns the pinned `FORMAT = 4` preamble.
fn assert_golden_seal_preambles(seal: &[u8; SEAL_BYTES]) -> [u8; SEAL_PREAMBLE_BYTES] {
  // Pinned golden FORMAT = 1 legacy SLCS leading 48 bytes (H_FORMAT = 1 LE at bytes 4..6).
  const V1_SLCS: [u8; SEAL_PREAMBLE_BYTES] = [
    0x53, 0x4c, 0x43, 0x53, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
  ];
  assert_eq!(
    decode_seal_preamble(&V1_SLCS),
    SealPreamble::UnsupportedFormat(1)
  );

  // Pinned golden FORMAT = 2 SLSE 48-byte preamble (P_FORMAT = 2 LE, pinned CRC-32C + !CRC).
  const V2_SLSE: [u8; SEAL_PREAMBLE_BYTES] = [
    0x53, 0x4c, 0x53, 0x45, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
    0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
    0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x74, 0xf9, 0x14, 0x3d, 0x8b, 0x06, 0xeb, 0xc2,
  ];
  assert_eq!(
    decode_seal_preamble(&V2_SLSE),
    SealPreamble::UnsupportedFormat(2)
  );

  // Pinned golden FORMAT = 3 SLSE 48-byte preamble (P_FORMAT = 3 LE, pinned CRC-32C + !CRC).
  const V3_SLSE: [u8; SEAL_PREAMBLE_BYTES] = [
    0x53, 0x4c, 0x53, 0x45, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
    0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
    0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0xc8, 0x42, 0xd8, 0x0e, 0x37, 0xbd, 0x27, 0xf1,
  ];
  assert_eq!(
    decode_seal_preamble(&V3_SLSE),
    SealPreamble::UnsupportedFormat(3)
  );

  // Future FORMAT = 5 SLSE 48-byte preamble (P_FORMAT = 5 LE, valid CRC-32C + !CRC).
  let mut v5_slse = V3_SLSE;
  v5_slse[P_FORMAT..P_RESERVED].copy_from_slice(&5u16.to_le_bytes());
  let v5_crc = mantle_crc::crc32c(&v5_slse[..SEAL_PREAMBLE_COVERED]);
  v5_slse[SEAL_PREAMBLE_COVERED..P_CRC_COMPLEMENT].copy_from_slice(&v5_crc.to_le_bytes());
  v5_slse[P_CRC_COMPLEMENT..].copy_from_slice(&(!v5_crc).to_le_bytes());
  assert_eq!(
    decode_seal_preamble(&v5_slse),
    SealPreamble::UnsupportedFormat(5)
  );

  // Pinned golden FORMAT = 4 SLSE 48-byte preamble (P_FORMAT = 4 LE, pinned CRC-32C + !CRC).
  const V4_SLSE: [u8; SEAL_PREAMBLE_BYTES] = [
    0x53, 0x4c, 0x53, 0x45, 0x04, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
    0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
    0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0xfc, 0x60, 0xbf, 0x95, 0x03, 0x9f, 0x40, 0x6a,
  ];
  assert_eq!(encode_seal_preamble(seal), V4_SLSE);
  assert_eq!(decode_seal_preamble(&V4_SLSE), SealPreamble::Valid(*seal));
  V4_SLSE
}

/// Verifies the `FORMAT = 4` 88-byte `SLCS` record header (including `H_DURABLE_END` and
/// `H_PREV_ID`) round-trips byte-for-byte and rejects `FORMAT = 1, 2, 3, 5` (even with valid CRC).
fn assert_golden_v4_header_and_foreign_rejections(
  seal: &[u8; SEAL_BYTES],
  record_off: u64,
) -> (Header, [u8; HEADER_BYTES]) {
  let header = Header {
    tool: Tool::Git,
    repository: 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
    sequence: 1,
    judged_over: 0,
    grant: 7,
    work: 9,
    time_ns: 1234,
    sections: 1,
  };
  let chain = RecordChain {
    durable_end_at_write: record_off,
    prev_identity_prefix: [0u8; PREV_ID_BYTES],
  };
  let mut v4_hdr = [0u8; HEADER_BYTES];
  encode_header(&header, chain, record_off, seal, &mut v4_hdr);
  assert_eq!(
    decode_header_with_chain(&v4_hdr, record_off, seal),
    Some((header, chain))
  );
  assert_eq!(&v4_hdr[H_DURABLE_END..H_PREV_ID], &record_off.to_le_bytes());
  assert_eq!(&v4_hdr[H_PREV_ID..HEADER_COVERED], &[0u8; PREV_ID_BYTES]);

  // Re-tagging v4 header with FORMAT = 1, 2, 3, or 5 (even with valid CRC) must be refused.
  for foreign in [1u16, 2, 3, 5] {
    let mut foreign_hdr = v4_hdr;
    foreign_hdr[H_FORMAT..H_TOOL].copy_from_slice(&foreign.to_le_bytes());
    let foreign_crc = keyed_offset_crc(seal, record_off, &foreign_hdr[..HEADER_COVERED]);
    foreign_hdr[HEADER_COVERED..].copy_from_slice(&foreign_crc.to_le_bytes());
    assert_eq!(decode_header(&foreign_hdr, record_off, seal), None);
  }
  (header, v4_hdr)
}

/// Verifies `FORMAT = 4` open (`flags = 0x80`) and closed (`S_TAG`) section heads at `sec_off`,
/// and that zeroing `S_TAG` (as in `FORMAT = 2`) is rejected.
fn assert_golden_v4_section_heads(
  seal: &[u8; SEAL_BYTES],
  sec_off: u64,
  body: &[u8],
) -> [u8; SECTION_HEAD_BYTES] {
  let body_len = u64::try_from(body.len()).unwrap();
  let body_crc = mantle_crc::crc32c_extend(section_crc_seed(SectionKind::Payload, body_len), body);
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  encode_open_section_head(
    SectionKind::Payload,
    body_len,
    sec_off,
    seal,
    &mut open_head,
  );
  assert_eq!(
    decode_open_section_head(&open_head, sec_off, seal),
    Some((SectionKind::Payload, body_len))
  );
  let mut closed_head = [0u8; SECTION_HEAD_BYTES];
  encode_section_head(
    SectionKind::Payload,
    body_len,
    body_crc,
    sec_off,
    seal,
    &mut closed_head,
  );
  assert_eq!(
    decode_section_head(&closed_head, sec_off, seal),
    Some((SectionKind::Payload, body_len, body_crc))
  );

  // Zeroing S_TAG (as a FORMAT = 2 closed section head carried) must be rejected by FORMAT = 4.
  let mut v2_closed = closed_head;
  v2_closed[S_TAG..S_LEN].copy_from_slice(&[0, 0]);
  assert_eq!(decode_section_head(&v2_closed, sec_off, seal), None);
  closed_head
}

/// Verifies the `FORMAT = 4` `SLCC` 48-byte record trailer carrying the real end-to-end
/// whole-record keyed BLAKE3 identity round-trips byte-for-byte, and recovers the assembled
/// `V4_SLSE || V4_HDR || V4_CLOSED || body || V4_TRAILER` stream via `recover_sealed`.
fn assert_golden_v4_trailer_and_end_to_end_recovery(
  seal: &[u8; SEAL_BYTES],
  record_off: u64,
  expected_header: Header,
  (v4_slse, v4_hdr, v4_closed, body): (
    &[u8; SEAL_PREAMBLE_BYTES],
    &[u8; HEADER_BYTES],
    &[u8; SECTION_HEAD_BYTES],
    &[u8],
  ),
) {
  let body_len = u64::try_from(body.len()).unwrap();
  let mut id_hasher = new_record_hasher(seal, record_off, v4_hdr);
  id_hasher.update(&section_label(SectionKind::Payload, body_len));
  id_hasher.update(body);
  let record_id: [u8; IDENTITY] = *id_hasher.finalize().as_bytes();
  let record_len =
    u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES + body.len() + TRAILER_BYTES).unwrap();
  let mut trailer = [0u8; TRAILER_BYTES];
  encode_trailer(&record_id, record_len, &mut trailer);
  assert_eq!(decode_trailer(&trailer), Some((record_id, record_len)));

  let mut wire = Vec::new();
  wire.extend_from_slice(v4_slse);
  wire.extend_from_slice(v4_hdr);
  wire.extend_from_slice(v4_closed);
  wire.extend_from_slice(body);
  wire.extend_from_slice(&trailer);

  // Verify live ChangesetLog::begin/section/piece/commit produces the exact same bytes end-to-end.
  let built = file(126);
  built.write_all_at(v4_slse, 0).unwrap();
  built.sync_data().unwrap();
  let mut writer = ChangesetLog::recover_sealed(built, record_off, *seal, |_, _| {}).unwrap();
  let mut app = writer.begin(expected_header).unwrap();
  app.section(SectionKind::Payload, body_len).unwrap();
  app.piece(body).unwrap();
  let committed = app.commit().unwrap();
  assert_eq!(committed.identity, record_id);
  assert_eq!(committed.durable_end_at_write, record_off);
  assert_eq!(committed.prev_identity_prefix, [0u8; PREV_ID_BYTES]);
  assert_eq!(writer.into_file().durable_image().unwrap(), wire);
  let sim = file(125);
  sim.write_all_at(&wire, 0).unwrap();
  sim.sync_data().unwrap();
  let mut found = Vec::new();
  let log = ChangesetLog::recover_sealed(sim, 0, *seal, |_, loc| found.push(*loc)).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(
    (
      found[0].offset,
      found[0].header,
      found[0].identity,
      found[0].len,
      found[0].durable_end_at_write,
      found[0].prev_identity_prefix,
      log.end(),
      log.skipped(),
    ),
    (
      record_off,
      expected_header,
      record_id,
      record_len,
      record_off,
      [0u8; PREV_ID_BYTES],
      record_off + record_len,
      0,
    )
  );
  assert_eq!(read_payload(&log, &found[0]), body);
}

/// Round-8 Blocker 1 + S4 FORMAT = 4 golden wire-format vectors: Do: verify exact pinned wire
/// bytes for legacy `FORMAT = 1` (`SLCS`), `FORMAT = 2` (`SLSE`), `FORMAT = 3` (`SLSE`), current
/// `FORMAT = 4` (`SLSE` preamble, 88-byte `SLCS` header carrying `H_DURABLE_END` + `H_PREV_ID`,
/// open/closed section heads with `S_TAG`, `SLCC` trailer), and future `FORMAT = 5` (`SLSE`), and
/// recover the assembled stream via `ChangesetLog::recover_sealed`.
/// Expect: `decode_seal_preamble` refuses v1/v2/v3/v5 (`UnsupportedFormat`) and accepts v4;
/// `decode_header` rejects v1/v2/v3/v5 headers and accepts v4; live `ChangesetLog` matches the
/// assembled wire stream byte-for-byte; and `recover_sealed` recovers it cleanly.
#[test]
fn golden_wire_vectors_pin_format_1_2_3_4_and_reject_foreign_formats() {
  let seal: [u8; SEAL_BYTES] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
  ];
  let record_off = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sec_off = record_off + u64::try_from(HEADER_BYTES).unwrap();
  let body = b"golden-v4-payload";

  let v4_slse = assert_golden_seal_preambles(&seal);
  let (expected_header, v4_hdr) = assert_golden_v4_header_and_foreign_rejections(&seal, record_off);
  let v4_closed = assert_golden_v4_section_heads(&seal, sec_off, body);
  assert_golden_v4_trailer_and_end_to_end_recovery(
    &seal,
    record_off,
    expected_header,
    (&v4_slse, &v4_hdr, &v4_closed, body),
  );
}

/// Asserts that `rendered` contains no decimal or hex representation of raw seal byte `0xAB`.
fn assert_no_seal_bytes_in_debug(rendered: &str) {
  assert!(
    !rendered.contains("171"),
    "decimal seal byte leaked: {rendered}"
  );
  assert!(
    !rendered.to_ascii_lowercase().contains("ab"),
    "hex seal byte leaked: {rendered}"
  );
}

/// R1/R2 Hygiene (`[P5-2]`): Do: format `SealPreamble` and `Seal` via `Debug` (`{:?}`, `{:x?}`,
/// `{:X?}`) with a non-zero seal, and pass a `FORMAT = 3` record header with non-zero reserved
/// bytes `66..68` (with a valid recomputed CRC) to `decode_header`.
/// Expect: raw decimal and hex seal bytes never appear in formatted `Debug` output, and
/// `decode_header` rejects any non-zero byte in reserved bytes `66..68`.
#[test]
fn seal_preamble_debug_redacts_seal_and_decode_header_rejects_nonzero_reserved_bytes() {
  let seal = [0xABu8; SEAL_BYTES];
  for rendered in [
    format!("{:?}", SealPreamble::Valid(seal)),
    format!("{:x?}", SealPreamble::Valid(seal)),
    format!("{:X?}", SealPreamble::Valid(seal)),
    format!("{:?}", Seal(seal)),
    format!("{:x?}", Seal(seal)),
    format!("{:X?}", Seal(seal)),
  ] {
    assert_no_seal_bytes_in_debug(&rendered);
  }
  assert_eq!(
    format!("{:?}", SealPreamble::UnsupportedFormat(2)),
    "UnsupportedFormat(2)"
  );
  assert_eq!(format!("{:?}", SealPreamble::Damaged), "Damaged");

  let record_off = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let chain = RecordChain {
    durable_end_at_write: record_off,
    prev_identity_prefix: [0u8; PREV_ID_BYTES],
  };
  let mut hdr_bytes = [0u8; HEADER_BYTES];
  encode_header(&header(1, 1), chain, record_off, &seal, &mut hdr_bytes);
  assert!(decode_header(&hdr_bytes, record_off, &seal).is_some());
  for at in H_RESERVED..H_DURABLE_END {
    let mut bad = hdr_bytes;
    bad[at] = 0x01;
    let crc = keyed_offset_crc(&seal, record_off, &bad[..HEADER_COVERED]);
    bad[HEADER_COVERED..].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(
      decode_header(&bad, record_off, &seal),
      None,
      "non-zero reserved header byte {at} must be rejected"
    );
  }
}

/// Round-2 `[P5-3]` & `[P5-4]`: Do: encode record headers and open section heads into dirty
/// `0xFF`-filled buffers, and verify `Section::verify_bytes` rejects shorter and longer slices.
/// Expect: dirty-buffer encodings match zero-initialized buffers byte-for-byte and decode cleanly,
/// and wrong-length `verify_bytes` inputs refuse `LogError::Corrupt("a section's bytes")`.
#[test]
fn encoders_zero_reserved_bytes_on_dirty_buffers_and_verify_bytes_checks_len() {
  let seal = [0xABu8; SEAL_BYTES];
  let record_off = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let chain = RecordChain {
    durable_end_at_write: record_off,
    prev_identity_prefix: [0u8; PREV_ID_BYTES],
  };
  let mut hdr_zero = [0u8; HEADER_BYTES];
  encode_header(&header(1, 1), chain, record_off, &seal, &mut hdr_zero);
  let mut hdr_dirty = [0xFFu8; HEADER_BYTES];
  encode_header(&header(1, 1), chain, record_off, &seal, &mut hdr_dirty);
  assert_eq!(hdr_dirty, hdr_zero);
  assert!(decode_header(&hdr_dirty, record_off, &seal).is_some());

  let mut open_zero = [0u8; SECTION_HEAD_BYTES];
  encode_open_section_head(SectionKind::Payload, 128, record_off, &seal, &mut open_zero);
  let mut open_dirty = [0xFFu8; SECTION_HEAD_BYTES];
  encode_open_section_head(
    SectionKind::Payload,
    128,
    record_off,
    &seal,
    &mut open_dirty,
  );
  assert_eq!(open_dirty, open_zero);
  assert_eq!(
    decode_open_section_head(&open_dirty, record_off, &seal),
    Some((SectionKind::Payload, 128))
  );

  let body = b"exact-section-bytes";
  let len = u64::try_from(body.len()).unwrap();
  let section = Section {
    kind: SectionKind::Payload,
    offset: 0,
    len,
    crc: mantle_crc::crc32c_extend(section_crc_seed(SectionKind::Payload, len), body),
  };
  assert!(section.verify_bytes(body).is_ok());
  assert!(matches!(
    section.verify_bytes(&body[..body.len() - 1]),
    Err(LogError::Corrupt("a section's bytes"))
  ));
  assert!(matches!(
    section.verify_bytes(&[body.as_slice(), b"x"].concat()),
    Err(LogError::Corrupt("a section's bytes"))
  ));
}

/// Builds a payload containing `count` overlapping known-seal framed records sharing `shared_body`
/// bytes whose commit trailers carry a wrong identity, triggering `Verify::Damaged` on each probe.
fn overlapping_damaged_candidates_payload(
  payload_start: u64,
  seal: &[u8; SEAL_BYTES],
  count: usize,
  shared_body: usize,
) -> Vec<u8> {
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES;
  let trailers_rel = count * stride + shared_body;
  let mut bytes = vec![0x41u8; trailers_rel + count * TRAILER_BYTES];
  let tpl = header(777, 1);
  for idx in 0..count {
    let hdr_rel = idx * stride;
    let hdr_off = payload_start + u64::try_from(hdr_rel).unwrap();
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let trl_rel = trailers_rel + idx * TRAILER_BYTES;
    let trl_off = payload_start + u64::try_from(trl_rel).unwrap();
    let sec_len = trl_off - body_off;
    let rec_len = (trl_off + u64::try_from(TRAILER_BYTES).unwrap()) - hdr_off;
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &tpl,
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(SectionKind::Payload, sec_len, 0, head_off, seal, &mut head);
    let mut trailer = [0u8; TRAILER_BYTES];
    encode_trailer(&[0xEE; IDENTITY], rec_len, &mut trailer);
    bytes[hdr_rel..hdr_rel + HEADER_BYTES].copy_from_slice(&hdr);
    bytes[hdr_rel + HEADER_BYTES..hdr_rel + stride].copy_from_slice(&head);
    bytes[trl_rel..trl_rel + TRAILER_BYTES].copy_from_slice(&trailer);
  }
  bytes
}

/// Round-2 `[P3-2]` (`repro_resync_damaged_amplification`): Do: embed 200 overlapping known-seal
/// `Verify::Damaged` candidates sharing a 128 KiB body behind a corrupted record 0 header, recover
/// via `recover_sealed` over `CountingFile`, and also test honest non-overlapping media damage
/// (corrupt header + damaged sibling + intact trailing record).
/// Expect: overlapping known-seal candidates stay within linear `<= 4x file_len` total bytes read
/// via `resync_payload_budget`, while honest non-overlapping damage still recovers the healthy
/// trailing sibling intact.
#[test]
fn resync_caps_overlapping_damaged_payload_read_amplification_and_recovers_honest_siblings() {
  let seal = [0x99u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let payload_start = start + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let crafted = overlapping_damaged_candidates_payload(payload_start, &seal, 200, 128 << 10);

  let sim = file(170);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let r0 = {
    let mut app = log.begin(header(1, 1)).unwrap();
    app
      .section(SectionKind::Payload, u64::try_from(crafted.len()).unwrap())
      .unwrap();
    app.piece(&crafted).unwrap();
    app.commit().unwrap()
  };
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r0.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let file_len = sim.len().unwrap();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, _| {}).unwrap();
  let bytes_read = rec.file().bytes_read();
  let linear_cap = file_len.saturating_mul(4);
  assert!(
    bytes_read <= linear_cap,
    "overlapping Verify::Damaged resync read {bytes_read} B (> 4x cap {linear_cap} B on {file_len} B file)"
  );

  // Positive control: honest non-overlapping damage (broken rec0 header + damaged rec1 body +
  // intact rec2) must still recover rec2 without exhausting resync_payload_budget.
  let sim_ok = file(171);
  sim_ok
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  sim_ok.sync_data().unwrap();
  let mut log_ok = ChangesetLog::recover_sealed(sim_ok, start, seal, |_, _| {}).unwrap();
  let b0 = append_for(&mut log_ok, Tool::Git, 1, 1, &payload(1, 4_096));
  let b1 = append_for(&mut log_ok, Tool::Git, 2, 1, &payload(2, 16_384));
  let b2_body = payload(3, 8_192);
  let b2 = append_for(&mut log_ok, Tool::Git, 3, 1, &b2_body);
  let b1_secs = log_ok.sections(&b1).unwrap();
  let sim_ok = log_ok.into_file();
  sim_ok
    .inject(Fault::BitFlip {
      offset: b0.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim_ok
    .inject(Fault::BitFlip {
      offset: b1_secs[1].offset + 128,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let mut found = Vec::new();
  let rec_ok =
    ChangesetLog::recover_sealed(sim_ok, start, seal, |_, located| found.push(*located)).unwrap();
  assert_recovered_payloads(&rec_ok, &found, &[(b2, &b2_body)]);
}

/// Builds `segments` pairs of `(header-broken X_i embedding overlapping damaged D_i, healthy V_i)`,
/// followed by a `filler`-byte healthy record and a record `Z` holding the `segments` commit
/// trailers for `D_i`, and recovers over `CountingFile`.
fn measure_multi_resync_payload_case(
  seed: u64,
  segments: usize,
  filler: usize,
) -> (u64, u64, usize, usize) {
  let seal = [0x99u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let mut seq = 0u64;
  let mut append_one = |log: &mut ChangesetLog<SimFile>, body: &[u8]| -> Located {
    seq = seq.saturating_add(1);
    let mut app = log.begin(header(seq, 1)).unwrap();
    app
      .section(SectionKind::Payload, u64::try_from(body.len()).unwrap())
      .unwrap();
    app.piece(body).unwrap();
    app.commit().unwrap()
  };
  let mut broken = Vec::with_capacity(segments);
  let mut healthy = Vec::with_capacity(segments);
  for _ in 0..segments {
    broken.push(append_one(
      &mut log,
      &[0u8; HEADER_BYTES + SECTION_HEAD_BYTES],
    ));
    healthy.push(append_one(&mut log, &payload(7, 64)));
  }
  let _filler = append_one(&mut log, &vec![0u8; filler]);
  let z = append_one(&mut log, &vec![0u8; segments * TRAILER_BYTES]);
  let sim = log.into_file();
  embed_overlapping_damaged_across_resyncs(&sim, &seal, &broken, z.offset);
  let file_len = sim.len().unwrap();
  let mut found = Vec::new();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, located| {
    found.push(*located);
  })
  .unwrap();
  let recovered = healthy
    .iter()
    .filter(|sibling| found.iter().any(|entry| entry.offset == sibling.offset))
    .count();
  (rec.file().bytes_read(), file_len, recovered, healthy.len())
}

/// Writes one overlapping known-seal `Verify::Damaged` candidate into each broken record's payload
/// pointing across the filler to its own trailer inside `z_offset`, then flips bit 0 of each broken
/// record's header so every pair triggers its own `resync_from`.
fn embed_overlapping_damaged_across_resyncs(
  sim: &SimFile,
  seal: &[u8; SEAL_BYTES],
  broken: &[Located],
  z_offset: u64,
) {
  let body_skip = u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let z_body = z_offset + body_skip;
  let tpl = header(777, 1);
  for (idx, rec) in broken.iter().enumerate() {
    let hdr_off = rec.offset + body_skip;
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let trl_off = z_body + u64::try_from(idx * TRAILER_BYTES).unwrap();
    let rec_len = trl_off + u64::try_from(TRAILER_BYTES).unwrap() - hdr_off;
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &tpl,
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      SectionKind::Payload,
      trl_off - body_off,
      0,
      head_off,
      seal,
      &mut head,
    );
    let mut trailer = [0u8; TRAILER_BYTES];
    encode_trailer(&[0xEE; IDENTITY], rec_len, &mut trailer);
    sim.write_all_at(&hdr, hdr_off).unwrap();
    sim.write_all_at(&head, head_off).unwrap();
    sim.write_all_at(&trailer, trl_off).unwrap();
    sim
      .inject(Fault::BitFlip {
        offset: rec.offset + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  sim.sync_data().unwrap();
}

/// Encodes a valid zero-section committed record at `offset` under `seal`.
fn encode_zero_section_record(
  hdr: &Header,
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> [u8; HEADER_BYTES + TRAILER_BYTES] {
  let zero_hdr = Header {
    sections: 0,
    ..*hdr
  };
  let mut head = [0u8; HEADER_BYTES];
  encode_header(
    &zero_hdr,
    RecordChain {
      durable_end_at_write: offset,
      prev_identity_prefix: [0u8; PREV_ID_BYTES],
    },
    offset,
    seal,
    &mut head,
  );
  let id: [u8; IDENTITY] = *new_record_hasher(seal, offset, &head).finalize().as_bytes();
  let mut trailer = [0u8; TRAILER_BYTES];
  encode_trailer(&id, MIN_RECORD_BYTES, &mut trailer);
  let mut out = [0u8; HEADER_BYTES + TRAILER_BYTES];
  out[..HEADER_BYTES].copy_from_slice(&head);
  out[HEADER_BYTES..].copy_from_slice(&trailer);
  out
}

/// Builds `segments` interleaved `[0x00 | chained D_i | valid zero-section V_i]` strides so each
/// stride triggers a fresh resync that attempts to chain `segments - i` section heads, and asserts
/// total read calls stay within `2x` the file-wide section budget.
fn assert_multi_resync_section_heads_bounded(seed: u64, segments: usize) {
  let seal = [0x99u8; SEAL_BYTES];
  let zero_rec_len = HEADER_BYTES + TRAILER_BYTES;
  let stride = 1 + HEADER_BYTES + SECTION_HEAD_BYTES + zero_rec_len;
  let total_len = SEAL_PREAMBLE_BYTES + segments * stride;
  let mut img = vec![0x42u8; total_len];
  img[..SEAL_PREAMBLE_BYTES].copy_from_slice(&encode_seal_preamble(&seal));
  let step_len = u64::try_from(stride - SECTION_HEAD_BYTES).unwrap();
  for idx in 0..segments {
    let base = SEAL_PREAMBLE_BYTES + idx * stride;
    img[base] = 0x00;
    let d_hdr_off = u64::try_from(base + 1).unwrap();
    let d_head_off = d_hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let sections = u16::try_from(segments - idx).unwrap();
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &header(u64::try_from(idx + 1).unwrap(), sections),
      RecordChain {
        durable_end_at_write: d_hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      d_hdr_off,
      &seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      SectionKind::Payload,
      step_len,
      0,
      d_head_off,
      &seal,
      &mut head,
    );
    img[base + 1..base + 1 + HEADER_BYTES].copy_from_slice(&hdr);
    img[base + 1 + HEADER_BYTES..base + 1 + HEADER_BYTES + SECTION_HEAD_BYTES]
      .copy_from_slice(&head);
    let v_pos = base + 1 + HEADER_BYTES + SECTION_HEAD_BYTES;
    let v_rec = encode_zero_section_record(
      &header(u64::try_from(idx + 1).unwrap(), 0),
      u64::try_from(v_pos).unwrap(),
      &seal,
    );
    img[v_pos..v_pos + zero_rec_len].copy_from_slice(&v_rec);
  }
  let sim = file(seed);
  sim.write_all_at(&img, 0).unwrap();
  sim.sync_data().unwrap();
  let file_len = sim.len().unwrap();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, _| {}).unwrap();
  let sec_cap = (file_len / u64::try_from(SECTION_HEAD_BYTES).unwrap() + 1) * 2;
  assert!(
    rec.file().reads() <= sec_cap,
    "repeated resync section-head reads {} exceeded 2x cap {sec_cap}",
    rec.file().reads()
  );
}

/// Positive control: honest scattered damage (multiple broken headers interleaved with non-overlapping
/// damaged bodies and healthy siblings) recovers every healthy sibling across repeated resyncs.
fn assert_scattered_honest_damage_recovers_all_siblings(seed: u64) {
  let seal = [0x7Au8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let mut broken_hdrs = Vec::new();
  let mut damaged_bodies = Vec::new();
  let mut healthy = Vec::new();
  for idx in 0..6u8 {
    let seq_base = u64::from(idx) * 3;
    broken_hdrs.push(append_for(
      &mut log,
      Tool::Git,
      1,
      seq_base + 1,
      &payload(idx + 1, 2_048),
    ));
    let dmg = append_for(
      &mut log,
      Tool::Git,
      2,
      seq_base + 2,
      &payload(idx + 11, 4_096),
    );
    let dmg_sec = log.sections(&dmg).unwrap()[1];
    damaged_bodies.push(dmg_sec.offset + 64);
    let body = payload(idx + 21, 3_072);
    let ok = append_for(&mut log, Tool::Git, 3, seq_base + 3, &body);
    healthy.push((ok, body));
  }
  let sim = log.into_file();
  for rec in broken_hdrs {
    sim
      .inject(Fault::BitFlip {
        offset: rec.offset + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  for off in damaged_bodies {
    sim
      .inject(Fault::BitFlip {
        offset: off,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  let mut found = Vec::new();
  let rec = ChangesetLog::recover_sealed(sim, 0, seal, |_, loc| found.push(*loc)).unwrap();
  let expected: Vec<(Located, &[u8])> = healthy
    .iter()
    .map(|(loc, body)| (*loc, body.as_slice()))
    .collect();
  assert_recovered_payloads(&rec, &found, &expected);
}

/// Builds `segments` groups of `(header-broken X_i, honest non-overlapping damaged D_i, 4 KiB+
/// healthy sibling V_i)` and verifies recovery recovers 100% of healthy siblings within `4x`
/// file length.
fn assert_honest_scattered_segments_recover_all(seed: u64, segments: usize) {
  let seal = [0x7Bu8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let mut broken = Vec::with_capacity(segments);
  let mut damaged_offs = Vec::with_capacity(segments);
  let mut healthy = Vec::with_capacity(segments);
  for idx in 0..segments {
    let seq_base = u64::try_from(idx).unwrap() * 3;
    let seed_byte = u8::try_from(idx % 251).unwrap().saturating_add(1);
    broken.push(append_for(
      &mut log,
      Tool::Git,
      1,
      seq_base + 1,
      &payload(seed_byte, 512),
    ));
    let dmg = append_for(
      &mut log,
      Tool::Git,
      2,
      seq_base + 2,
      &payload(seed_byte.wrapping_add(17), 4_096),
    );
    let dmg_sec = log.sections(&dmg).unwrap()[1];
    damaged_offs.push(dmg_sec.offset + 64);
    healthy.push(append_for(
      &mut log,
      Tool::Git,
      3,
      seq_base + 3,
      &payload(seed_byte.wrapping_add(31), 4_096),
    ));
  }
  let sim = log.into_file();
  for rec in broken {
    sim
      .inject(Fault::BitFlip {
        offset: rec.offset + 2,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  for off in damaged_offs {
    sim
      .inject(Fault::BitFlip {
        offset: off,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  let file_len = sim.len().unwrap();
  let mut found = Vec::new();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, loc| {
    found.push(*loc);
  })
  .unwrap();
  let recovered = healthy
    .iter()
    .filter(|sibling| found.iter().any(|entry| entry.offset == sibling.offset))
    .count();
  assert_eq!(
    recovered,
    healthy.len(),
    "honest segments={segments}: every healthy 4 KiB sibling must recover"
  );
  let cap = file_len.saturating_mul(4);
  assert!(
    rec.file().bytes_read() <= cap,
    "honest segments={segments}: read {} B (> 4x cap {cap} B)",
    rec.file().bytes_read()
  );
}

/// A-946 (`repro_multi_resync_budget_bypass` & honest scattered damage): Do: recover logs whose
/// `segments` in `{1, 8, 32}` broken records each start a separate resync meeting an overlapping
/// known-seal `Verify::Damaged` candidate spanning a 256 KiB filler, test `M = 200` repeated
/// resyncs with chained section heads, and verify honest non-overlapping scattered damage across
/// `{1, 8, 32}` segments with 4 KiB+ healthy siblings.
///
/// Expect: recovery-wide `ResyncBudget` + monotonic scan window keep payload bytes read `<= 4x`
/// file length across all `segments` (with `segments = 1` recovering cleanly under `2x` payload
/// headroom and `segments >= 8` stopping fail-closed on `BudgetExhausted`), keep repeated
/// section-head chaining reads `<= 2x` the file-wide section budget, and recover 100% of honest
/// non-overlapping scattered healthy siblings within `4x` file length.
#[test]
fn recovery_wide_resync_budget_stays_linear_across_repeated_resyncs_and_recovers_honest_damage() {
  for (idx, segments) in [1usize, 8, 32].into_iter().enumerate() {
    let (bytes_read, file_len, recovered, total) =
      measure_multi_resync_payload_case(172 + u64::try_from(idx).unwrap(), segments, 256 << 10);
    let cap = file_len.saturating_mul(4);
    assert!(
      bytes_read <= cap,
      "segments={segments}: read {bytes_read} B (> 4x cap {cap} B on {file_len} B file)"
    );
    if segments == 1 {
      assert_eq!(
        recovered, total,
        "single overlapping candidate must not starve V0"
      );
    } else {
      assert!(
        recovered < total,
        "segments={segments}: repeated overlapping known-seal attack must stop fail-closed"
      );
    }
    assert_honest_scattered_segments_recover_all(180 + u64::try_from(idx).unwrap(), segments);
  }
  assert_multi_resync_section_heads_bounded(176, 200);
  assert_scattered_honest_damage_recovers_all_siblings(177);
}

/// Writes `attackers` overlapping known-seal `Verify::Damaged` candidates into `x_offset`'s payload
/// pointing across `v1`/`v2`/`v3` to trailers inside `z_offset`, then breaks `x_offset`'s header.
fn plant_overlapping_candidates(
  sim: &SimFile,
  seal: &[u8; SEAL_BYTES],
  (x_offset, z_offset): (u64, u64),
  attackers: usize,
) {
  let body_skip = u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let stride = u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let z_body = z_offset + body_skip;
  for idx in 0..attackers {
    let hdr_off = x_offset + body_skip + u64::try_from(idx).unwrap() * stride;
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let trl_off = z_body + u64::try_from(idx * TRAILER_BYTES).unwrap();
    let rec_len = trl_off + u64::try_from(TRAILER_BYTES).unwrap() - hdr_off;
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &header(777 + u64::try_from(idx).unwrap(), 1),
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      SectionKind::Payload,
      trl_off - body_off,
      0,
      head_off,
      seal,
      &mut head,
    );
    let mut trailer = [0u8; TRAILER_BYTES];
    encode_trailer(&[0xEE; IDENTITY], rec_len, &mut trailer);
    sim.write_all_at(&hdr, hdr_off).unwrap();
    sim.write_all_at(&head, head_off).unwrap();
    sim.write_all_at(&trailer, trl_off).unwrap();
  }
  sim
    .inject(Fault::BitFlip {
      offset: x_offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim.sync_data().unwrap();
}

/// Runs the overlapping-candidate silent-drop scenario with `attackers` overlapping `D_i` records
/// before intact 4 KiB `V1`/`V2`, tiny 0-section `V3`, and trailer carrier `Z`.
fn run_budget_fail_closed_case(
  seed: u64,
  attackers: usize,
) -> (Vec<Located>, u64, Located, Located, Located, Located) {
  let seal = [0x99u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let append_opt = |log: &mut ChangesetLog<SimFile>, seq: u64, body: Option<&[u8]>| -> Located {
    let mut app = log.begin(header(seq, u16::from(body.is_some()))).unwrap();
    if let Some(bytes) = body {
      app
        .section(SectionKind::Payload, u64::try_from(bytes.len()).unwrap())
        .unwrap();
      app.piece(bytes).unwrap();
    }
    app.commit().unwrap()
  };
  let x_body = vec![0u8; attackers * (HEADER_BYTES + SECTION_HEAD_BYTES)];
  let x0 = append_opt(&mut log, 1, Some(&x_body));
  let v1 = append_opt(&mut log, 2, Some(&[0xAAu8; 4_096]));
  let v2 = append_opt(&mut log, 3, Some(&[0xBBu8; 4_096]));
  let v3 = append_opt(&mut log, 4, None);
  let z_body = vec![0u8; attackers * TRAILER_BYTES];
  let z = append_opt(&mut log, 5, Some(&z_body));
  let sim = log.into_file();
  plant_overlapping_candidates(&sim, &seal, (x0.offset, z.offset), attackers);
  let mut found = Vec::new();
  let rec = ChangesetLog::recover_sealed(sim, 0, seal, |_, loc| found.push(*loc)).unwrap();
  (found, rec.end(), v1, v2, v3, z)
}

/// A-946 R4 WIRE B1 (`repro_verify_framed_committed_silent_drop` & `repro_known_seal_silent_drop`):
/// Do: plant (1) 1x overlapping known-seal candidate `D0`, and (2) 3x overlapping known-seal
/// candidates `D0..D2` ahead of intact 4 KiB `V1`, `V2`, tiny 0-section `V3`, and `Z`.
///
/// Expect: 1x `D0` recovers `V1`, `V2`, `V3`, and `Z` cleanly under `PAYLOAD_BUDGET_SPANS = 2`;
/// 3x overlapping `D0..D2` exhausts `payload_bytes` and stops fail-closed BEFORE `V1`, NEVER
/// silently dropping `V1`/`V2` to index tiny trailing `V3` past them.
#[test]
fn verify_budget_exhaustion_fails_closed_and_never_skips_intact_records() {
  let (found1, end1, v1, v2, v3, z) = run_budget_fail_closed_case(191, 1);
  assert!(
    found1.contains(&v1) && found1.contains(&v2) && found1.contains(&v3),
    "1x overlapping D0 must recover intact 4 KiB V1, V2, and V3"
  );
  assert_eq!(end1, z.end());

  let (found3, end3, v1, v2, v3, _) = run_budget_fail_closed_case(192, 3);
  assert!(
    !found3.contains(&v1) && !found3.contains(&v2) && !found3.contains(&v3),
    "exhausted budget must stop fail-closed before V1 and never index V3 past V1/V2"
  );
  assert!(
    end3 < v1.offset,
    "log.end() must not advance past unverified V1"
  );
}

/// Builds Case 1A (`verify_unwritten_tail` `Verify::Broken` cursor storm) and asserts `bytes_read
/// <= 4x file_len`.
fn assert_cursor_unwritten_tail_storm_bounded(seed: u64, count: usize) {
  let seal = [0x99u8; SEAL_BYTES];
  let zero_len = HEADER_BYTES + TRAILER_BYTES;
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES + zero_len;
  let shared_body = 262_144usize;
  let open_head_pos = SEAL_PREAMBLE_BYTES + count * stride + shared_body;
  let total_len = open_head_pos + SECTION_HEAD_BYTES;
  let mut img = vec![0x41u8; total_len];
  img[..SEAL_PREAMBLE_BYTES].copy_from_slice(&encode_seal_preamble(&seal));
  for idx in 0..count {
    let base = SEAL_PREAMBLE_BYTES + idx * stride;
    let hdr_off = u64::try_from(base).unwrap();
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let sec_len = u64::try_from(open_head_pos).unwrap() - body_off;
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &header(u64::try_from(idx + 1).unwrap(), 2),
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      &seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(SectionKind::Payload, sec_len, 0, head_off, &seal, &mut head);
    img[base..base + HEADER_BYTES].copy_from_slice(&hdr);
    img[base + HEADER_BYTES..base + HEADER_BYTES + SECTION_HEAD_BYTES].copy_from_slice(&head);
    let v_pos = base + HEADER_BYTES + SECTION_HEAD_BYTES;
    let v_rec = encode_zero_section_record(
      &header(u64::try_from(idx + 1).unwrap(), 0),
      u64::try_from(v_pos).unwrap(),
      &seal,
    );
    img[v_pos..v_pos + zero_len].copy_from_slice(&v_rec);
  }
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  encode_open_section_head(
    SectionKind::Payload,
    u64::try_from(total_len).unwrap(),
    u64::try_from(open_head_pos).unwrap(),
    &seal,
    &mut open_head,
  );
  img[open_head_pos..open_head_pos + SECTION_HEAD_BYTES].copy_from_slice(&open_head);
  let sim = file(seed);
  sim.write_all_at(&img, 0).unwrap();
  sim.sync_data().unwrap();
  let file_len = sim.len().unwrap();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, _| {}).unwrap();
  let cap = file_len.saturating_mul(4);
  assert!(
    rec.file().bytes_read() <= cap,
    "Case 1A count={count}: bytes_read {} exceeded 4x cap {cap}",
    rec.file().bytes_read()
  );
}

/// Builds Case 1B (`frame_sections_budgeted` `Verify::Broken` cursor storm) and asserts read calls
/// stay within `2x` section budget and `bytes_read <= 4x file_len`.
fn assert_cursor_section_head_storm_bounded(seed: u64, count: usize) {
  let seal = [0x99u8; SEAL_BYTES];
  let zero_len = HEADER_BYTES + TRAILER_BYTES;
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES + zero_len;
  let chain_len = 4_000usize;
  let chain_start = SEAL_PREAMBLE_BYTES + count * stride;
  let total_len = chain_start + chain_len * SECTION_HEAD_BYTES + TRAILER_BYTES;
  let mut img = vec![0x42u8; total_len];
  img[..SEAL_PREAMBLE_BYTES].copy_from_slice(&encode_seal_preamble(&seal));
  for idx in 0..count {
    let base = SEAL_PREAMBLE_BYTES + idx * stride;
    let hdr_off = u64::try_from(base).unwrap();
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let sec_len = u64::try_from(chain_start).unwrap() - body_off;
    let mut hdr = [0u8; HEADER_BYTES];
    encode_header(
      &header(
        u64::try_from(idx + 1).unwrap(),
        u16::try_from(chain_len + 1).unwrap(),
      ),
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      &seal,
      &mut hdr,
    );
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(SectionKind::Payload, sec_len, 0, head_off, &seal, &mut head);
    img[base..base + HEADER_BYTES].copy_from_slice(&hdr);
    img[base + HEADER_BYTES..base + HEADER_BYTES + SECTION_HEAD_BYTES].copy_from_slice(&head);
    let v_pos = base + HEADER_BYTES + SECTION_HEAD_BYTES;
    let v_rec = encode_zero_section_record(
      &header(u64::try_from(idx + 1).unwrap(), 0),
      u64::try_from(v_pos).unwrap(),
      &seal,
    );
    img[v_pos..v_pos + zero_len].copy_from_slice(&v_rec);
  }
  for step in 0..chain_len {
    let pos = chain_start + step * SECTION_HEAD_BYTES;
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      SectionKind::Payload,
      0,
      0,
      u64::try_from(pos).unwrap(),
      &seal,
      &mut head,
    );
    img[pos..pos + SECTION_HEAD_BYTES].copy_from_slice(&head);
  }
  let sim = file(seed);
  sim.write_all_at(&img, 0).unwrap();
  sim.sync_data().unwrap();
  let file_len = sim.len().unwrap();
  let rec = ChangesetLog::recover_sealed(CountingFile::new(sim), 0, seal, |_, _| {}).unwrap();
  let sec_cap = (file_len / u64::try_from(SECTION_HEAD_BYTES).unwrap() + 1) * 2;
  assert!(
    rec.file().reads() <= sec_cap && rec.file().bytes_read() <= file_len.saturating_mul(4),
    "Case 1B count={count}: reads={} (cap {sec_cap}) bytes_read={}",
    rec.file().reads(),
    rec.file().bytes_read()
  );
}

/// A-946 R4 WIRE B2 (`repro_cursor_unbudgeted_amplification`): Do: run both Case 1A
/// (`verify_unwritten_tail` `Verify::Broken` storm) and Case 1B (`frame_sections_budgeted`
/// `Verify::Broken` storm) for `M` in `{64, 400}`.
///
/// Expect: cursor `Verify::Broken` retains its spend on `ResyncBudget` and stops fail-closed on
/// `Verify::BudgetExhausted`, keeping payload reads `<= 4x file_len` and section-head reads
/// `<= 2x` section budget.
#[test]
fn cursor_broken_unwritten_tail_and_section_head_storms_stay_linear() {
  for (idx, count) in [64usize, 400].into_iter().enumerate() {
    let off = u64::try_from(idx).unwrap();
    assert_cursor_unwritten_tail_storm_bounded(195 + off, count);
    assert_cursor_section_head_storm_bounded(197 + off, count);
  }
}

/// A-946 R4 `[P4-1]` & `[P5-1]`: Do: call `verify_seal_matches_log` with `hint_offset =
/// Some(SEAL_PREAMBLE_BYTES)` on a log whose first record sits at offset 48, and call
/// `verify_trailer_in` with `located.len < MIN_RECORD_BYTES`.
///
/// Expect: `verify_seal_matches_log` hits the O(1) hint fast path at offset 48 (zero linear scan),
/// and `verify_trailer_in` refuses short lengths with `LogError::Corrupt("a record's length")`.
#[test]
fn verify_seal_hint_accepts_offset_48_and_verify_trailer_rejects_short_len() {
  let seal = [0x5Cu8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(199);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let first = append_for(&mut log, Tool::Git, 1, 1, &payload(9, 128));
  let tail = vec![0x77u8; 200_000];
  let _tail = append_for(&mut log, Tool::Git, 2, 1, &tail);
  let sim = log.into_file();
  let file_len = sim.len().unwrap();
  let counting = CountingFile::new(sim);
  assert!(verify_seal_matches_log(&counting, file_len, &seal, Some(start)).unwrap());
  assert!(
    counting.bytes_read() < 2_048,
    "offset-48 hint must verify record 0 in O(1) without scanning 200 KiB tail (read {} B)",
    counting.bytes_read()
  );

  let short = Located {
    len: MIN_RECORD_BYTES - 1,
    ..first
  };
  assert!(matches!(
    verify_trailer_in(&counting, file_len, &short),
    Err(LogError::Corrupt("a record's length"))
  ));
}

/// A-946 R5 (`verify_record_boundary_at` & `ChangesetLog::read_at`): Do: verify directly on
/// `SimFile` that (1) a 0-section (`MIN_RECORD_BYTES`) boundary record with a damaged `SLCS`
/// header is accepted, (2) an uncommitted open-section tail containing an embedded unsealed `SLCC`
/// pointing back to `SEAL_PREAMBLE_BYTES` is refused, (3) a damaged `SLCC` trailer recovers via
/// `BoundaryHint.max_prior_row`, and (4) `ChangesetLog::read_at` refuses offsets below
/// `SEAL_PREAMBLE_BYTES`.
#[test]
fn r5_verify_record_boundary_zero_section_open_tail_and_read_at_floor() {
  let seal = [0x6Au8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();

  // 1. 0-section (`MIN_RECORD_BYTES`) record at preamble with damaged header -> accepted.
  let sim_zero = file(201);
  sim_zero
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  let zero_rec = encode_zero_section_record(&header(1, 0), start, &seal);
  sim_zero.write_all_at(&zero_rec, start).unwrap();
  sim_zero.sync_data().unwrap();
  sim_zero
    .inject(Fault::BitFlip {
      offset: start + 12,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let applied_zero = start + MIN_RECORD_BYTES;
  assert!(
    verify_record_boundary_at(&sim_zero, applied_zero, &seal, BoundaryHint::default()).is_ok()
  );

  // 2. Uncommitted open-section tail with embedded unsealed SLCC pointing back to preamble -> refused.
  let sim_open = file(202);
  sim_open
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  let mut hdr_bytes = [0u8; HEADER_BYTES];
  encode_header(
    &header(1, 1),
    RecordChain {
      durable_end_at_write: start,
      prev_identity_prefix: [0u8; PREV_ID_BYTES],
    },
    start,
    &seal,
    &mut hdr_bytes,
  );
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  encode_open_section_head(
    SectionKind::Payload,
    400,
    start + u64::try_from(HEADER_BYTES).unwrap(),
    &seal,
    &mut open_head,
  );
  let payload_off = start + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let mid_applied = payload_off + 100 + u64::try_from(TRAILER_BYTES).unwrap();
  let fake_len = mid_applied - start;
  let mut fake_trailer = [0u8; TRAILER_BYTES];
  encode_trailer(&[0xBBu8; IDENTITY], fake_len, &mut fake_trailer);
  sim_open.write_all_at(&hdr_bytes, start).unwrap();
  sim_open
    .write_all_at(&open_head, start + u64::try_from(HEADER_BYTES).unwrap())
    .unwrap();
  sim_open.write_all_at(&[0x55u8; 400], payload_off).unwrap();
  sim_open
    .write_all_at(&fake_trailer, payload_off + 100)
    .unwrap();
  sim_open.sync_data().unwrap();
  assert!(matches!(
    verify_record_boundary_at(&sim_open, mid_applied, &seal, BoundaryHint::default()),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));

  // 3. Damaged SLCC trailer after a prior record recovers via `max_prior_row`, and read_at < 48 refuses.
  let sim_trl = file(203);
  sim_trl
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  sim_trl.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim_trl, start, seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 1, 1, b"first-record");
  let r2 = append_for(&mut log, Tool::Git, 2, 1, b"second-record");
  let mut peek = [0u8; 4];
  assert!(matches!(
    log.read_at(&mut peek, 0),
    Err(LogError::Corrupt("a read inside the store seal preamble"))
  ));
  assert!(matches!(
    log.read_at(&mut peek, start - 1),
    Err(LogError::Corrupt("a read inside the store seal preamble"))
  ));
  let sim_trl = log.into_file();
  sim_trl
    .inject(Fault::BitFlip {
      offset: r2.end() - 1,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((r1.offset, r1.end())),
  };
  assert!(verify_record_boundary_at(&sim_trl, r2.end(), &seal, hint).is_ok());
}

/// Builds a cursor `Verify::BudgetExhausted` storm image (`count` strides, each with a broken
/// 2-section header + embedded valid 0-section record advancing cursor onto the next stride).
fn build_cursor_exhaustion_image(seal: &[u8; SEAL_BYTES], count: usize) -> Vec<u8> {
  let zero_len = HEADER_BYTES + TRAILER_BYTES;
  let stride = HEADER_BYTES + SECTION_HEAD_BYTES + zero_len;
  let shared_body = 65_536usize;
  let open_pos = SEAL_PREAMBLE_BYTES + count * stride + shared_body;
  let total_len = open_pos + SECTION_HEAD_BYTES;
  let mut img = vec![0xA5u8; total_len];
  img[..SEAL_PREAMBLE_BYTES].copy_from_slice(&encode_seal_preamble(seal));
  for idx in 0..count {
    let base = SEAL_PREAMBLE_BYTES + idx * stride;
    let hdr_off = u64::try_from(base).unwrap();
    let head_off = hdr_off + u64::try_from(HEADER_BYTES).unwrap();
    let body_off = head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap();
    let sec_len = u64::try_from(open_pos).unwrap() - body_off;
    let mut hdr = [0u8; HEADER_BYTES];
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_header(
      &header(u64::try_from(idx + 1).unwrap(), 2),
      RecordChain {
        durable_end_at_write: hdr_off,
        prev_identity_prefix: [0u8; PREV_ID_BYTES],
      },
      hdr_off,
      seal,
      &mut hdr,
    );
    encode_section_head(SectionKind::Payload, sec_len, 0, head_off, seal, &mut head);
    img[base..base + HEADER_BYTES].copy_from_slice(&hdr);
    img[base + HEADER_BYTES..base + HEADER_BYTES + SECTION_HEAD_BYTES].copy_from_slice(&head);
    let v_pos = base + HEADER_BYTES + SECTION_HEAD_BYTES;
    let v_rec = encode_zero_section_record(
      &header(u64::try_from(idx + 1).unwrap(), 0),
      u64::try_from(v_pos).unwrap(),
      seal,
    );
    img[v_pos..v_pos + zero_len].copy_from_slice(&v_rec);
  }
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  encode_open_section_head(
    SectionKind::Payload,
    u64::try_from(total_len).unwrap(),
    u64::try_from(open_pos).unwrap(),
    seal,
    &mut open_head,
  );
  img[open_pos..open_pos + SECTION_HEAD_BYTES].copy_from_slice(&open_head);
  img
}

/// A-946 R5 WIRE P4 (`ChangesetLog::budget_exhausted`): Do: verify `budget_exhausted()` is `false`
/// on healthy recovery and `true` after BOTH a cursor `Verify::BudgetExhausted` storm and a resync
/// `ChunkProbe::BudgetExhausted` storm.
#[test]
fn r5_budget_exhausted_reports_both_cursor_and_resync_exhaustion() {
  let seal = [0x99u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();

  // Healthy recovery -> budget_exhausted() == false.
  let sim_ok = file(204);
  sim_ok
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  sim_ok.sync_data().unwrap();
  let mut log_ok = ChangesetLog::recover_sealed(sim_ok, start, seal, |_, _| {}).unwrap();
  let _ = append_for(&mut log_ok, Tool::Git, 1, 1, b"healthy-record");
  let reopened_ok = ChangesetLog::recover_sealed(log_ok.into_file(), 0, seal, |_, _| {}).unwrap();
  assert!(!reopened_ok.budget_exhausted());

  // Cursor `Verify::BudgetExhausted` storm -> budget_exhausted() == true.
  let img = build_cursor_exhaustion_image(&seal, 16);
  let sim_cursor = file(205);
  sim_cursor.write_all_at(&img, 0).unwrap();
  sim_cursor.sync_data().unwrap();
  let rec_cursor = ChangesetLog::recover_sealed(sim_cursor, 0, seal, |_, _| {}).unwrap();
  assert!(rec_cursor.budget_exhausted());

  // Resync `ChunkProbe::BudgetExhausted` storm (3x overlapping known-seal candidates) -> true.
  let sim_resync = file(206);
  sim_resync
    .write_all_at(&encode_seal_preamble(&seal), 0)
    .unwrap();
  sim_resync.sync_data().unwrap();
  let mut log_resync = ChangesetLog::recover_sealed(sim_resync, start, seal, |_, _| {}).unwrap();
  let attackers = 3usize;
  let x_body = vec![0u8; attackers * (HEADER_BYTES + SECTION_HEAD_BYTES)];
  let x0 = append_for(&mut log_resync, Tool::Git, 1, 1, &x_body);
  let _v1 = append_for(&mut log_resync, Tool::Git, 1, 2, &[0xAAu8; 4_096]);
  let _v2 = append_for(&mut log_resync, Tool::Git, 1, 3, &[0xBBu8; 4_096]);
  let z_body = vec![0u8; attackers * TRAILER_BYTES];
  let z = append_for(&mut log_resync, Tool::Git, 1, 4, &z_body);
  let sim_resync = log_resync.into_file();
  plant_overlapping_candidates(&sim_resync, &seal, (x0.offset, z.offset), attackers);
  let rec_resync = ChangesetLog::recover_sealed(sim_resync, 0, seal, |_, _| {}).unwrap();
  assert!(rec_resync.budget_exhausted());
}

/// A-946 R6 WIRE P4 (`ChangesetLog::commit_open_checked` pre-close `check_open_ready`): Do:
/// open a 2-section record, write section 0 completely, and call `commit_open` directly.
///
/// Expect: `commit_open` refuses `LogError::OutOfOrder("fewer sections than the header names")`,
/// drops the open record (`!log.is_open()`), leaves `log.end()` unchanged, and leaves section 0's
/// on-disk head carrying `SECTION_OPEN_FLAG` (`0x80`) rather than rewriting it to a closed `S_TAG`
/// (`0x00`) head, declaring [`UNWRITTEN_TAIL_LEN`] since A-946 R21 (`ChangesetLog::abandon_open`).
#[test]
fn r6_commit_open_out_of_order_keeps_section_head_open() {
  let seal = [0x42u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(207);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  log.open_record(header(1, 2)).unwrap();
  log.open_section(SectionKind::Payload, 10).unwrap();
  log.open_piece(&[0xAAu8; 10]).unwrap();
  let err = log.commit_open();
  assert!(
    matches!(
      err,
      Err(LogError::OutOfOrder("fewer sections than the header names"))
    ),
    "expected OutOfOrder, got {err:?}"
  );
  assert!(!log.is_open());
  assert_eq!(log.end(), start);
  let head_off = start + u64::try_from(HEADER_BYTES).unwrap();
  let mut head = [0u8; SECTION_HEAD_BYTES];
  log.file().read_exact_at(&mut head, head_off).unwrap();
  assert_eq!(
    head[S_FLAGS], SECTION_OPEN_FLAG,
    "refused commit_open must not overwrite section 0 open head (0x80) with closed S_TAG (0x00)"
  );
  assert_eq!(
    decode_open_section_head(&head, head_off, &seal),
    Some((SectionKind::Payload, UNWRITTEN_TAIL_LEN))
  );
  // Open record was released on refusal, so a subsequent append succeeds cleanly.
  let committed = append_for(&mut log, Tool::Git, 1, 1, b"after-refusal");
  assert_eq!(committed.offset, start);
}

/// Seeds a sealed `SimFile` with `count` committed records carrying `payload_bytes`-byte payloads
/// and returns `(file, located_records)`.
fn seed_sealed_sim_records(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  payload_bytes: usize,
  count: u64,
) -> (SimFile, Vec<Located>) {
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  let body = vec![0x5Au8; payload_bytes];
  let mut recs = Vec::new();
  for seq in 1..=count {
    recs.push(append_for(&mut log, Tool::Git, 1, seq, &body));
  }
  (log.into_file(), recs)
}

/// A-946 R6 BLOCKER 1 (`walk_sealed_frames_to` zero-payload non-vacuity, post-resync fallback &
/// negative mid-record): Do: verify on `CountingFile` over `64 KiB` payloads that (1) a 1-bit flip
/// in `r3`'s `SLCC` trailer after two dead tail records (`r2`, `r3`) passes from BOTH
/// `max_prior_row = r1` and `max_prior_row = None` while reading strictly `< 512` bytes (zero
/// payload reads!), (2) mid-record `applied` inside `r3` after `>= 2` dead tail records is refused,
/// and (3) when intermediate `r2`'s trailer was damaged (Case 2D prior `Verify::Broken` resync),
/// `r3.end()` recovers cleanly via bounded `ScanWindow` fallback while `mid_r3` is STILL refused.
#[test]
fn r6_walk_sealed_frames_zero_payload_and_negative_mid_record() {
  let seal = [0x51u8; SEAL_BYTES];
  let (sim, recs) = seed_sealed_sim_records(208, seal, 65_536, 3);
  sim
    .inject(Fault::BitFlip {
      offset: recs[2].end() - 1,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let counting = CountingFile::new(sim);
  let from_r1 = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((recs[0].offset, recs[0].end())),
  };
  assert!(verify_record_boundary_at(&counting, recs[2].end(), &seal, from_r1).is_ok());
  assert!(
    counting.bytes_read() < 512,
    "walk_sealed_frames_to must not read 64 KiB payloads, read {} bytes",
    counting.bytes_read()
  );
  assert!(
    verify_record_boundary_at(&counting, recs[2].end(), &seal, BoundaryHint::default()).is_ok()
  );

  // Negative: mid-record applied inside r3 (after >= 2 dead tail records) is refused.
  let mid_r3 = recs[2].offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap() + 100;
  assert!(matches!(
    verify_record_boundary_at(&counting, mid_r3, &seal, from_r1),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));

  // Case 2D (post-resync intermediate r2 trailer damaged alongside r3 trailer): r3.end() recovers
  // cleanly via bounded ScanWindow fallback, while mid_r3 remains strictly refused.
  let sim_broken_mid = counting.inner;
  sim_broken_mid
    .inject(Fault::BitFlip {
      offset: recs[1].end() - 1,
      bit: 0,
      stored: true,
    })
    .unwrap();
  assert!(verify_record_boundary_at(&sim_broken_mid, recs[2].end(), &seal, from_r1).is_ok());
  assert!(matches!(
    verify_record_boundary_at(&sim_broken_mid, mid_r3, &seal, from_r1),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// A-946 R6 BLOCKER 2 (`verify_damaged_boundary_record` header-first & preceding-fault tolerance):
/// Do: test directly on `SimFile` (1) Case 2A boundary-spanning 16-byte zero burst at
/// `[r2.offset - 8, r2.offset + 8)` with `max_prior_row = r1` AND with `max_prior_row = None`,
/// (2) Case 2B prior header fault in `r1` + header flip in `r2` (Path 2), and (3) Case 2C prior
/// header fault in `r1` + closed section-head flip in `r2` (header-first Branch A).
///
/// Expect: every case succeeds cleanly under `verify_record_boundary_at`.
#[test]
fn r6_verify_damaged_boundary_record_preceding_fault_paths() {
  let seal = [0x63u8; SEAL_BYTES];

  // Case 2A: boundary-spanning 16-byte burst spanning r1 trailer end + r2 header start.
  let (sim_2a, recs_2a) = seed_sealed_sim_records(209, seal, 64, 2);
  sim_2a
    .write_all_at(&[0u8; 16], recs_2a[1].offset - 8)
    .unwrap();
  sim_2a.sync_data().unwrap();
  let hint_2a = BoundaryHint {
    row: Some((recs_2a[1].offset, recs_2a[1].len)),
    row_identity: Some(recs_2a[1].identity),
    max_prior_row: Some((recs_2a[0].offset, recs_2a[0].end())),
  };
  assert!(verify_record_boundary_at(&sim_2a, recs_2a[1].end(), &seal, hint_2a).is_ok());
  assert!(
    verify_record_boundary_at(
      &sim_2a,
      recs_2a[1].end(),
      &seal,
      BoundaryHint {
        row: hint_2a.row,
        row_identity: hint_2a.row_identity,
        max_prior_row: None,
      },
    )
    .is_ok()
  );

  // Case 2B: prior r1 header flipped + r2 header flipped (Path 2 SLCC + S_TAG chain).
  let (sim_2b, recs_2b) = seed_sealed_sim_records(210, seal, 64, 3);
  sim_2b
    .inject(Fault::BitFlip {
      offset: recs_2b[1].offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim_2b
    .inject(Fault::BitFlip {
      offset: recs_2b[2].offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint_2b = BoundaryHint {
    row: Some((recs_2b[2].offset, recs_2b[2].len)),
    row_identity: Some(recs_2b[2].identity),
    max_prior_row: Some((recs_2b[0].offset, recs_2b[0].end())),
  };
  assert!(verify_record_boundary_at(&sim_2b, recs_2b[2].end(), &seal, hint_2b).is_ok());

  // Case 2C: prior r1 header flipped + r2 closed section head flipped (header-first Branch A).
  let (sim_2c, recs_2c) = seed_sealed_sim_records(211, seal, 64, 3);
  sim_2c
    .inject(Fault::BitFlip {
      offset: recs_2c[1].offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim_2c
    .inject(Fault::BitFlip {
      offset: recs_2c[2].offset + u64::try_from(HEADER_BYTES).unwrap() + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint_2c = BoundaryHint {
    row: Some((recs_2c[2].offset, recs_2c[2].len)),
    row_identity: Some(recs_2c[2].identity),
    max_prior_row: Some((recs_2c[0].offset, recs_2c[0].end())),
  };
  assert!(verify_record_boundary_at(&sim_2c, recs_2c[2].end(), &seal, hint_2c).is_ok());
}

/// Encodes an unkeyed 48-byte `SLCC` trailer declaring `record_len` and `identity`.
fn make_r7_unkeyed_slcc(identity: &[u8; IDENTITY], record_len: u64) -> [u8; TRAILER_BYTES] {
  let mut out = [0u8; TRAILER_BYTES];
  encode_trailer(identity, record_len, &mut out);
  out
}

/// Case 1A (ZERO media faults): abandoned `open_record` before `open_section` over stale payload
/// containing an unkeyed `SLCC` trailer must be refused by `verify_record_boundary_at`.
fn assert_r7_case_1a_abandoned_open_record_refused(seal: &[u8; SEAL_BYTES]) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(301);
  sim.write_all_at(&encode_seal_preamble(seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, *seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 1, 1, &[0x11u8; 128]);
  let abandoned_start = r1.end();
  let fake_applied = abandoned_start + 300;
  let fake_slcc = make_r7_unkeyed_slcc(&[0xEEu8; IDENTITY], fake_applied - abandoned_start);
  let mut stale = vec![0x22u8; 400];
  let rel = usize::try_from(fake_applied - u64::try_from(TRAILER_BYTES).unwrap() - abandoned_start)
    .unwrap();
  stale[rel..rel + TRAILER_BYTES].copy_from_slice(&fake_slcc);
  log.file().write_all_at(&stale, abandoned_start).unwrap();
  log.file().sync_data().unwrap();
  log.open_record(header(2, 1)).unwrap();
  log.abandon_open();
  log.file().sync_data().unwrap();
  let sim = log.into_file();
  let hint = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((r1.offset, r1.end())),
  };
  assert!(matches!(
    verify_record_boundary_at(&sim, fake_applied, seal, hint),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// Case 1B: single closed section-head bit flip in 1-section `r1` + mid-payload `applied` with an
/// unkeyed `SLCC` trailer inside `r1`'s own payload must be refused.
fn assert_r7_case_1b_mid_payload_applied_refused(seal: &[u8; SEAL_BYTES]) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(302);
  sim.write_all_at(&encode_seal_preamble(seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, *seal, |_, _| {}).unwrap();
  let body_start = preamble_len + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let mid_r1 = body_start + 256;
  let fake_slcc = make_r7_unkeyed_slcc(&[0xDDu8; IDENTITY], mid_r1 - preamble_len);
  let mut body = vec![0x33u8; 1024];
  let rel = usize::try_from(mid_r1 - u64::try_from(TRAILER_BYTES).unwrap() - body_start).unwrap();
  body[rel..rel + TRAILER_BYTES].copy_from_slice(&fake_slcc);
  let r1 = append_for(&mut log, Tool::Git, 1, 1, &body);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + u64::try_from(HEADER_BYTES).unwrap() + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  assert!(matches!(
    verify_record_boundary_at(&sim, mid_r1, seal, BoundaryHint::default()),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// Case 1C: single closed section-head bit flip in `r1` + bogus `applied` inside `r3`'s payload
/// claiming `record_start == r1.offset` overlapping `hint.max_prior_row = r2` must be refused.
fn assert_r7_case_1c_overlapping_max_prior_row_refused(seal: &[u8; SEAL_BYTES]) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(303);
  sim.write_all_at(&encode_seal_preamble(seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, *seal, |_, _| {}).unwrap();
  let r1 = append_for(&mut log, Tool::Git, 1, 1, &[0x44u8; 128]);
  let r2 = append_for(&mut log, Tool::Git, 1, 2, &[0x55u8; 128]);
  let r3_body_start = r2.end() + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let mid_r3 = r3_body_start + 256;
  let fake_slcc = make_r7_unkeyed_slcc(&[0xCCu8; IDENTITY], mid_r3 - r1.offset);
  let mut r3_body = vec![0x66u8; 1024];
  let rel =
    usize::try_from(mid_r3 - u64::try_from(TRAILER_BYTES).unwrap() - r3_body_start).unwrap();
  r3_body[rel..rel + TRAILER_BYTES].copy_from_slice(&fake_slcc);
  let _r3 = append_for(&mut log, Tool::Git, 1, 3, &r3_body);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + u64::try_from(HEADER_BYTES).unwrap() + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((r2.offset, r2.end())),
  };
  assert!(matches!(
    verify_record_boundary_at(&sim, mid_r3, seal, hint),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// Case 1D: 2-section `r1` with section 0 head damaged and intact section 1 + truncated `applied`
/// inside section 0 payload cutting off section 1 must be refused.
fn assert_r7_case_1d_truncated_two_section_refused(seal: &[u8; SEAL_BYTES]) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(304);
  sim.write_all_at(&encode_seal_preamble(seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, *seal, |_, _| {}).unwrap();
  let body0_start = preamble_len + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap();
  let trunc_applied = body0_start + 128;
  let fake_slcc = make_r7_unkeyed_slcc(&[0xBBu8; IDENTITY], trunc_applied - preamble_len);
  let mut body0 = vec![0x77u8; 512];
  let rel =
    usize::try_from(trunc_applied - u64::try_from(TRAILER_BYTES).unwrap() - body0_start).unwrap();
  body0[rel..rel + TRAILER_BYTES].copy_from_slice(&fake_slcc);
  let mut rec = log.begin(header(1, 2)).unwrap();
  rec
    .section(SectionKind::Payload, u64::try_from(body0.len()).unwrap())
    .unwrap();
  rec.piece(&body0).unwrap();
  rec.section(SectionKind::Record, 64).unwrap();
  rec.piece(&[0x88u8; 64]).unwrap();
  let r1 = rec.commit().unwrap();
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + u64::try_from(HEADER_BYTES).unwrap() + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  assert!(matches!(
    verify_record_boundary_at(&sim, trunc_applied, seal, BoundaryHint::default()),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// Positive single-bit flip check at `head + rel` on a 1-section and 2-section record (both
/// section 0 and section 1 heads).
fn assert_r7_positive_flip_at_head_rel(seal: &[u8; SEAL_BYTES], rel: u64) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let (sim1, recs1) = seed_sealed_sim_records(305 + rel, *seal, 192, 1);
  let head0 = recs1[0].offset + u64::try_from(HEADER_BYTES).unwrap();
  sim1
    .inject(Fault::BitFlip {
      offset: head0 + rel,
      bit: 0,
      stored: true,
    })
    .unwrap();
  assert!(
    verify_record_boundary_at(&sim1, recs1[0].end(), seal, BoundaryHint::default()).is_ok(),
    "1-section single-bit flip at head+{rel} must authenticate"
  );

  let (sim2, r2) = seed_r7_two_section_record(320 + rel, seal, preamble_len);
  sim2
    .inject(Fault::BitFlip {
      offset: r2.offset + u64::try_from(HEADER_BYTES).unwrap() + rel,
      bit: 1,
      stored: true,
    })
    .unwrap();
  assert!(
    verify_record_boundary_at(&sim2, r2.end(), seal, BoundaryHint::default()).is_ok(),
    "2-section section-0 single-bit flip at head+{rel} must authenticate"
  );

  let (sim3, r3) = seed_r7_two_section_record(330 + rel, seal, preamble_len);
  let sec1_head = r3.offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap() + 144;
  sim3
    .inject(Fault::BitFlip {
      offset: sec1_head + rel,
      bit: 2,
      stored: true,
    })
    .unwrap();
  assert!(
    verify_record_boundary_at(&sim3, r3.end(), seal, BoundaryHint::default()).is_ok(),
    "2-section section-1 single-bit flip at head+{rel} must authenticate"
  );
}

/// Seeds one 2-section (`Payload(144)` + `Texts(72)`) sealed record for R7 single-bit tests.
fn seed_r7_two_section_record(
  seed: u64,
  seal: &[u8; SEAL_BYTES],
  preamble_len: u64,
) -> (SimFile, Located) {
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, *seal, |_, _| {}).unwrap();
  let mut rec = log.begin(header(1, 2)).unwrap();
  rec.section(SectionKind::Payload, 144).unwrap();
  rec.piece(&[0x3Cu8; 144]).unwrap();
  let texts_bytes = crate::texts::encode(&[crate::texts::TextEntry {
    path: b"r7-file".to_vec(),
    tool_id: vec![0x11u8; 4],
    text: [0x22u8; 32],
    len: 144,
    base: None,
    place: crate::texts::Place {
      payload: [0x33u8; 32],
      offset: 0,
      len: 144,
    },
    form: crate::texts::Form::Raw,
  }]);
  rec
    .section(
      SectionKind::Texts,
      u64::try_from(texts_bytes.len()).unwrap(),
    )
    .unwrap();
  rec.piece(&texts_bytes).unwrap();
  let located = rec.commit().unwrap();
  (log.into_file(), located)
}

/// Positive single-bit closed section-head flips across `S_KIND`, `S_FLAGS`, `S_TAG`, `S_LEN`,
/// and `S_CRC` on both 1-section and 2-section records must authenticate against `trailer_id`.
fn assert_r7_positive_single_bit_section_head_flips(seal: &[u8; SEAL_BYTES]) {
  let head_rel_offsets: [u64; 5] = [
    0,
    u64::try_from(S_FLAGS).unwrap(),
    u64::try_from(S_TAG).unwrap(),
    u64::try_from(S_LEN).unwrap(),
    u64::try_from(S_CRC).unwrap(),
  ];
  for rel in head_rel_offsets {
    assert_r7_positive_flip_at_head_rel(seal, rel);
  }
}

/// A-946 R7 BLOCKER 1 (`verify_damaged_closed_section_authenticated` & `max_prior_row` non-overlap):
/// Do: test all 4 boundary-bypass negative cases (zero-fault abandoned `open_record` tail,
/// mid-payload `applied`, overlapping `max_prior_row`, truncated 2-section `r1`) AND positive
/// single-bit flips in `S_KIND`/`S_FLAGS`/`S_TAG`/`S_LEN`/`S_CRC` on 1-section and 2-section
/// records.
///
/// Expect: all 4 invalid boundaries are refused, while every genuine single-bit closed section-head
/// flip authenticates via 256-bit keyed BLAKE3 `trailer_id`.
#[test]
fn r7_damaged_closed_section_refuses_bypass_and_authenticates_single_bit_flips() {
  let seal = [0xA7u8; SEAL_BYTES];
  assert_r7_case_1a_abandoned_open_record_refused(&seal);
  assert_r7_case_1b_mid_payload_applied_refused(&seal);
  assert_r7_case_1c_overlapping_max_prior_row_refused(&seal);
  assert_r7_case_1d_truncated_two_section_refused(&seal);
  assert_r7_positive_single_bit_section_head_flips(&seal);
}

/// R7 Blocker 2 Case 2A: prior `r1` section-head flip + `r2` header flip recovers cleanly.
fn assert_r7_post_resync_case_2a(seal: [u8; SEAL_BYTES]) {
  let (sim_2a, recs_2a) = seed_sealed_sim_records(340, seal, 128, 3);
  sim_2a
    .inject(Fault::BitFlip {
      offset: recs_2a[1].offset + u64::try_from(HEADER_BYTES).unwrap() + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim_2a
    .inject(Fault::BitFlip {
      offset: recs_2a[2].offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint_2a = BoundaryHint {
    row: Some((recs_2a[2].offset, recs_2a[2].len)),
    row_identity: Some(recs_2a[2].identity),
    max_prior_row: Some((recs_2a[0].offset, recs_2a[0].end())),
  };
  assert!(verify_record_boundary_at(&sim_2a, recs_2a[2].end(), &seal, hint_2a).is_ok());
}

/// R7 Blocker 2 Cases 2B–2D: prior `r1` fault (header / section-head / trailer flip) + dead tail
/// `r2` trailer flip recovers cleanly, while mid-record `applied` inside `r2` is still refused.
fn assert_r7_post_resync_case_2b_to_2d(
  seal: [u8; SEAL_BYTES],
  seed: u64,
  r1_fault: fn(&Located) -> u64,
) {
  let (sim, recs) = seed_sealed_sim_records(seed, seal, 256, 3);
  sim
    .inject(Fault::BitFlip {
      offset: r1_fault(&recs[1]),
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim
    .inject(Fault::BitFlip {
      offset: recs[2].end() - 1,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((recs[0].offset, recs[0].end())),
  };
  assert!(verify_record_boundary_at(&sim, recs[2].end(), &seal, hint).is_ok());
  let mid_r2 = recs[2].offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap() + 64;
  assert!(matches!(
    verify_record_boundary_at(&sim, mid_r2, &seal, hint),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// A-946 R7 BLOCKER 2 (`verify_preceding_damaged_section_record` & `walk_sealed_frames_to`
/// post-resync `ScanWindow` fallback): Do: inject Cases 2A–2E (prior `r1` section-head flip + `r2`
/// header flip; prior `r1` header/section-head/trailer flip + dead tail `r2` trailer flip; prior
/// `r1` header flip + forgotten `r2` + valid `r3` + 16B boundary burst) plus mid-record `applied`
/// past broken `r1`.
///
/// Expect: all 5 post-resync single-fault cases recover cleanly, while mid-record `applied` past
/// broken `r1` is refused.
#[test]
fn r7_post_resync_single_fault_recovers_and_refuses_mid_record() {
  let seal = [0x63u8; SEAL_BYTES];
  assert_r7_post_resync_case_2a(seal);
  for (seed, r1_fault) in [
    (341u64, (|r: &Located| r.offset + 2) as fn(&Located) -> u64),
    (
      342,
      (|r: &Located| r.offset + u64::try_from(HEADER_BYTES).unwrap() + 2) as fn(&Located) -> u64,
    ),
    (343, (|r: &Located| r.end() - 1) as fn(&Located) -> u64),
  ] {
    assert_r7_post_resync_case_2b_to_2d(seal, seed, r1_fault);
  }

  // Case 2E: prior r1 header flip + forgotten r2 + valid r3 + 16B boundary-spanning burst.
  let (sim_2e, recs_2e) = seed_sealed_sim_records(344, seal, 128, 4);
  sim_2e
    .inject(Fault::BitFlip {
      offset: recs_2e[1].offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  sim_2e
    .write_all_at(&[0u8; 16], recs_2e[3].offset - 8)
    .unwrap();
  sim_2e.sync_data().unwrap();
  let hint_2e = BoundaryHint {
    row: Some((recs_2e[3].offset, recs_2e[3].len)),
    row_identity: Some(recs_2e[3].identity),
    max_prior_row: Some((recs_2e[0].offset, recs_2e[0].end())),
  };
  assert!(verify_record_boundary_at(&sim_2e, recs_2e[3].end(), &seal, hint_2e).is_ok());
}

/// R7 `WG_S1`: refused `open_section(OutOfOrder)` preserves section 0's open `0x80` head on disk
/// so post-abandon recovery keeps the O(1) `UnwrittenTail` fast path.
fn assert_r7_open_section_out_of_order_keeps_open_head(seal: [u8; SEAL_BYTES], start: u64) {
  let sim = file(350);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  log.open_record(header(1, 1)).unwrap();
  log.open_section(SectionKind::Payload, 65_536).unwrap();
  log.open_piece(&vec![0xAAu8; 65_536]).unwrap();
  assert!(matches!(
    log.open_section(SectionKind::Record, 16),
    Err(LogError::OutOfOrder("more sections than the header names"))
  ));
  let head_off = start + u64::try_from(HEADER_BYTES).unwrap();
  let mut head = [0u8; SECTION_HEAD_BYTES];
  log.file().read_exact_at(&mut head, head_off).unwrap();
  assert_eq!(head[S_FLAGS], SECTION_OPEN_FLAG);
  assert!(decode_section_head(&head, head_off, &seal).is_none());
  assert_eq!(
    decode_open_section_head(&head, head_off, &seal),
    Some((SectionKind::Payload, 65_536))
  );
  log.abandon_open();
  let counting = CountingFile::new(log.into_file());
  let rec = ChangesetLog::recover_sealed(counting, start, seal, |_, _| {}).unwrap();
  assert!(
    rec.file().bytes_read() < 512,
    "O(1) UnwrittenTail fast path lost: read {} bytes",
    rec.file().bytes_read()
  );
}

/// R7 `WG_S2`: `open_section(_, u64::MAX)` refuses `LogError::TooLarge` without closing section 0
/// or writing an open head to disk.
fn assert_r7_open_section_overflow_preserves_disk(seal: [u8; SEAL_BYTES], start: u64) {
  let head_off = start + u64::try_from(HEADER_BYTES).unwrap();
  let sim2 = file(351);
  sim2.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim2.sync_data().unwrap();
  let mut log2 = ChangesetLog::recover_sealed(sim2, start, seal, |_, _| {}).unwrap();
  log2.open_record(header(1, 2)).unwrap();
  log2.open_section(SectionKind::Payload, 8).unwrap();
  log2.open_piece(&[0x55u8; 8]).unwrap();
  assert!(matches!(
    log2.open_section(SectionKind::Record, u64::MAX),
    Err(LogError::TooLarge)
  ));
  let mut head0 = [0u8; SECTION_HEAD_BYTES];
  log2.file().read_exact_at(&mut head0, head_off).unwrap();
  assert_eq!(head0[S_FLAGS], SECTION_OPEN_FLAG);
  assert_eq!(
    log2.file().len().unwrap(),
    head_off + u64::try_from(SECTION_HEAD_BYTES).unwrap() + 8
  );

  let sim3 = file(352);
  sim3.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim3.sync_data().unwrap();
  let mut log3 = ChangesetLog::recover_sealed(sim3, start, seal, |_, _| {}).unwrap();
  log3.open_record(header(1, 1)).unwrap();
  assert!(matches!(
    log3.open_section(SectionKind::Payload, u64::MAX),
    Err(LogError::TooLarge)
  ));
  assert_eq!(log3.file().len().unwrap(), head_off);
}

/// A-946 R7 `WG_S1` & `WG_S2` (`open_section` pre-close & `u64` overflow guards): Do: (1) write a
/// full 64 KiB section 0 on a 1-section record and call `open_section` a second time (`OutOfOrder`),
/// then abandon and recover on `CountingFile`; (2) call `open_section(_, u64::MAX)` on both a
/// 2-section record after section 0 and a fresh 1-section record.
///
/// Expect: (1) section 0's head stays open (`0x80`) on disk so post-abandon recovery uses the O(1)
/// `UnwrittenTail` fast path (`< 512` bytes read); (2) overflow refuses `LogError::TooLarge`
/// without closing section 0 or writing an open head to disk.
#[test]
fn r7_open_section_out_of_order_and_overflow_preserve_prior_open_head() {
  let seal = [0x42u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  assert_r7_open_section_out_of_order_keeps_open_head(seal, start);
  assert_r7_open_section_overflow_preserves_disk(seal, start);
}

/// Appends one multi-section record whose sections have lengths in `lens` filled with `fill`.
fn append_sections_with_lens(
  log: &mut ChangesetLog<SimFile>,
  seq: u64,
  lens: &[usize],
  fill: u8,
) -> Located {
  let mut rec = log
    .begin(header(seq, u16::try_from(lens.len()).unwrap()))
    .unwrap();
  for &len in lens {
    rec
      .section(SectionKind::Record, u64::try_from(len).unwrap())
      .unwrap();
    if len > 0 {
      rec.piece(&vec![fill; len]).unwrap();
    }
  }
  rec.commit().unwrap()
}

/// R8 Wire-B1 case: 2 broken headers with `middle_count` intact `sections_each`-section records
/// between them + a damaged tail trailer (or mid-record refusal) stays linear under `ResyncBudget`.
fn assert_r8_wire_b1_case(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  middle_count: usize,
  sections_each: usize,
  body_len: usize,
) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, seal, |_, _| {}).unwrap();
  let r0 = append_sections_with_lens(&mut log, 1, &[16], 0x11);
  let r_broken1 = append_sections_with_lens(&mut log, 2, &[body_len], 0x22);
  let mid_lens = vec![body_len; sections_each];
  for idx in 0..middle_count {
    let seq = u64::try_from(idx + 3).unwrap();
    append_sections_with_lens(&mut log, seq, &mid_lens, 0x33);
  }
  let r_broken2 = append_sections_with_lens(
    &mut log,
    u64::try_from(middle_count + 3).unwrap(),
    &[body_len],
    0x44,
  );
  let r_tail = append_sections_with_lens(
    &mut log,
    u64::try_from(middle_count + 4).unwrap(),
    &[body_len.max(64)],
    0x55,
  );
  let sim = log.into_file();
  for off in [r_broken1.offset + 2, r_broken2.offset + 2, r_tail.end() - 1] {
    sim
      .inject(Fault::BitFlip {
        offset: off,
        bit: 0,
        stored: true,
      })
      .unwrap();
  }
  let hint = BoundaryHint {
    row: None,
    row_identity: None,
    max_prior_row: Some((r0.offset, r0.end())),
  };
  let counting = CountingFile::new(sim);
  assert!(
    verify_record_boundary_at(&counting, r_tail.end(), &seal, hint).is_ok(),
    "seed={seed}: O(N) resync walk must accept valid tail boundary"
  );
  let span = r_tail.end() - r0.end();
  assert!(
    counting.bytes_read() <= span.saturating_mul(4).saturating_add(4096),
    "seed={seed}: resync walk bytes_read={} exceeded linear bound over span={span}",
    counting.bytes_read()
  );
  let mid_tail = r_tail.offset + u64::try_from(HEADER_BYTES + SECTION_HEAD_BYTES).unwrap() + 16;
  assert!(matches!(
    verify_record_boundary_at(&counting, mid_tail, &seal, hint),
    Err(LogError::Corrupt(
      "a checkpoint offset not at a record boundary"
    ))
  ));
}

/// A-946 R8 WIRE BLOCKER 1 (`resync_walk_sealed_frames_to` O(N) non-re-walking): Do: place 15
/// intact 1-section records (and 4 intact 100-section records) between two header-damaged records
/// followed by a trailer-damaged tail record, then run `verify_record_boundary_at` on a
/// `CountingFile`.
///
/// Expect: exact tail boundary authenticates in strictly linear read bytes without exhausting
/// `ResyncBudget`, while mid-record `applied` inside the tail record stays strictly refused.
#[test]
fn r8_wire_b1_resync_walk_stays_linear_across_intact_records_between_broken_records() {
  let seal = [0x81u8; SEAL_BYTES];
  assert_r8_wire_b1_case(360, seal, 15, 1, 0);
  assert_r8_wire_b1_case(361, seal, 25, 1, 128);
  assert_r8_wire_b1_case(362, seal, 4, 100, 0);
}

/// R8 Wire-B2 case: multi-section record with single-bit `S_LEN` flip in section 0 recovers cleanly
/// via memoized suffix framing (both direct boundary and Path 3 preceding record), while a bogus
/// mid-section `applied` stays refused.
fn assert_r8_wire_b2_slen_case(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  lens: &[usize],
  flip_byte_in_head: u64,
  flip_bit: u8,
) {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(seed);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, seal, |_, _| {}).unwrap();
  let r1 = append_sections_with_lens(&mut log, 1, lens, 0x5A);
  let r2 = append_sections_with_lens(&mut log, 2, &[64], 0x77);
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: r1.offset + u64::try_from(HEADER_BYTES).unwrap() + flip_byte_in_head,
      bit: flip_bit,
      stored: true,
    })
    .unwrap();
  let hint_r1 = BoundaryHint {
    row: Some((r1.offset, r1.len)),
    row_identity: Some(r1.identity),
    max_prior_row: None,
  };
  assert!(
    verify_record_boundary_at(&sim, r1.end(), &seal, hint_r1).is_ok(),
    "seed={seed}: single-bit S_LEN flip in multi-section record must authenticate"
  );
  // Path 3: preceding multi-section S_LEN flip + r2 header flip.
  sim
    .inject(Fault::BitFlip {
      offset: r2.offset + 2,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let hint_r2 = BoundaryHint {
    row: Some((r2.offset, r2.len)),
    row_identity: Some(r2.identity),
    max_prior_row: Some((r1.offset, r1.end())),
  };
  assert!(
    verify_record_boundary_at(&sim, r2.end(), &seal, hint_r2).is_ok(),
    "seed={seed}: Path 3 preceding multi-section S_LEN flip + r2 header flip must authenticate"
  );
}

/// A-946 R8 WIRE BLOCKER 2 (`verify_damaged_middle_section_authenticated` suffix memoization &
/// derived probe budget): Do: inject single-bit `S_LEN` flips into section 0 of a 12-section
/// (`0B * 11 + 48B`, bit 5) and a 30-section (`16B * 29 + 512B`, bit 8) committed record, checking
/// both direct boundary verification and Path 3 (`r1` `S_LEN` flip + `r2` header flip).
///
/// Expect: every case authenticates cleanly without exhausting `ResyncBudget`.
#[test]
fn r8_wire_b2_multi_section_slen_single_bit_flip_memoizes_and_recovers() {
  let seal = [0x82u8; SEAL_BYTES];
  let mut lens_12 = vec![0usize; 11];
  lens_12.push(48);
  assert_r8_wire_b2_slen_case(370, seal, &lens_12, u64::try_from(S_LEN).unwrap(), 5);
  let mut lens_30 = vec![16usize; 29];
  lens_30.push(512);
  assert_r8_wire_b2_slen_case(371, seal, &lens_30, u64::try_from(S_LEN + 1).unwrap(), 0);
}

/// A-946 R16 S5 (`Appending::commit` pre-commit `Texts` validation): Do: begin a record through
/// `ChangesetLog::begin`, write an undecodable `SectionKind::Texts` section, call `commit()`, then
/// append a valid record and recover the log.
///
/// Expect: `Appending::commit` refuses `LogError::Corrupt("an invalid texts section")` BEFORE
/// writing `SLCC`, leaving `log.end()` unchanged so the subsequent valid record commits at the
/// same offset and recovery sees only the valid records.
#[test]
fn r16_appending_commit_refuses_invalid_texts_before_trailer() {
  let seal = [0x91u8; SEAL_BYTES];
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(380);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, preamble_len, seal, |_, _| {}).unwrap();
  let r1 = append_sections_with_lens(&mut log, 1, &[32], 0x41);
  let end_before = log.end();

  let mut bad = log.begin(header(2, 2)).unwrap();
  bad.section(SectionKind::Record, 4).unwrap();
  bad.piece(b"refs").unwrap();
  bad.section(SectionKind::Texts, 24).unwrap();
  bad.piece(&[0xFFu8; 24]).unwrap();
  assert!(matches!(
    bad.commit(),
    Err(LogError::Corrupt("an invalid texts section"))
  ));
  assert_eq!(log.end(), end_before);
  assert!(!log.is_open());

  let r3 = append_sections_with_lens(&mut log, 3, &[48], 0x42);
  assert_eq!(r3.offset, end_before);
  let sim = log.into_file();
  let mut recovered = Vec::new();
  let reopened = ChangesetLog::recover_sealed(sim, preamble_len, seal, |_, loc| {
    recovered.push((loc.header.sequence, loc.offset, loc.len));
  })
  .unwrap();
  assert_eq!(reopened.end(), r3.end());
  assert_eq!(reopened.skipped(), 0);
  assert_eq!(
    recovered,
    vec![(1, r1.offset, r1.len), (3, r3.offset, r3.len)]
  );
}

/// A-946 R16 (`probe_f`): Do: open a record straight on the log, write one `Texts` section of
/// bytes that are no texts manifest, and commit it with the public [`ChangesetLog::commit_open`].
///
/// Expect: the commit refuses `Corrupt("an invalid texts section")`, the log's end does not move,
/// and a following valid record commits where the refused one would have begun.
#[test]
fn commit_open_refuses_an_undecodable_texts_section_with_the_end_unmoved() {
  let mut log = ChangesetLog::recover_sealed(file(41), 0, [0x42; SEAL_BYTES], |_, _| {}).unwrap();
  let end = log.end();
  log.open_record(header(1, 1)).unwrap();
  log.open_section(SectionKind::Texts, 7).unwrap();
  log.open_piece(b"garbage").unwrap();
  assert!(matches!(
    log.commit_open(),
    Err(LogError::Corrupt("an invalid texts section"))
  ));
  assert_eq!(log.end(), end);
  assert!(!log.is_open());
  let located = append(&mut log, 2, b"after", 2);
  assert_eq!(located.offset, end);
}

/// A-946 R16 (reserve order): Do: ask for a `Texts` section of `u64::MAX` bytes with no record
/// open, and then past the sections a record's header names.
///
/// Expect: both refuse `OutOfOrder`, the record's state checked before any buffer is reserved, so
/// the size never reaches the allocator.
#[test]
fn a_texts_section_out_of_order_refuses_before_reserving_its_bytes() {
  let mut log = ChangesetLog::recover_sealed(file(42), 0, [0x43; SEAL_BYTES], |_, _| {}).unwrap();
  assert!(matches!(
    log.open_section(SectionKind::Texts, u64::MAX),
    Err(LogError::OutOfOrder(_))
  ));
  log.open_record(header(1, 0)).unwrap();
  assert!(matches!(
    log.open_section(SectionKind::Texts, u64::MAX),
    Err(LogError::OutOfOrder(_))
  ));
}

/// The section orders the R20 review's `p2a` let go: `Texts` before the payload (its control), then the store's
/// `[Payload, Texts]`, Mercurial's `[Record, Payload, Texts]` and Subversion's `[Payload, Texts, Record]`, each with
/// the payload closed before the last section opens.
const R21_ORDERS: [&[SectionKind]; 4] = [
  &[SectionKind::Texts, SectionKind::Payload],
  &[SectionKind::Payload, SectionKind::Texts],
  &[
    SectionKind::Record,
    SectionKind::Payload,
    SectionKind::Texts,
  ],
  &[
    SectionKind::Payload,
    SectionKind::Texts,
    SectionKind::Record,
  ],
];

/// The most bytes a recovery from a let-go record's start may read: its header and first section head, with room
/// to spare, and a sixteenth of the smallest payload the test lets go.
const R21_ONE_STEP_BYTES: u64 = 4096;

/// Opens a record at the log's end of `order`'s sections, each written whole: `payload` the payload section,
/// `texts` the `Texts` section, and [`committable_body`] any other.
fn r21_open_whole(
  log: &mut ChangesetLog<SimFile>,
  order: &[SectionKind],
  (payload, texts): (&[u8], &[u8]),
) {
  let sections = u16::try_from(order.len()).unwrap();
  log.open_record(header(2, sections)).unwrap();
  for kind in order {
    let body = match kind {
      SectionKind::Payload => payload.to_vec(),
      SectionKind::Texts => texts.to_vec(),
      other => committable_body(*other, b"r21"),
    };
    log
      .open_section(*kind, u64::try_from(body.len()).unwrap())
      .unwrap();
    log.open_piece(&body).unwrap();
  }
}

/// Lets go a record of `order`'s sections opened whole at the end of `log`, refused by the commit's check, or by
/// its own `Texts` when they do not decode: the refusal is that one, the log's end stays `start`, and the first
/// section's head reads open on disk, declaring `u64::MAX`.
fn r21_let_go(
  log: &mut ChangesetLog<SimFile>,
  start: u64,
  order: &[SectionKind],
  bodies: (&[u8], &[u8]),
) {
  r21_open_whole(log, order, bodies);
  let decodes = crate::texts::decode(bodies.1).is_ok();
  let refused = log.commit_open_checked_with(
    SyncPolicy::Sync,
    |_, _| Err::<(), _>(LogError::OutOfOrder("r21: refused by the check")),
    |()| Ok(()),
  );
  assert!(
    matches!(
      (decodes, &refused),
      (true, Err(LogError::OutOfOrder("r21: refused by the check")))
        | (false, Err(LogError::Corrupt("an invalid texts section")))
    ),
    "{order:?}: {refused:?}"
  );
  assert_eq!(log.end(), start);
  let seal = log.seal();
  let head_at = start + u64::try_from(HEADER_BYTES).unwrap();
  let mut head = [0u8; SECTION_HEAD_BYTES];
  log.file().read_exact_at(&mut head, head_at).unwrap();
  let first = order.first().map(|kind| (*kind, u64::MAX));
  assert_eq!(
    decode_open_section_head(&head, head_at, &seal),
    first,
    "{order:?}"
  );
}

/// Lets go each of `records` (its section order, payload and `Texts` bytes) in turn at the end of a fresh sealed log
/// ([`r21_let_go`]), then recovers the log from that end: the end stays put, and the recovery reads fewer than
/// [`R21_ONE_STEP_BYTES`].
fn r21_assert_let_go_passes_in_one_step(records: &[(&[SectionKind], &[u8], &[u8])]) {
  let seal = [0x21u8; SEAL_BYTES];
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let sim = file(2101);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let mut log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  for (order, payload, texts) in records {
    r21_let_go(&mut log, start, order, (payload, texts));
  }
  let counting = CountingFile::new(log.into_file());
  let recovered = ChangesetLog::recover_sealed(counting, start, seal, |_, _| {}).unwrap();
  assert_eq!(recovered.end(), start);
  let read = recovered.file().bytes_read();
  assert!(read < R21_ONE_STEP_BYTES, "{records:?}: read {read} bytes");
}

/// A-946 R21 (the R20 review's `p2a`, `p2b` and a `Texts` section that does not decode, in tree): Do: let go a record
/// of 1 MiB of payload, refused by `commit_open_checked`'s check, in each of [`R21_ORDERS`]; one whose `Texts` section
/// after the payload does not decode; and a 64 KiB record over a let-go 1 MiB one; then recover each log from its end.
///
/// Expect: each let-go leaves the log's end unmoved and its first section's head open on disk declaring `u64::MAX`,
/// and each recovery stops at the end having read fewer than 4096 bytes. Before, a payload closed ahead of the last
/// section, a `Texts` refusal that wrote nothing back, or the tail an earlier, longer record left made the recovery
/// read and hash the whole payload.
#[test]
fn r21_a_let_go_record_reopens_its_first_section_past_every_file_end() {
  let large = vec![0xABu8; 1 << 20];
  let small = vec![0xCDu8; 64 << 10];
  let texts = committable_body(SectionKind::Texts, b"r21");
  for order in R21_ORDERS {
    r21_assert_let_go_passes_in_one_step(&[(order, &large, &texts)]);
  }
  let payload_first: &[SectionKind] = &[SectionKind::Payload, SectionKind::Texts];
  r21_assert_let_go_passes_in_one_step(&[(payload_first, &large, b"not a texts section")]);
  let texts_first: &[SectionKind] = &[SectionKind::Texts, SectionKind::Payload];
  r21_assert_let_go_passes_in_one_step(&[
    (texts_first, &large, &texts),
    (texts_first, &small, &texts),
  ]);
}

/// A [`SimFile`] that refuses every write at or past `writes_from`, and every flush when `refuse_flush`: a disk that
/// fills where a record's trailer goes, or a flush that fails after the bytes before it were written (A-946 R22).
struct RefusingFile {
  inner: SimFile,
  writes_from: u64,
  refuse_flush: bool,
}

/// The refusal a [`RefusingFile`] answers, for operation `op`.
fn refused_io(op: &'static str) -> DiskError {
  DiskError::Io {
    op,
    path: std::path::PathBuf::from("r22-sim"),
    source: std::io::Error::new(std::io::ErrorKind::StorageFull, "r22: refused by the test"),
  }
}

impl BlockFile for RefusingFile {
  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), DiskError> {
    self.inner.read_exact_at(buf, offset)
  }

  fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), DiskError> {
    if offset >= self.writes_from {
      return Err(refused_io("r22: a write past the full disk's end"));
    }
    self.inner.write_all_at(buf, offset)
  }

  fn sync_data(&self) -> Result<(), DiskError> {
    if self.refuse_flush {
      return Err(refused_io("r22: a refused flush"));
    }
    self.inner.sync_data()
  }

  fn len(&self) -> Result<u64, DiskError> {
    self.inner.len()
  }

  fn layout_block(&self) -> Alignment {
    self.inner.layout_block()
  }

  fn alignment(&self) -> Alignment {
    self.inner.alignment()
  }
}

/// The payload of the R22 tests' let-go records: 4 MiB, the R21 review's refused landing.
const R22_PAYLOAD_BYTES: usize = 4 << 20;

/// A fresh log sealed with `seal` over `sim`, recovered from its first record's offset, which it returns.
fn r22_sealed_log<F: BlockFile>(sim: F, seal: [u8; SEAL_BYTES]) -> (ChangesetLog<F>, u64) {
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  (
    ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap(),
    start,
  )
}

/// Recovers `sim` sealed with `seal` from `start`: the end it found, and the bytes it read.
fn r22_recover(sim: SimFile, start: u64, seal: [u8; SEAL_BYTES]) -> (u64, u64) {
  let recovered =
    ChangesetLog::recover_sealed(CountingFile::new(sim), start, seal, |_, _| {}).unwrap();
  (recovered.end(), recovered.file().bytes_read())
}

/// A-946 R22 (the R21 review's `b2`): Do: let go a record of 4 MiB of payload at the end of a fresh sealed log, then
/// over its tail open a record naming no section and let it go (its `Appending` dropped), and on a twin a record
/// naming two sections let go before either begins; then recover each log from its end.
///
/// Expect: each let-go leaves the log's end unmoved, and each recovery stops at the end having read fewer than 4096
/// bytes. Before, a record with no section begun wrote nothing back, so a recovery read the section-less header's
/// trailer from the longer record's bytes, found it broken, and resynchronized over all 4 MiB (4,194,650 bytes read).
#[test]
fn r22_a_let_go_record_with_no_section_begun_passes_a_longer_tail_in_one_step() {
  let large = vec![0xABu8; R22_PAYLOAD_BYTES];
  let texts = committable_body(SectionKind::Texts, b"r22");
  let order: &[SectionKind] = &[SectionKind::Payload, SectionKind::Texts];
  for sections in [0u16, 2] {
    let seal = [0x22u8; SEAL_BYTES];
    let (mut log, start) = r22_sealed_log(file(2201), seal);
    r21_let_go(&mut log, start, order, (&large, &texts));
    drop(log.begin(header(3, sections)).unwrap());
    assert_eq!(log.end(), start);
    assert!(!log.is_open());
    let (end, read) = r22_recover(log.into_file(), start, seal);
    assert_eq!(end, start, "sections={sections}");
    assert!(
      read < R21_ONE_STEP_BYTES,
      "sections={sections}: read {read} bytes"
    );
  }
}

/// Stages a record of a 4 MiB payload and a `Texts` section, both whole, at `log`'s end, ready for `commit_open`.
fn r22_stage_whole<F: BlockFile>(log: &mut ChangesetLog<F>) {
  let large = vec![0x77u8; R22_PAYLOAD_BYTES];
  let texts = committable_body(SectionKind::Texts, b"r22");
  log.open_record(header(4, 2)).unwrap();
  for (kind, body) in [(SectionKind::Payload, &large), (SectionKind::Texts, &texts)] {
    log
      .open_section(kind, u64::try_from(body.len()).unwrap())
      .unwrap();
    log.open_piece(body).unwrap();
  }
}

/// Stages and commits [`r22_stage_whole`]'s record over a fresh log sealed with `seal` whose writes from `writes_from`
/// on are refused, and whose flush is when `refuse_flush`: the commit refused `Disk`, the log's end unmoved and no
/// record open. Then recovers the file from the log's start: the end it found, and the bytes it read.
fn r22_refused_commit(seal: [u8; SEAL_BYTES], writes_from: u64, refuse_flush: bool) -> (u64, u64) {
  let refusing = RefusingFile {
    inner: file(2203),
    writes_from,
    refuse_flush: false,
  };
  let (mut log, start) = r22_sealed_log(refusing, seal);
  log.file.refuse_flush = refuse_flush;
  r22_stage_whole(&mut log);
  let refused = log.commit_open();
  assert!(matches!(refused, Err(LogError::Disk(_))), "{refused:?}");
  assert_eq!(log.end(), start);
  assert!(!log.is_open());
  r22_recover(log.into_file().inner, start, seal)
}

/// A-946 R22 (the R21 review's `s1`): Do: commit a 4 MiB record whose trailer's write is refused (the disk full from
/// the trailer on), and on a twin one whose trailer is written but whose flush is refused; recover each log from its
/// start, against a third twin's clean commit as the oracle.
///
/// Expect: both commits are refused `Disk` with the log's end unmoved and no record open. The refused trailer write
/// recovers to the start having read fewer than 4096 bytes: the record was reopened as the unwritten tail. The refused
/// flush recovers the record whole, to the clean twin's end: its trailer reached the file, so nothing was written back
/// over its first section. Before, the refused trailer write left the first section closed, and the recovery read and
/// hashed all 4 MiB (4,194,634 bytes read).
#[test]
fn r22_a_refused_trailer_write_reopens_the_record_and_a_refused_flush_keeps_it() {
  let seal = [0x23u8; SEAL_BYTES];
  let (mut clean, start) = r22_sealed_log(file(2202), seal);
  r22_stage_whole(&mut clean);
  let committed_end = clean.commit_open().unwrap().end();
  let trailer_at = committed_end - u64::try_from(TRAILER_BYTES).unwrap();
  let (end, read) = r22_refused_commit(seal, trailer_at, false);
  assert_eq!(end, start);
  assert!(read < R21_ONE_STEP_BYTES, "read {read} bytes");
  let (end, _) = r22_refused_commit(seal, u64::MAX, true);
  assert_eq!(end, committed_end);
}

/// Appends one record of two sections (`Record` + `Payload`) via `commit_buffered`.
fn append_buffered(
  log: &mut ChangesetLog<SimFile>,
  sequence: u64,
  body: &[u8],
  piece: usize,
) -> Located {
  let mut record = log.begin(header(sequence, 2)).unwrap();
  record.section(SectionKind::Record, 5).unwrap();
  record.piece(b"heads").unwrap();
  record
    .section(SectionKind::Payload, u64::try_from(body.len()).unwrap())
    .unwrap();
  for chunk in body.chunks(piece.max(1)) {
    record.piece(chunk).unwrap();
  }
  record.commit_buffered().unwrap()
}

/// Opens a sealed `SimFile` with 512-byte sector tearing and an `SLSE` preamble synced at offset 0.
fn s4_sealed_sim(seed: u64, seal: [u8; SEAL_BYTES]) -> (ChangesetLog<SimFile>, u64) {
  let sim = SimFile::new(Alignment::BYTE, Alignment::BYTE, seed).unwrap();
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let log = ChangesetLog::recover_sealed(sim, start, seal, |_, _| {}).unwrap();
  (log, start)
}

/// Recovers a sealed `SimFile` from `SEAL_PREAMBLE_BYTES` using `ChangesetLog::recover_sealed`.
fn s4_recover_sealed(
  sim: SimFile,
  seal: [u8; SEAL_BYTES],
) -> (ChangesetLog<SimFile>, Vec<Located>) {
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let mut found = Vec::new();
  let log = ChangesetLog::recover_sealed(sim, start, seal, |_, located| {
    found.push(*located);
  })
  .unwrap();
  (log, found)
}

/// Appends `payloads` synchronously into `sync_log` and buffered into `buf_log`, checking cursors.
fn s4_append_twin_batches(
  sync_log: &mut ChangesetLog<SimFile>,
  buf_log: &mut ChangesetLog<SimFile>,
  start: u64,
  payloads: &[Vec<u8>],
) -> (Vec<Located>, Vec<Located>) {
  let mut sync_locs = Vec::new();
  let mut buf_locs = Vec::new();
  for (idx, body) in payloads.iter().enumerate() {
    let seq = u64::try_from(idx + 1).unwrap();
    sync_locs.push(append(sync_log, seq, body, 512));
    buf_locs.push(append_buffered(buf_log, seq, body, 512));
    assert_eq!((buf_log.durable_end(), buf_log.end()), (start, start));
    assert_eq!(buf_log.buffered_end(), buf_locs[idx].end());
    assert_eq!(buf_log.sync_barriers(), 0);
  }
  (sync_locs, buf_locs)
}

/// Asserts that every recovered record in `found` matches `expected` payloads byte-for-byte.
fn s4_assert_recovered_payloads(
  recovered: &ChangesetLog<SimFile>,
  found: &[Located],
  expected_locs: &[Located],
  payloads: &[Vec<u8>],
) {
  assert_eq!(found, expected_locs);
  for (loc, expected) in found.iter().zip(payloads) {
    assert_eq!(read_payload(recovered, loc), *expected);
  }
}

/// Asserts that twin sync vs buffered batches agree on offsets/headers/lengths while carrying exact
/// `FORMAT = 4` `durable_end_at_write` stamps and `prev_identity_prefix` hash-chain links.
fn s4_assert_twin_chain_stamps(sync_locs: &[Located], buf_locs: &[Located], start: u64) {
  let mut prev_sync = [0u8; PREV_ID_BYTES];
  let mut prev_buf = [0u8; PREV_ID_BYTES];
  for (sync_loc, buf_loc) in sync_locs.iter().zip(buf_locs) {
    assert_eq!(
      (buf_loc.offset, buf_loc.header, buf_loc.len),
      (sync_loc.offset, sync_loc.header, sync_loc.len)
    );
    assert_eq!(sync_loc.durable_end_at_write, sync_loc.offset);
    assert_eq!(buf_loc.durable_end_at_write, start);
    assert_eq!(sync_loc.prev_identity_prefix, prev_sync);
    assert_eq!(buf_loc.prev_identity_prefix, prev_buf);
    prev_sync = id_prefix(&sync_loc.identity);
    prev_buf = id_prefix(&buf_loc.identity);
  }
}

/// S4 (A-904): Do: write 8 records using `commit_buffered` + one `sync()` vs 8 synchronous
/// `commit_open` records on twin sealed files.
/// Expect: identical record offsets, lengths, headers, and total log length (`FORMAT = 4`), exact
/// authenticated `durable_end_at_write` stamps (`sync_locs[i].offset` vs `start`) and hash-chain
/// links (`prev_identity_prefix`), `sync_barriers() == 1` (1 OS `sync_data` for the batch) vs 8,
/// and identical payloads recovered across `Crash::LoseAll`.
#[test]
fn s4_buffered_batch_matches_sync_wire_layout_byte_for_byte_with_single_barrier() {
  let seal = [0x41u8; SEAL_BYTES];
  let (mut sync_log, start) = s4_sealed_sim(401, seal);
  let (mut buf_log, _) = s4_sealed_sim(402, seal);
  let payloads: Vec<Vec<u8>> = (1u64..=8)
    .map(|seq| {
      payload(
        u8::try_from(seq).unwrap(),
        1_024 + usize::try_from(seq * 137).unwrap(),
      )
    })
    .collect();
  let (sync_locs, buf_locs) = s4_append_twin_batches(&mut sync_log, &mut buf_log, start, &payloads);
  assert_eq!(buf_log.file().stats().unwrap().syncs, 1);
  let synced_end = buf_log.sync().unwrap();
  assert_eq!(
    (synced_end, buf_log.durable_end(), buf_log.buffered_end()),
    (sync_log.end(), sync_log.end(), sync_log.end())
  );
  assert_eq!(
    (
      buf_log.sync_barriers(),
      buf_log.file().stats().unwrap().syncs
    ),
    (1, 2)
  );
  assert_eq!(buf_log.sync().unwrap(), synced_end);
  assert_eq!(buf_log.file().stats().unwrap().syncs, 2);
  s4_assert_twin_chain_stamps(&sync_locs, &buf_locs, start);
  let sim = buf_log.into_file();
  sim.crash(Crash::LoseAll).unwrap();
  let (recovered, found) = s4_recover_sealed(sim, seal);
  assert_eq!(recovered.end(), synced_end);
  s4_assert_recovered_payloads(&recovered, &found, &buf_locs, &payloads);
}

/// Seeds `[1, 2]` synced followed by `[3, 4]` buffered on a fresh sealed `SimFile`.
fn s4_seed_two_synced_two_buffered(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  bodies: (&[u8], &[u8], &[u8], &[u8]),
) -> (ChangesetLog<SimFile>, [Located; 4]) {
  let (mut log, _) = s4_sealed_sim(seed, seal);
  let r1 = append_buffered(&mut log, 1, bodies.0, 512);
  let r2 = append_buffered(&mut log, 2, bodies.1, 512);
  assert_eq!(log.sync().unwrap(), r2.end());
  let r3 = append_buffered(&mut log, 3, bodies.2, 512);
  let r4 = append_buffered(&mut log, 4, bodies.3, 512);
  (log, [r1, r2, r3, r4])
}

/// Verifies `Crash::Random` across 32 seeds ALWAYS recovers a strict prefix of `[r1, r2, r3, r4]`
/// containing `[r1, r2]` (never a `[r1, r2, r4]` hole) and leaves the log cleanly appendable.
fn s4_check_random_crash_seeds(seal: [u8; SEAL_BYTES], bodies: (&[u8], &[u8], &[u8], &[u8])) {
  for seed in 420u64..452 {
    let (log, [r1, r2, r3, r4]) = s4_seed_two_synced_two_buffered(seed, seal, bodies);
    let expected = [r1, r2, r3, r4];
    let sim = log.into_file();
    sim.crash(Crash::Random).unwrap();
    let (mut rec, found) = s4_recover_sealed(sim, seal);
    assert!(
      (2..=4).contains(&found.len()) && found.as_slice() == &expected[..found.len()],
      "seed {seed}: expected strict prefix of [r1..=r4], got {found:?}"
    );
    let r5 = append_buffered(&mut rec, 5, bodies.0, 512);
    assert_eq!(rec.sync().unwrap(), r5.end());
    let sim = rec.into_file();
    sim.crash(Crash::LoseAll).unwrap();
    let (_, after) = s4_recover_sealed(sim, seal);
    assert_eq!(after.last(), Some(&r5), "seed {seed}");
  }
}

/// Verifies exact Rule C recovery on post-sync reorder when unsynced `r3` is lost (both zeroed,
/// overwritten with stale non-zero bytes, and payload-torn `Verify::Damaged` with intact header
/// and `SLCC` trailer) while unsynced `r4` reached media: `ChangesetLog::recover_sealed` stops
/// cleanly at `r2.end()` (`skipped() == 0`, strict prefix `[r1, r2]`) and is idempotent on reopen.
fn s4_check_reordered_post_sync(seal: [u8; SEAL_BYTES], bodies: (&[u8], &[u8], &[u8], &[u8])) {
  let (log, [r1, r2, r3, r4]) = s4_seed_two_synced_two_buffered(455, seal, bodies);
  let mut full = vec![0u8; usize::try_from(r4.end()).unwrap()];
  log.file().read_exact_at(&mut full, 0).unwrap();
  let r3_start = usize::try_from(r3.offset).unwrap();
  let r3_end = usize::try_from(r3.end()).unwrap();
  let r3_mid = r3_start + HEADER_BYTES + SECTION_HEAD_BYTES + 128;

  for (seed, fault_slice, fill_byte) in [
    (456u64, r3_start..r3_end, 0x00u8),
    (457u64, r3_start..r3_end, 0x66u8),
    (458u64, r3_mid..(r3_mid + 512), 0x77u8),
  ] {
    let mut image = full.clone();
    image[fault_slice].fill(fill_byte);
    let reordered = file(seed);
    reordered.write_all_at(&image, 0).unwrap();
    reordered.sync_data().unwrap();
    let (rec, found) = s4_recover_sealed(reordered, seal);
    assert_eq!(
      (found.as_slice(), rec.end(), rec.skipped()),
      ([r1, r2].as_slice(), r2.end(), 0),
      "seed {seed}: unsynced r4 must not survive lost/torn unsynced r3"
    );
    assert_eq!(
      (read_payload(&rec, &r1), read_payload(&rec, &r2)),
      (bodies.0.to_vec(), bodies.1.to_vec())
    );
    let (again, found_again) = s4_recover_sealed(rec.into_file(), seal);
    assert_eq!(
      (found_again.as_slice(), again.end(), again.skipped()),
      ([r1, r2].as_slice(), r2.end(), 0),
      "seed {seed}: reopen must be idempotent"
    );
  }
}

/// S4 Power-Loss Case 1 & 3 (A-904): Do: sync records `[1, 2]`, buffer `[3, 4]` without `sync()`,
/// then simulate power loss (`LoseAll`, `KeepAll`, 32 `Random` seeds, and explicit post-sync
/// reorder).
/// Expect: `[1, 2]` ALWAYS survive intact with exact payloads; `LoseAll` drops `[3, 4]` cleanly;
/// `Random` never corrupts `[1, 2]` and leaves the log cleanly appendable; `KeepAll` keeps all 4.
#[test]
fn s4_power_loss_drops_reorders_tears_post_sync_writes_while_preserving_synced_records() {
  let seal = [0x42u8; SEAL_BYTES];
  let (p1, p2, p3, p4) = (
    payload(1, 2_048),
    payload(2, 3_072),
    payload(3, 4_096),
    payload(4, 2_560),
  );
  let bodies = (p1.as_slice(), p2.as_slice(), p3.as_slice(), p4.as_slice());

  let (log, [r1, r2, _, _]) = s4_seed_two_synced_two_buffered(410, seal, bodies);
  let sim = log.into_file();
  sim.crash(Crash::LoseAll).unwrap();
  let (rec, found) = s4_recover_sealed(sim, seal);
  assert_eq!((found, rec.end()), (vec![r1, r2], r2.end()));
  assert_eq!(
    (read_payload(&rec, &r1), read_payload(&rec, &r2)),
    (p1.clone(), p2.clone())
  );

  let (log, [r1, r2, r3, r4]) = s4_seed_two_synced_two_buffered(411, seal, bodies);
  let sim = log.into_file();
  sim.crash(Crash::KeepAll).unwrap();
  let (rec, found) = s4_recover_sealed(sim, seal);
  assert_eq!((found, rec.end()), (vec![r1, r2, r3, r4], r4.end()));

  s4_check_random_crash_seeds(seal, bodies);
  s4_check_reordered_post_sync(seal, bodies);
}

/// S4 Power-Loss Case 2 (A-904): Do: sync record 1, buffer record 2, then cut the file at every
/// byte across record 2 (including partial unsynced trailer bytes).
/// Expect: every cut short of `r2.end()` recovers strictly `[r1]` with `end == r1.end()`.
#[test]
fn s4_partial_unsynced_trailer_stops_cleanly_at_last_synced_record() {
  let seal = [0x43u8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(460, seal);
  let r1 = append_buffered(&mut log, 1, &payload(11, 512), 256);
  assert_eq!(log.sync().unwrap(), r1.end());
  let r2 = append_buffered(&mut log, 2, &payload(12, 700), 256);
  let full_len = usize::try_from(r2.end()).unwrap();
  let mut full = vec![0u8; full_len];
  log.file().read_exact_at(&mut full, 0).unwrap();
  let trailer_start = r2.end() - u64::try_from(TRAILER_BYTES).unwrap();
  for cut in (r1.end()..r2.end())
    .step_by(17)
    .chain(trailer_start..=r2.end())
  {
    let copy = file(461);
    copy
      .write_all_at(&full[..usize::try_from(cut).unwrap()], 0)
      .unwrap();
    copy.sync_data().unwrap();
    let (rec, found) = s4_recover_sealed(copy, seal);
    if cut == r2.end() {
      assert_eq!(found, vec![r1, r2]);
      assert_eq!(rec.end(), r2.end());
    } else {
      assert_eq!(found, vec![r1], "cut={cut}");
      assert_eq!(rec.end(), r1.end(), "cut={cut}");
    }
  }
}

/// Verifies invalid `Texts` pre-`SLCC` refusal and open-record abandonment on a buffered log.
fn s4_check_cancel_and_invalid_texts(log: &mut ChangesetLog<SimFile>, r1: &Located, r2: &Located) {
  let mut bad = log.begin(header(3, 1)).unwrap();
  bad.section(SectionKind::Texts, 3).unwrap();
  bad.piece(&[0xFF, 0xFF, 0xFF]).unwrap();
  assert!(matches!(
    bad.commit_buffered(),
    Err(LogError::Corrupt("an invalid texts section"))
  ));
  assert_eq!(
    (log.buffered_end(), log.durable_end()),
    (r2.end(), r1.end())
  );

  {
    let mut dropped = log.begin(header(3, 2)).unwrap();
    dropped.section(SectionKind::Record, 5).unwrap();
    dropped.piece(b"heads").unwrap();
    dropped.section(SectionKind::Payload, 1_024).unwrap();
    dropped.piece(&payload(23, 512)).unwrap();
  }
  assert_eq!(log.buffered_end(), r2.end());
}

/// Verifies failed `sync()` locks out appends and leaves `Crash::LoseAll` recovery at `durable_end`.
fn s4_check_sync_error_loss(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(470, seal);
  let r1 = append_buffered(&mut log, 1, &payload(21, 1_024), 512);
  assert_eq!(log.sync().unwrap(), r1.end());
  let r2 = append_buffered(&mut log, 2, &payload(22, 1_024), 512);
  s4_check_cancel_and_invalid_texts(&mut log, &r1, &r2);

  log.file().inject(Fault::SyncError).unwrap();
  assert!(matches!(log.sync(), Err(LogError::Disk(_))));
  assert_eq!(
    (log.durable_end(), log.buffered_end()),
    (r1.end(), r2.end())
  );
  assert!(matches!(
    log.open_record(header(4, 1)),
    Err(LogError::OutOfOrder(_))
  ));
  let sim_lost = log.into_file();
  sim_lost.crash(Crash::LoseAll).unwrap();
  let (rec, found) = s4_recover_sealed(sim_lost, seal);
  assert_eq!((found, rec.end()), (vec![r1], r1.end()));
}

/// Verifies Rebello-ATC-2020-safe retry after transient `Fault::SyncError`.
fn s4_check_sync_error_retry(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(471, seal);
  let r1 = append_buffered(&mut log, 1, &payload(24, 1_024), 512);
  assert_eq!(log.sync().unwrap(), r1.end());
  let r2 = append_buffered(&mut log, 2, &payload(25, 2_048), 512);
  log.file().inject(Fault::SyncError).unwrap();
  assert!(matches!(log.sync(), Err(LogError::Disk(_))));
  assert_eq!(log.sync().unwrap(), r2.end());
  let sim_retried = log.into_file();
  sim_retried.crash(Crash::LoseAll).unwrap();
  let (rec, found) = s4_recover_sealed(sim_retried, seal);
  assert_eq!(found, vec![r1, r2]);
  assert_eq!(read_payload(&rec, &r2), payload(25, 2_048));
}

/// Verifies fail-closed refusal when buffered pages were corrupted before `sync()` retry.
fn s4_check_sync_error_corrupted_retry(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(472, seal);
  let r1 = append_buffered(&mut log, 1, &payload(26, 1_024), 512);
  assert_eq!(log.sync().unwrap(), r1.end());
  let r2 = append_buffered(&mut log, 2, &payload(27, 1_024), 512);
  log.file().inject(Fault::SyncError).unwrap();
  assert!(matches!(log.sync(), Err(LogError::Disk(_))));
  log.file().write_all_at(&[0u8; 32], r2.offset).unwrap();
  assert!(matches!(log.sync(), Err(LogError::Corrupt(_))));
  assert_eq!(log.durable_end(), r1.end());
}

/// S4 Power-Loss Case 5 (A-904): Do: (a) refuse invalid `Texts` pre-`SLCC` on buffered commit,
/// (b) abandon an open record after a buffered record, (c) inject `Fault::SyncError` on `sync()`
/// and test BOTH power-loss recovery AND Rebello-ATC-2020-safe retry + corruption fail-closed.
/// Expect: invalid `Texts` leaves `buffered_end` unmoved; abandoned tail stops cleanly; failed
/// `sync()` leaves `durable_end` unmoved, refuses new appends while `SyncFailed`, recovers cleanly
/// on power loss, persists all buffered bytes on retry even across `Crash::LoseAll`, and fails
/// closed if buffered pages were lost before retry.
#[test]
fn s4_buffered_cancellation_invalid_texts_and_failed_sync_recover_cleanly() {
  let seal = [0x44u8; SEAL_BYTES];
  s4_check_sync_error_loss(seal);
  s4_check_sync_error_retry(seal);
  s4_check_sync_error_corrupted_retry(seal);
}

/// `BlockFile` wrapper that fails one `sync_data()` while preserving dirty page cache (modeling
/// transient `ENOSPC`/`EIO` where buffered pages remain in memory for a subsequent retry).
struct ToggleSyncFailFile {
  inner: SimFile,
  fail_next_sync: core::cell::Cell<bool>,
}

impl BlockFile for ToggleSyncFailFile {
  fn alignment(&self) -> Alignment {
    self.inner.alignment()
  }

  fn len(&self) -> Result<u64, DiskError> {
    self.inner.len()
  }

  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), DiskError> {
    self.inner.read_exact_at(buf, offset)
  }

  fn write_all_at(&self, buf: &[u8], offset: u64) -> Result<(), DiskError> {
    self.inner.write_all_at(buf, offset)
  }

  fn sync_data(&self) -> Result<(), DiskError> {
    if self.fail_next_sync.replace(false) {
      return Err(DiskError::Io {
        op: "sync_data",
        path: std::path::PathBuf::from("toggle-sync-fail"),
        source: std::io::Error::from(std::io::ErrorKind::StorageFull),
      });
    }
    self.inner.sync_data()
  }
}

/// Runs one `ToggleSyncFailFile` sync-commit-while-buffered failure (with `payload_len = None`
/// testing a 0-section record) and asserts `log.sync()` recovers strictly `[r1]` without
/// resurrecting the refused `r2`.
fn s4_assert_toggle_sync_commit_never_resurrects(
  seal: [u8; SEAL_BYTES],
  payload_len: Option<usize>,
) {
  let sim = file(480);
  sim.write_all_at(&encode_seal_preamble(&seal), 0).unwrap();
  sim.sync_data().unwrap();
  let start = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
  let wrapped = ToggleSyncFailFile {
    inner: sim,
    fail_next_sync: core::cell::Cell::new(false),
  };
  let mut log = ChangesetLog::recover_sealed(wrapped, start, seal, |_, _| {}).unwrap();
  let p1 = payload(41, 2_048);
  let r1 = {
    let mut rec = log.begin(header(1, 1)).unwrap();
    rec.section(SectionKind::Payload, 2_048).unwrap();
    rec.piece(&p1).unwrap();
    rec.commit_buffered().unwrap()
  };
  log.file().fail_next_sync.set(true);
  let err = {
    let sections = u16::from(payload_len.is_some());
    let mut rec = log.begin(header(2, sections)).unwrap();
    if let Some(len) = payload_len {
      let body = payload(42, len);
      rec
        .section(SectionKind::Payload, u64::try_from(len).unwrap())
        .unwrap();
      rec.piece(&body).unwrap();
    }
    rec.commit()
  };
  assert!(matches!(err, Err(LogError::Disk(_))));
  assert_eq!(log.sync().unwrap(), r1.end());
  let sim = log.into_file().inner;
  sim.crash(Crash::LoseAll).unwrap();
  let (rec, found) = s4_recover_sealed(sim, seal);
  assert_eq!((found, rec.end()), (vec![r1], r1.end()));
}

/// S4 R2 regression (Gemini B2): Do: buffer `r1`, attempt a synchronous `commit()` of `r2` whose
/// `sync_data()` fails under (a) transient page-cache-preserving `ENOSPC` (both with sections and
/// with 0 sections) and (b) 128 native `SimFile` `Fault::SyncError` seeds; then call `log.sync()`,
/// crash `Crash::LoseAll`, and recover.
/// Expect: `log.sync()` succeeds at `r1.end()` and durably neutralizes `r2` as `UnwrittenTail`,
/// so durable recovery finds strictly `[r1]` with `rec.end() == r1.end()` and never resurrects `r2`.
#[test]
fn s4_sync_commit_flush_failure_while_buffered_never_resurrects_on_sync_retry() {
  let seal = [0x45u8; SEAL_BYTES];
  s4_assert_toggle_sync_commit_never_resurrects(seal, Some(4_096));
  s4_assert_toggle_sync_commit_never_resurrects(seal, None);

  let p1 = payload(51, 1_024);
  let p2 = payload(52, 128);
  for seed in 0u64..128 {
    let (mut log, _) = s4_sealed_sim(seed, seal);
    let r1 = append_buffered(&mut log, 1, &p1, 512);
    log.file().inject(Fault::SyncError).unwrap();
    let res = {
      let mut rec = log.begin(header(2, 1)).unwrap();
      rec
        .section(SectionKind::Payload, u64::try_from(p2.len()).unwrap())
        .unwrap();
      rec.piece(&p2).unwrap();
      rec.commit()
    };
    assert!(matches!(res, Err(LogError::Disk(_))), "seed {seed}");
    let synced_end = log.sync().unwrap();
    assert_eq!(synced_end, r1.end(), "seed {seed}");
    let sim = log.into_file();
    sim.crash(Crash::LoseAll).unwrap();
    let (rec, found) = s4_recover_sealed(sim, seal);
    assert_eq!((found, rec.end()), (vec![r1], r1.end()), "seed {seed}");
  }
}

/// S4 FORMAT = 4 Rule B (`H_PREV_ID` exact-boundary orphan rejection): Do: buffer `[r3_old, r4_old]`
/// past synced `[r1, r2]`, lose `r3_old` while `r4_old` stays on media, recover `[r1, r2]`, then
/// write a new synced `r3_new` of the EXACT same length as `r3_old` so `r4_old` sits at the exact
/// byte boundary `r3_new.end()`, and recover both from preamble and from checkpoint `r3_new.end()`.
/// Expect: Rule B (`prev_identity_prefix` mismatch) rejects stale `r4_old` cleanly (`skipped == 0`,
/// `end == r3_new.end()`) in both full and checkpointed recoveries.
#[test]
fn s4_exact_length_post_crash_rewrite_rejects_stale_chained_orphan() {
  let seal = [0x46u8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(490, seal);
  let r1 = append(&mut log, 1, &payload(1, 512), 256);
  let r2 = append(&mut log, 2, &payload(2, 512), 256);
  let r3_old = append_buffered(&mut log, 3, &payload(3, 1_024), 512);
  let r4_old = append_buffered(&mut log, 4, &payload(4, 1_024), 512);
  let mut image = vec![0u8; usize::try_from(r4_old.end()).unwrap()];
  log.file().read_exact_at(&mut image, 0).unwrap();
  image[usize::try_from(r3_old.offset).unwrap()..usize::try_from(r3_old.end()).unwrap()].fill(0x55);
  let sim = file(491);
  sim.write_all_at(&image, 0).unwrap();
  sim.sync_data().unwrap();

  let (mut reopened, found1) = s4_recover_sealed(sim, seal);
  assert_eq!((found1, reopened.end()), (vec![r1, r2], r2.end()));
  let r3_new = append(&mut reopened, 3, &payload(99, 1_024), 512);
  assert_eq!(
    r3_new.end(),
    r4_old.offset,
    "r3_new must end at exact byte boundary of stale r4_old"
  );
  assert_ne!(r3_new.identity, r3_old.identity);

  let sim2 = reopened.into_file();
  let (rec_full, found_full) = s4_recover_sealed(sim2, seal);
  assert_eq!(
    (found_full, rec_full.end(), rec_full.skipped()),
    (vec![r1, r2, r3_new], r3_new.end(), 0)
  );
  let mut found_ckpt = Vec::new();
  let rec_ckpt =
    ChangesetLog::recover_sealed(rec_full.into_file(), r3_new.end(), seal, |_, loc| {
      found_ckpt.push(*loc)
    })
    .unwrap();
  assert_eq!(
    (found_ckpt, rec_ckpt.end(), rec_ckpt.skipped()),
    (Vec::new(), r3_new.end(), 0)
  );
}

/// Runs one buffered-batch rewind case (`flip_payload` selects `Verify::Damaged` vs
/// `Verify::Broken`) verifying `r4` proves `[r2, r3]` was durable and rewinds once to emit `r3`.
fn s4_check_buffered_batch_rewind(seed: u64, seal: [u8; SEAL_BYTES], flip_payload: bool) {
  let (mut log, _) = s4_sealed_sim(seed, seal);
  let r1 = append(&mut log, 1, &payload(1, 512), 256);
  let r2 = append_buffered(&mut log, 2, &payload(2, 1_024), 512);
  let r3 = append_buffered(&mut log, 3, &payload(3, 1_024), 512);
  assert_eq!(log.sync().unwrap(), r3.end());
  let r4 = append(&mut log, 4, &payload(4, 512), 256);
  assert_eq!(r3.durable_end_at_write, r1.end());
  assert_eq!(r4.durable_end_at_write, r4.offset);
  let flip_at = if flip_payload {
    log.sections(&r2).unwrap()[1].offset + 64
  } else {
    r2.offset + 2
  };
  let sim = log.into_file();
  sim
    .inject(Fault::BitFlip {
      offset: flip_at,
      bit: 0,
      stored: true,
    })
    .unwrap();
  let (rec, found) = s4_recover_sealed(sim, seal);
  assert_eq!(
    (found, rec.end(), rec.skipped()),
    (vec![r1, r3, r4], r4.end(), 1),
    "flip_payload={flip_payload}: r4 proves buffered [r2, r3] was durable"
  );
}

/// S4 FORMAT = 4 Rule C rewind & mid-batch checkpoint: Do: (a) sync `r1`, buffer `[r2, r3]` +
/// `sync()`, sync `r4`, then flip 1 bit in `r2`'s header (`Verify::Broken`) or payload
/// (`Verify::Damaged`) and recover; (b) recover a synced buffered batch `[r2, r3]` starting at
/// mid-batch checkpoint `r2.end()`; (c) abandon an open record and verify `last_identity_prefix`
/// stays pinned to the last committed record.
/// Expect: (a) `r4.durable_end_at_write == r4.offset` proves `[r2, r3]` was durable, rewinding once
/// to recover `[r1, r3, r4]` with `skipped == 1`; (b) mid-batch recovery emits `[r3]`; (c) abandoned
/// records never alter `prev_identity_prefix`.
#[test]
fn s4_buffered_batch_rewind_mid_batch_checkpoint_and_abandon_chain() {
  let seal = [0x47u8; SEAL_BYTES];
  s4_check_buffered_batch_rewind(492, seal, false);
  s4_check_buffered_batch_rewind(493, seal, true);

  let (mut log, _) = s4_sealed_sim(494, seal);
  let r1 = append(&mut log, 1, &payload(10, 512), 256);
  {
    let mut dropped = log.begin(header(99, 1)).unwrap();
    dropped.section(SectionKind::Payload, 256).unwrap();
    dropped.piece(&[0xAAu8; 128]).unwrap();
  }
  let r2 = append_buffered(&mut log, 2, &payload(11, 512), 256);
  assert_eq!(r2.prev_identity_prefix, id_prefix(&r1.identity));
  let r3 = append_buffered(&mut log, 3, &payload(12, 512), 256);
  assert_eq!(r3.prev_identity_prefix, id_prefix(&r2.identity));
  assert_eq!(log.sync().unwrap(), r3.end());
  let mut tail = Vec::new();
  let rec = ChangesetLog::recover_sealed(log.into_file(), r2.end(), seal, |_, loc| {
    tail.push(*loc);
  })
  .unwrap();
  assert_eq!((tail, rec.end(), rec.skipped()), (vec![r3], r3.end(), 0));
}

/// Builds a sealed `SimFile` image with `r1` sync, `r2..=r5` buffered + `sync()`, and optional
/// `r6` sync, returning `(image_bytes, located_records)`.
fn s4_r3_build_midbatch_image(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  with_r6: bool,
) -> (Vec<u8>, Vec<Located>) {
  let (mut log, _) = s4_sealed_sim(seed, seal);
  let mut located = vec![append(&mut log, 1, &payload(1, 3_000), 1_024)];
  for seq in 2u64..=5 {
    located.push(append_buffered(
      &mut log,
      seq,
      &payload(u8::try_from(seq).unwrap(), 3_000),
      1_024,
    ));
  }
  let synced = log.sync().unwrap();
  assert_eq!(synced, located[4].end());
  if with_r6 {
    located.push(append(&mut log, 6, &payload(6, 3_000), 1_024));
  }
  let sim = log.into_file();
  let mut image = vec![0u8; usize::try_from(sim.len().unwrap()).unwrap()];
  sim.read_exact_at(&mut image, 0).unwrap();
  (image, located)
}

/// Recovers `image` (with optional single-bit flips at `flips`) from `from` via `recover_sealed`
/// or from `anchor` via `recover_sealed_from_anchor`, returning `(sequences, end, skipped)`.
fn s4_r3_recover_with_flips(
  image: &[u8],
  seal: [u8; SEAL_BYTES],
  flips: &[u64],
  anchor: Result<AnchorFacts, u64>,
) -> (Vec<u64>, u64, u64) {
  let mut faulted = image.to_vec();
  for &at in flips {
    faulted[usize::try_from(at).unwrap()] ^= 0x01;
  }
  let sim = file(599);
  sim.write_all_at(&faulted, 0).unwrap();
  sim.sync_data().unwrap();
  let mut seqs = Vec::new();
  let log = match anchor {
    Ok(facts) => ChangesetLog::recover_sealed_from_anchor(sim, facts, seal, |_, loc| {
      seqs.push(loc.header.sequence);
    })
    .unwrap(),
    Err(from) => ChangesetLog::recover_sealed(sim, from, seal, |_, loc| {
      seqs.push(loc.header.sequence);
    })
    .unwrap(),
  };
  (seqs, log.end(), log.skipped())
}

/// Verifies stale unsynced orphan rejection at `from` when the pre-anchor trailer before `from`
/// suffers a 1-bit flip (`AnchorDurability::UnverifiedPrior` must NOT accept unproven orphans).
fn s4_r3_check_unverified_prior_rejects_stale_orphan(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(525, seal);
  let _r1 = append(&mut log, 1, &payload(1, 512), 256);
  let r2 = append(&mut log, 2, &payload(2, 512), 256);
  let r3_old = append_buffered(&mut log, 3, &payload(3, 1_024), 512);
  let r4_old = append_buffered(&mut log, 4, &payload(4, 1_024), 512);
  let mut image = vec![0u8; usize::try_from(r4_old.end()).unwrap()];
  log.file().read_exact_at(&mut image, 0).unwrap();
  image[usize::try_from(r3_old.offset).unwrap()..usize::try_from(r3_old.end()).unwrap()].fill(0x55);
  let sim = file(526);
  sim.write_all_at(&image, 0).unwrap();
  sim.sync_data().unwrap();
  let (mut reopened, _) = s4_recover_sealed(sim, seal);
  assert_eq!(reopened.end(), r2.end());
  let r3_new = append(&mut reopened, 3, &payload(99, 1_024), 512);
  assert_eq!(r3_new.end(), r4_old.offset);
  let sim2 = reopened.into_file();
  let mut img2 = vec![0u8; usize::try_from(sim2.len().unwrap()).unwrap()];
  sim2.read_exact_at(&mut img2, 0).unwrap();
  let trailer_bit = r3_new.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;
  let got = s4_r3_recover_with_flips(&img2, seal, &[trailer_bit], Err(r3_new.end()));
  assert_eq!(got, (Vec::new(), r3_new.end(), 0));
}

/// S4 R3 regression (P2 / P4 — `midbatch_anchor_fault`): Do: build `[r1(sync), r2..r5(buffered),
/// sync(), optional r6(sync)]`, recover from mid-batch anchor `from = r3.offset` under all three
/// R3 single-bit faults (`hdr_at_from`, `trailer_pre` with and without `r6`, `hdr_eof`), plus a
/// simultaneous double fault (`trailer_pre` + `hdr_at_from`) via `recover_sealed_from_anchor`, and
/// a negative control ensuring an unverified pre-anchor trailer never admits a stale unsynced orphan.
/// Expect: every durable record past the fault survives with exact `end` and `skipped`, and the
/// unproven stale orphan is still refused cleanly.
#[test]
fn s4_r3_midbatch_anchor_media_faults_preserve_trailing_durable_records() {
  let seal = [0x48u8; SEAL_BYTES];
  let (img_r6, locs_r6) = s4_r3_build_midbatch_image(520, seal, true);
  let (r2, r3, r6) = (locs_r6[1], locs_r6[2], locs_r6[5]);
  let from = r3.offset;
  let hdr_bit = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let trl_bit = r2.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;
  let anchor_r2 = AnchorFacts {
    offset: from,
    durable_end: r2.durable_end_at_write,
    identity_prefix: Some(id_prefix(&r2.identity)),
  };

  assert_eq!(
    s4_r3_recover_with_flips(&img_r6, seal, &[], Err(from)),
    (vec![3, 4, 5, 6], r6.end(), 0)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_r6, seal, &[hdr_bit], Err(from)),
    (vec![4, 5, 6], r6.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_r6, seal, &[trl_bit], Err(from)),
    (vec![3, 4, 5, 6], r6.end(), 0)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_r6, seal, &[trl_bit, hdr_bit], Ok(anchor_r2)),
    (vec![4, 5, 6], r6.end(), 1)
  );

  let (img_eof, locs_eof) = s4_r3_build_midbatch_image(521, seal, false);
  let (r2_e, r3_e, r5_e) = (locs_eof[1], locs_eof[2], locs_eof[4]);
  let from_e = r3_e.offset;
  let hdr_e = r3_e.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let trl_e = r2_e.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;
  let anchor_r2_e = AnchorFacts {
    offset: from_e,
    durable_end: r2_e.durable_end_at_write,
    identity_prefix: Some(id_prefix(&r2_e.identity)),
  };

  assert_eq!(
    s4_r3_recover_with_flips(&img_eof, seal, &[], Err(from_e)),
    (vec![3, 4, 5], r5_e.end(), 0)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_eof, seal, &[hdr_e], Err(from_e)),
    (vec![4, 5], r5_e.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_eof, seal, &[trl_e], Err(from_e)),
    (vec![3, 4, 5], r5_e.end(), 0)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img_eof, seal, &[trl_e, hdr_e], Ok(anchor_r2_e)),
    (vec![4, 5], r5_e.end(), 1)
  );

  s4_r3_check_unverified_prior_rejects_stale_orphan(seal);
}

/// Verifies `SLSF` sync-fence power-loss prefix safety (re-appearing stale `SLSF` at `r2.end()`
/// when unsynced `r3` is lost while `r4` persisted), MAC/CRC forgery rejection, false `SLCS`
/// before `SLSF` at EOF, and clean zero-bloat overwrite by the next appended record.
fn s4_r3_check_sync_fence_safety_and_forgery(seal: [u8; SEAL_BYTES]) {
  // 1. Power loss losing unsynced r3 (restoring prior SLSF at r2.end()) while r4 reaches media.
  let (mut log, _) = s4_sealed_sim(530, seal);
  let r1 = append_buffered(&mut log, 1, &payload(1, 1_024), 512);
  let r2 = append_buffered(&mut log, 2, &payload(2, 1_024), 512);
  assert_eq!(log.sync().unwrap(), r2.end());
  let mut snap_after_sync = vec![0u8; usize::try_from(log.file().len().unwrap()).unwrap()];
  log.file().read_exact_at(&mut snap_after_sync, 0).unwrap();
  assert_eq!(
    snap_after_sync.len(),
    usize::try_from(r2.end()).unwrap() + SYNC_FENCE_BYTES
  );
  let r3 = append_buffered(&mut log, 3, &payload(3, 1_024), 512);
  assert_eq!(
    r3.offset,
    r2.end(),
    "next record must overwrite SLSF in place"
  );
  let r4 = append_buffered(&mut log, 4, &payload(4, 1_024), 512);
  let mut img = vec![0u8; usize::try_from(r4.end()).unwrap()];
  log.file().read_exact_at(&mut img, 0).unwrap();
  let r2_end = usize::try_from(r2.end()).unwrap();
  img[r2_end..r2_end + SYNC_FENCE_BYTES].copy_from_slice(&snap_after_sync[r2_end..]);
  let got = s4_r3_recover_with_flips(&img, seal, &[], Err(0));
  assert_eq!(got, (vec![1, 2], r2.end(), 0));
  let _ = r1;

  // 2. Single-bit tamper anywhere in SLSF (magic, format, durable_end, prev_id, MAC, CRC) rejects.
  let fence = encode_sync_fence(r2.end(), id_prefix(&r2.identity), &seal);
  assert!(decode_sync_fence(&fence, r2.end(), &seal).is_some());
  assert!(decode_sync_fence(&fence, r2.end() + 1, &seal).is_none());
  for byte_idx in [0, 4, 6, 8, 16, 24, 39, 40, 44, 47] {
    let mut bad = fence;
    bad[byte_idx] ^= 0x01;
    assert!(
      decode_sync_fence(&bad, r2.end(), &seal).is_none(),
      "flip at SLSF byte {byte_idx} must fail verification"
    );
  }
}

/// Verifies that a false `SLCS` magic sequence inside `r5`'s tail (< HEADER_BYTES before `SLSF`
/// at EOF) never prevents `probe_chunk` from reaching `SLSF` during resync.
fn s4_r3_check_false_magic_before_eof_sync_fence(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(531, seal);
  let _r1 = append(&mut log, 1, &payload(1, 2_000), 1_024);
  let _r2 = append_buffered(&mut log, 2, &payload(2, 2_000), 1_024);
  let r3 = append_buffered(&mut log, 3, &payload(3, 2_000), 1_024);
  let _r4 = append_buffered(&mut log, 4, &payload(4, 2_000), 1_024);
  let mut r5_body = payload(5, 2_000);
  let tail_at = r5_body.len() - 12;
  r5_body[tail_at..tail_at + MAGIC.len()].copy_from_slice(&MAGIC);
  let r5 = append_buffered(&mut log, 5, &r5_body, 1_024);
  assert_eq!(log.sync().unwrap(), r5.end());
  let sim = log.into_file();
  let mut img = vec![0u8; usize::try_from(sim.len().unwrap()).unwrap()];
  sim.read_exact_at(&mut img, 0).unwrap();
  let hdr_bit = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  assert_eq!(
    s4_r3_recover_with_flips(&img, seal, &[hdr_bit], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );
}

/// S4 R3 regression (P3 / P4 — `tail_batch_media_fault` + `SLSF` sync fence): Do: sync `r1`,
/// buffer `r2..r5` + `sync()` (writing the 48-byte `SLSF` marker at `r5.end()` with zero extra
/// `sync_data`), then flip 1 bit in `r3`'s payload (`Verify::Damaged`), `r3`'s header
/// (`Verify::Broken`), or `r5`'s payload (damaged tail immediately before `SLSF`), and test
/// `SLSF` power-loss prefix safety, forgery rejection, and false-magic-before-EOF scanning.
/// Expect: both `r3` faults recover `[1, 2, 4, 5]` with `end == r5.end()` and `skipped == 1`,
/// damaged `r5` preserves `end == r5.end()`, stale `SLSF` never admits unsynced `r4`, and any
/// tampered `SLSF` is rejected.
#[test]
fn s4_r3_tail_batch_media_faults_and_sync_fence_properties() {
  let seal = [0x49u8; SEAL_BYTES];
  let (img, locs) = s4_r3_build_midbatch_image(529, seal, false);
  let (r3, r5) = (locs[2], locs[4]);
  let payload_bit = r3.end() - 200;
  let hdr_bit = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let r5_payload_bit = r5.end() - 200;

  assert_eq!(
    s4_r3_recover_with_flips(&img, seal, &[payload_bit], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img, seal, &[hdr_bit], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&img, seal, &[r5_payload_bit], Err(0)),
    (vec![1, 2, 3, 4], r5.end(), 1)
  );

  s4_r3_check_sync_fence_safety_and_forgery(seal);
  s4_r3_check_false_magic_before_eof_sync_fence(seal);
}

/// Reads the full backing image of `log` into memory.
fn s4_r4_image_of(log: ChangesetLog<SimFile>) -> Vec<u8> {
  let sim = log.into_file();
  let mut image = vec![0u8; usize::try_from(sim.len().unwrap()).unwrap()];
  sim.read_exact_at(&mut image, 0).unwrap();
  image
}

/// Verifies that `scan_post_gap_proof` rejects an unbound stale `SLSF` fence and continues
/// scanning past it to reach a real proving synchronous record later in the file.
fn s4_r4_check_scan_past_unbound_fence(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(542, seal);
  let _r1 = append(&mut log, 1, &payload(1, 2_000), 1_024);
  let r2 = append_buffered(&mut log, 2, &payload(2, 4_000), 1_024);
  let _r3 = append(&mut log, 3, &payload(3, 2_000), 1_024);
  let mut image = s4_r4_image_of(log);
  // Corrupt r2's header and plant an authenticated-at-offset-mid unbound SLSF inside r2's body.
  let hdr_bit = usize::try_from(r2.offset).unwrap() + HEADER_BYTES / 2;
  image[hdr_bit] ^= 0x01;
  let mid = r2.offset + 2_000;
  let stale = encode_sync_fence(mid, [0xAA; PREV_ID_BYTES], &seal);
  let mid_idx = usize::try_from(mid).unwrap();
  image[mid_idx..mid_idx + SYNC_FENCE_BYTES].copy_from_slice(&stale);
  let got = s4_r3_recover_with_flips(&image, seal, &[], Err(0));
  assert_eq!(got.0, vec![1, 3]);
  assert_eq!(got.2, 1);
}

/// S4 R4 regression (P2 / P4 — `stale_fence_hole` + bound tail-loss accounting): Do: sync `r1`,
/// buffer `r2..r4` (3 KiB) + `r5` (40 KiB) + `sync()` (writing `SLSF` at `F = r5.end()`), flip 1
/// bit in `r5`'s header, recover in Session 2, append unsynced `rA` (seq 10, 5 KiB) and `rB`
/// (seq 11, 1 KiB) ending before `F`, and simulate power loss losing `rA` (both restored to old
/// bytes and zeroed) while `rB` persists. Also verify `recover_sealed_from_anchor(r4.end())`, a
/// stale-fence non-miscount check after `rA` advances past `r5.offset`, and scanning past an
/// unbound fence to a later proving record.
/// Expect: Session 2 recovers `[1, 2, 3, 4]` at `r5.offset` with `skipped == 1` (P4); Session 3
/// rejects the unbound stale `SLSF` at `F` across all three variants (never returning `11` without
/// `10`, P2); after valid `rA` + broken unsynced `rB`, stale `SLSF(F)` yields `skipped == 0`; and
/// scanning past an unbound fence still finds a genuine later synchronous record.
#[test]
fn s4_r4_stale_fence_never_proves_unsynced_hole_and_counts_tail_loss() {
  let seal = [0x5Au8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(540, seal);
  let _r1 = append(&mut log, 1, &payload(1, 3_000), 1_024);
  let _r2 = append_buffered(&mut log, 2, &payload(2, 3_000), 1_024);
  let _r3 = append_buffered(&mut log, 3, &payload(3, 3_000), 1_024);
  let r4 = append_buffered(&mut log, 4, &payload(4, 3_000), 1_024);
  let r5 = append_buffered(&mut log, 5, &payload(5, 40_000), 1_024);
  let fence_at = log.sync().unwrap();
  assert_eq!(fence_at, r5.end());

  let mut faulted = s4_r4_image_of(log);
  let r5_hdr_bit = usize::try_from(r5.offset).unwrap() + HEADER_BYTES / 2;
  faulted[r5_hdr_bit] ^= 0x01;

  // Session 2: header-broken r5 directly before bound SLSF(F) must report skipped == 1 (P4).
  let sim2 = file(541);
  sim2.write_all_at(&faulted, 0).unwrap();
  sim2.sync_data().unwrap();
  let mut seqs2 = Vec::new();
  let mut log2 = ChangesetLog::recover_sealed(sim2, 0, seal, |_, loc| {
    seqs2.push(loc.header.sequence);
  })
  .unwrap();
  assert_eq!(
    (seqs2, log2.end(), log2.skipped()),
    (vec![1, 2, 3, 4], r5.offset, 1)
  );

  let ra = append_buffered(&mut log2, 10, &payload(10, 5_000), 1_024);
  let rb = append_buffered(&mut log2, 11, &payload(11, 1_000), 1_024);
  assert!(rb.end() < fence_at);
  let image2 = s4_r4_image_of(log2);

  let (ra_from, ra_to) = (
    usize::try_from(ra.offset).unwrap(),
    usize::try_from(ra.end()).unwrap(),
  );
  let mut restored = image2.clone();
  restored[ra_from..ra_to].copy_from_slice(&faulted[ra_from..ra_to]);
  assert_eq!(
    s4_r3_recover_with_flips(&restored, seal, &[], Err(0)),
    (vec![1, 2, 3, 4], r5.offset, 0)
  );

  let mut zeroed = image2.clone();
  zeroed[ra_from..ra_to].fill(0);
  assert_eq!(
    s4_r3_recover_with_flips(&zeroed, seal, &[], Err(0)),
    (vec![1, 2, 3, 4], r5.offset, 0)
  );

  let anchor = AnchorFacts {
    offset: r4.end(),
    durable_end: r4.durable_end_at_write,
    identity_prefix: Some(id_prefix(&r4.identity)),
  };
  assert_eq!(
    s4_r3_recover_with_flips(&restored, seal, &[], Ok(anchor)),
    (Vec::new(), r5.offset, 0)
  );

  // Valid rA followed by broken unsynced rB must NOT miscount stale SLSF(F) as a skipped record.
  let rb_hdr_bit = rb.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  assert_eq!(
    s4_r3_recover_with_flips(&image2, seal, &[rb_hdr_bit], Err(0)),
    (vec![1, 2, 3, 4, 10], ra.end(), 0)
  );

  s4_r4_check_scan_past_unbound_fence(seal);
}

/// S4 R4 regression (P2 — `prove_midbatch_continuation` strict fence binding): Do: leave a stale
/// `SLSF` fence at `F` after a header-broken synced record, write an unsynced `(r3_old, r4_orphan)`
/// pair before `F`, drop `r3_old`, replace it with synchronous `r3_new` ending exactly at
/// `r4_orphan.offset`, flip 1 bit in `r3_new`'s trailer so `recover_sealed` from `r3_new.end()`
/// enters `prove_midbatch_continuation`.
/// Expect: `prove_midbatch_continuation` rejects the unbound stale `SLSF` at `F` and refuses
/// `r4_orphan`, returning `([], r3_new.end(), 0)`.
#[test]
fn s4_r4_midbatch_proof_rejects_unbound_stale_fence_past_cut() {
  let seal = [0x5Bu8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(543, seal);
  let _r1 = append(&mut log, 1, &payload(1, 512), 256);
  let r2 = append(&mut log, 2, &payload(2, 512), 256);
  let r3_big = append_buffered(&mut log, 3, &payload(3, 20_000), 1_024);
  let fence_at = log.sync().unwrap();
  assert_eq!(fence_at, r3_big.end());

  let mut faulted = s4_r4_image_of(log);
  let r3_hdr_bit = usize::try_from(r3_big.offset).unwrap() + HEADER_BYTES / 2;
  faulted[r3_hdr_bit] ^= 0x01;

  // Session 2: recover at r2.end() (stale SLSF stays at F), append unsynced r3_old + r4_orphan.
  let sim2 = file(544);
  sim2.write_all_at(&faulted, 0).unwrap();
  sim2.sync_data().unwrap();
  let (mut log2, _) = s4_recover_sealed(sim2, seal);
  assert_eq!(log2.end(), r2.end());
  let r3_old = append_buffered(&mut log2, 3, &payload(30, 1_024), 512);
  let r4_orphan = append_buffered(&mut log2, 4, &payload(40, 1_024), 512);
  assert!(r4_orphan.end() < fence_at);
  let mut img2 = s4_r4_image_of(log2);
  let (o3_from, o3_to) = (
    usize::try_from(r3_old.offset).unwrap(),
    usize::try_from(r3_old.end()).unwrap(),
  );
  img2[o3_from..o3_to].fill(0x55);

  // Session 3: recover at r2.end(), write synchronous r3_new ending exactly at r4_orphan.offset.
  let sim3 = file(545);
  sim3.write_all_at(&img2, 0).unwrap();
  sim3.sync_data().unwrap();
  let (mut log3, _) = s4_recover_sealed(sim3, seal);
  assert_eq!(log3.end(), r2.end());
  let r3_new = append(&mut log3, 3, &payload(99, 1_024), 512);
  assert_eq!(r3_new.end(), r4_orphan.offset);
  let img3 = s4_r4_image_of(log3);

  let trl_bit = r3_new.end() - u64::try_from(TRAILER_BYTES).unwrap() + 40;
  assert_eq!(
    s4_r3_recover_with_flips(&img3, seal, &[trl_bit], Err(r3_new.end())),
    (Vec::new(), r3_new.end(), 0)
  );
}

/// S4 R4 regression (P3 / P4 — `sync_commit_closes_batch`): Do: land `r1` synchronously, buffer
/// `r2..=r4`, then close the batch with synchronous `r5` (`commit()`), asserting zero extra sync
/// barriers (`sync_barriers == 2`). Flip 1 bit in `r3`'s payload, `r3`'s header, `r5`'s payload,
/// and `r5`'s header, and verify a subsequent append overwrites the fence at `r5.end()`.
/// Expect: both `r3` faults recover `[1, 2, 4, 5]` at `r5.end()` with `skipped == 1`; both `r5`
/// faults report `skipped == 1` (`r5` payload keeps `end == r5.end()`, `r5` header stops at
/// `r5.offset`); and `r6` starts cleanly at `r5.end()`.
#[test]
fn s4_r4_sync_commit_closing_buffered_batch_survives_media_fault() {
  let seal = [0x5Cu8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(546, seal);
  let _r1 = append(&mut log, 1, &payload(1, 3_000), 1_024);
  let _r2 = append_buffered(&mut log, 2, &payload(2, 3_000), 1_024);
  let r3 = append_buffered(&mut log, 3, &payload(3, 3_000), 1_024);
  let _r4 = append_buffered(&mut log, 4, &payload(4, 3_000), 1_024);
  let r5 = append(&mut log, 5, &payload(5, 3_000), 1_024);
  assert_eq!(log.sync_barriers(), 2);
  assert_eq!(log.durable_end(), r5.end());

  let image = s4_r4_image_of(log);
  let r3_pay = r3.offset + r3.len / 2;
  let r3_hdr = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let r5_pay = r5.offset + r5.len / 2;
  let r5_hdr = r5.offset + u64::try_from(HEADER_BYTES / 2).unwrap();

  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[], Err(0)),
    (vec![1, 2, 3, 4, 5], r5.end(), 0)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_pay], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_hdr], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r5_pay], Err(0)),
    (vec![1, 2, 3, 4], r5.end(), 1)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r5_hdr], Err(0)),
    (vec![1, 2, 3, 4], r5.offset, 1)
  );

  // Appending r6 after reopen starts cleanly at r5.end() (overwriting the fence in place).
  let sim = file(547);
  sim.write_all_at(&image, 0).unwrap();
  sim.sync_data().unwrap();
  let (mut reopened, _) = s4_recover_sealed(sim, seal);
  let r6 = append(&mut reopened, 6, &payload(6, 1_024), 512);
  assert_eq!(r6.offset, r5.end());
}

/// Builds the Session-1 image for `stale_record_hole` (`r1` sync, `r2..r4` buffered, `r5` 80 KiB
/// buffered > `VERIFY_PIECE` to exercise multi-chunk zeroing, `sync()` -> `F1`, optional `r6`/`r7`
/// buffered with `durable_end_at_write == F1`).
fn s4_r5_build_stale_record_session(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  with_post_sync: bool,
) -> (Vec<u8>, Vec<Located>, u64) {
  let (mut log, _) = s4_sealed_sim(seed, seal);
  let mut locs = vec![append(&mut log, 1, &payload(1, 3_000), 1_024)];
  for seq in 2u8..=4 {
    locs.push(append_buffered(
      &mut log,
      u64::from(seq),
      &payload(seq, 3_000),
      1_024,
    ));
  }
  locs.push(append_buffered(&mut log, 5, &payload(5, 80_000), 4_096));
  let f1 = log.sync().unwrap();
  if with_post_sync {
    locs.push(append_buffered(&mut log, 6, &payload(6, 3_000), 1_024));
    locs.push(append_buffered(&mut log, 7, &payload(7, 3_000), 1_024));
  }
  (s4_r4_image_of(log), locs, f1)
}

/// Runs Session 2 + power-loss reorder + Session 3 (full and anchor-seeded) over `faulted` for one
/// `stale_record_hole` variant, asserting durable stale-tail clearing (`sync_barriers == 1`),
/// exact `skipped == 1` durable-loss accounting, and zero hole (`[1, 2, 3, 4]`, anchor `[]`).
fn s4_r5_assert_stale_record_variant(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  faulted: &[u8],
  locs: &[Located],
  f1: u64,
) {
  let (r4, r5) = (locs[3], locs[4]);
  let sim2 = file(seed);
  sim2.write_all_at(faulted, 0).unwrap();
  sim2.sync_data().unwrap();
  let mut seqs2 = Vec::new();
  let mut log2 = ChangesetLog::recover_sealed(sim2, 0, seal, |_, loc| {
    seqs2.push(loc.header.sequence);
  })
  .unwrap();
  assert_eq!(
    (seqs2, log2.end(), log2.skipped(), log2.sync_barriers()),
    (vec![1, 2, 3, 4], r5.offset, 1, 0)
  );

  let ra = append_buffered(&mut log2, 10, &payload(10, 5_000), 1_024);
  assert_eq!(log2.sync_barriers(), 1);
  let rb = append_buffered(&mut log2, 11, &payload(11, 1_000), 1_024);
  assert_eq!(log2.sync_barriers(), 1);
  assert!(rb.end() < f1);
  let image2 = s4_r4_image_of(log2);

  let mut lost = image2.clone();
  let (from, to) = (
    usize::try_from(ra.offset).unwrap(),
    usize::try_from(ra.end()).unwrap(),
  );
  lost[from..to].copy_from_slice(&faulted[from..to]);
  assert_eq!(
    s4_r3_recover_with_flips(&lost, seal, &[], Err(0)),
    (vec![1, 2, 3, 4], r5.offset, 0)
  );

  let anchor = AnchorFacts {
    offset: r4.end(),
    durable_end: r4.durable_end_at_write,
    identity_prefix: Some(id_prefix(&r4.identity)),
  };
  assert_eq!(
    s4_r3_recover_with_flips(&lost, seal, &[], Ok(anchor)),
    (Vec::new(), r5.offset, 0)
  );
}

/// S4 R5 regression (P2 / P4 — `stale_record_hole` + proven-durable loss accounting): Do: run
/// Variant A (header flips in `r5` and `r6`, leaving stale `r7` with `durable_end_at_write == F1`),
/// Variant B (header flip in `r5` + `r6` lost leaving `SLSF(F1)` and `r7`), and a direct `sync()`
/// call before `begin()` on a stale-tail log.
/// Expect: Variant A Session 2 counts `skipped == 1` (`proven_durable_end > gap_at`, P4); first
/// append or `sync()` durably clears the multi-chunk stale tail once (`sync_barriers == 1`),
/// leaving subsequent appends and retries at zero extra barriers; and Session 3 (both full and
/// `recover_sealed_from_anchor`) recovers `[1, 2, 3, 4]` / `[]` with zero hole.
#[test]
fn s4_r5_stale_record_past_cut_is_cleared_and_counts_proven_loss() {
  let seal = [0x5Du8; SEAL_BYTES];
  let (image1, locs, f1) = s4_r5_build_stale_record_session(550, seal, true);
  let (image_sync, _, f1_sync) = s4_r5_build_stale_record_session(550, seal, false);
  assert_eq!(f1, f1_sync);
  let (r5, r6) = (locs[4], locs[5]);

  let mut faulted_a = image1.clone();
  for rec in [r5, r6] {
    let bit = usize::try_from(rec.offset).unwrap() + HEADER_BYTES / 2;
    faulted_a[bit] ^= 0x01;
  }
  s4_r5_assert_stale_record_variant(551, seal, &faulted_a, &locs, f1);

  let mut faulted_b = image1;
  let r5_bit = usize::try_from(r5.offset).unwrap() + HEADER_BYTES / 2;
  faulted_b[r5_bit] ^= 0x01;
  let (r6_from, r6_to) = (
    usize::try_from(r6.offset).unwrap(),
    usize::try_from(r6.end()).unwrap(),
  );
  for (at, slot) in faulted_b.iter_mut().enumerate().take(r6_to).skip(r6_from) {
    *slot = image_sync.get(at).copied().unwrap_or(0);
  }
  s4_r5_assert_stale_record_variant(552, seal, &faulted_b, &locs, f1);

  // Calling `sync()` before `begin()` clears the stale tail once and is idempotent thereafter.
  let sim_sync = file(553);
  sim_sync.write_all_at(&faulted_a, 0).unwrap();
  sim_sync.sync_data().unwrap();
  let (mut log_sync, _) = s4_recover_sealed(sim_sync, seal);
  assert_eq!((log_sync.end(), log_sync.sync_barriers()), (r5.offset, 0));
  assert_eq!(log_sync.sync().unwrap(), r5.offset);
  assert_eq!(log_sync.sync_barriers(), 1);
  assert_eq!(log_sync.sync().unwrap(), r5.offset);
  assert_eq!(log_sync.sync_barriers(), 1);
  let _r10 = append_buffered(&mut log_sync, 10, &payload(10, 1_024), 512);
  assert_eq!(log_sync.sync_barriers(), 1);
}

/// Asserts that a cleanly reopened `ChangesetLog` ending at a bound `SLSF` fence executes zero
/// extra `sync_data` barriers on `sync()` and `begin()`, and exactly one barrier on batch `sync()`.
fn s4_r5_assert_clean_reopen_zero_extra_sync(mut log: ChangesetLog<SimFile>, expected_end: u64) {
  assert_eq!((log.end(), log.sync_barriers()), (expected_end, 0));
  assert_eq!(log.sync().unwrap(), expected_end);
  assert_eq!(log.sync_barriers(), 0);
  let r6 = append_buffered(&mut log, 6, &payload(6, 1_024), 512);
  assert_eq!(r6.offset, expected_end);
  assert_eq!(log.sync_barriers(), 0);
  assert_eq!(log.sync().unwrap(), r6.end());
  assert_eq!(log.sync_barriers(), 1);
}

/// S4 R5 regression (P2 performance invariant): Do: sync `r1` + buffer `r2..=r5` + `sync()`
/// (leaving the 48-byte bound `SLSF` fence at EOF), then reopen via `recover_sealed(0)`,
/// `recover_sealed(F)`, and `recover_sealed_from_anchor(r5)`, plus a control whose 48-byte tail
/// has a corrupted fence byte.
/// Expect: every clean reopen executes 0 `sync_data` barriers on open, `sync()`, and `begin()`,
/// whereas a corrupted 48-byte tail triggers durable clearing (`sync_barriers == 1`).
#[test]
fn s4_r5_clean_reopen_after_sync_fence_uses_zero_extra_sync_barriers() {
  let seal = [0x5Eu8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(554, seal);
  let _r1 = append(&mut log, 1, &payload(1, 2_000), 1_024);
  for seq in 2u8..=4 {
    let _ = append_buffered(&mut log, u64::from(seq), &payload(seq, 2_000), 1_024);
  }
  let r5 = append_buffered(&mut log, 5, &payload(5, 2_000), 1_024);
  let f = log.sync().unwrap();
  assert_eq!(f, r5.end());
  let image = s4_r4_image_of(log);
  assert_eq!(
    u64::try_from(image.len()).unwrap(),
    f + u64::try_from(SYNC_FENCE_BYTES).unwrap()
  );

  let load = |seed: u64, bytes: &[u8]| {
    let sim = file(seed);
    sim.write_all_at(bytes, 0).unwrap();
    sim.sync_data().unwrap();
    sim
  };

  let (from_zero, _) = s4_recover_sealed(load(555, &image), seal);
  s4_r5_assert_clean_reopen_zero_extra_sync(from_zero, f);

  let from_end = ChangesetLog::recover_sealed(load(556, &image), f, seal, |_, _| {}).unwrap();
  s4_r5_assert_clean_reopen_zero_extra_sync(from_end, f);

  let anchor = AnchorFacts {
    offset: r5.end(),
    durable_end: r5.durable_end_at_write,
    identity_prefix: Some(id_prefix(&r5.identity)),
  };
  let from_anchor =
    ChangesetLog::recover_sealed_from_anchor(load(557, &image), anchor, seal, |_, _| {}).unwrap();
  s4_r5_assert_clean_reopen_zero_extra_sync(from_anchor, f);

  // Control: corrupting 1 byte in the trailing 48 bytes turns it into a stale tail cleared on begin.
  let mut corrupt_fence = image;
  let last = corrupt_fence.len() - 1;
  corrupt_fence[last] ^= 0x01;
  let (mut dirty, _) = s4_recover_sealed(load(558, &corrupt_fence), seal);
  assert_eq!(dirty.sync_barriers(), 0);
  let _r6 = append_buffered(&mut dirty, 6, &payload(6, 1_024), 512);
  assert_eq!(dirty.sync_barriers(), 1);
}

/// Verifies transient `ToggleSyncFailFile` errors during `clear_stale_tail()` refuse `sync()` and
/// `begin()` without mutating state or counting barriers, then retry cleanly once the error clears.
fn s4_r5_assert_toggle_clear_retry(seal: [u8; SEAL_BYTES], image: &[u8], r5_offset: u64) {
  let sim_a = file(560);
  sim_a.write_all_at(image, 0).unwrap();
  sim_a.sync_data().unwrap();
  let toggle = ToggleSyncFailFile {
    inner: sim_a,
    fail_next_sync: core::cell::Cell::new(true),
  };
  let mut log_a = ChangesetLog::recover_sealed(toggle, 0, seal, |_, _| {}).unwrap();
  assert!(matches!(log_a.sync(), Err(LogError::Disk(_))));
  assert_eq!(log_a.sync_barriers(), 0);
  log_a.file().fail_next_sync.set(true);
  assert!(matches!(log_a.begin(header(10, 1)), Err(LogError::Disk(_))));
  assert!(!log_a.is_open());
  assert_eq!(log_a.sync_barriers(), 0);
  let ra = {
    let mut rec = log_a.begin(header(10, 1)).unwrap();
    rec.section(SectionKind::Payload, 1_024).unwrap();
    rec.piece(&payload(10, 1_024)).unwrap();
    rec.commit_buffered().unwrap()
  };
  assert_eq!((ra.offset, log_a.sync_barriers()), (r5_offset, 1));
}

/// Verifies native `SimFile` `Fault::SyncError` during `clear_stale_tail()` refuses `begin()`
/// cleanly, re-zeroes and persists on retry, and leaves stale records erased across `Crash::LoseAll`.
fn s4_r5_assert_simfile_clear_retry(seal: [u8; SEAL_BYTES], image: &[u8], r5_offset: u64) {
  let sim_b = file(561);
  sim_b.write_all_at(image, 0).unwrap();
  sim_b.sync_data().unwrap();
  let (mut log_b, _) = s4_recover_sealed(sim_b, seal);
  log_b.file().inject(Fault::SyncError).unwrap();
  assert!(matches!(log_b.begin(header(10, 1)), Err(LogError::Disk(_))));
  assert!(!log_b.is_open());
  assert_eq!(log_b.sync_barriers(), 0);
  let _ra = append_buffered(&mut log_b, 10, &payload(10, 5_000), 1_024);
  let _rb = append_buffered(&mut log_b, 11, &payload(11, 1_000), 1_024);
  assert_eq!(log_b.sync_barriers(), 1);
  let crashed = log_b.into_file();
  crashed.crash(Crash::LoseAll).unwrap();
  let (rec, found) = s4_recover_sealed(crashed, seal);
  let seqs: Vec<u64> = found.iter().map(|loc| loc.header.sequence).collect();
  assert_eq!(
    (seqs, rec.end(), rec.skipped()),
    (vec![1, 2, 3, 4], r5_offset, 0)
  );
}

/// S4 R5 regression (P2 `safe-to-rerun` on `SyncError` during stale-tail clearing): Do: reopen a
/// log with a stale post-cut record (`r7`), inject `SyncError` (both via `ToggleSyncFailFile` and
/// native `SimFile` `Fault::SyncError`) before the first `begin()` and `sync()`, then retry after
/// the error clears and crash with `Crash::LoseAll`.
/// Expect: every failed clear refuses cleanly (`Err(LogError::Disk(_))`, `!is_open()`,
/// `sync_barriers == 0`) without writing a record header; the retry re-zeroes and syncs
/// (`sync_barriers == 1`), admits the new records, and leaves `[end, old_len)` durably cleared
/// across `Crash::LoseAll` so stale `r7` cannot resurrect or prove a hole.
#[test]
fn s4_r5_stale_tail_clear_refuses_and_retries_cleanly_on_sync_error() {
  let seal = [0x5Fu8; SEAL_BYTES];
  let (mut image, locs, _) = s4_r5_build_stale_record_session(559, seal, true);
  let (r5, r6) = (locs[4], locs[5]);
  for rec in [r5, r6] {
    let bit = usize::try_from(rec.offset).unwrap() + HEADER_BYTES / 2;
    image[bit] ^= 0x01;
  }
  s4_r5_assert_toggle_clear_retry(seal, &image, r5.offset);
  s4_r5_assert_simfile_clear_retry(seal, &image, r5.offset);
}

/// S4 R5 regression (P3 — `tail_double_fault_drop`): Do: build a tail synced buffered batch
/// `r2..=r5` closed by `sync()`, a synchronous-close batch (`r2..=r4` buffered + `r5` `commit()`),
/// and a 5-record batch `r2..=r6` closed by `sync()`; inject double media faults hitting both an
/// interior record (`r3`) and the final record (`r5`/`r6`).
/// Expect: every double fault preserves all intact synced siblings (`[1, 2, 4]` or `[1, 2, 4, 5]`)
/// and reports `skipped == 2`.
#[test]
fn s4_r5_tail_batch_double_fault_recovers_intact_synced_records() {
  let seal = [0x60u8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(562, seal);
  let _r1 = append(&mut log, 1, &payload(1, 3_000), 1_024);
  let _r2 = append_buffered(&mut log, 2, &payload(2, 3_000), 1_024);
  let r3 = append_buffered(&mut log, 3, &payload(3, 3_000), 1_024);
  let r4 = append_buffered(&mut log, 4, &payload(4, 3_000), 1_024);
  let r5 = append_buffered(&mut log, 5, &payload(5, 3_000), 1_024);
  assert_eq!(log.sync().unwrap(), r5.end());
  let image = s4_r4_image_of(log);

  let r3_hdr = r3.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let r3_pay = r3.offset + r3.len / 2;
  let r5_hdr = r5.offset + u64::try_from(HEADER_BYTES / 2).unwrap();
  let r5_pay = r5.offset + r5.len / 2;

  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_hdr, r5_hdr], Err(0)),
    (vec![1, 2, 4], r4.end(), 2)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_pay, r5_hdr], Err(0)),
    (vec![1, 2, 4], r4.end(), 2)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_hdr, r5_pay], Err(0)),
    (vec![1, 2, 4], r5.end(), 2)
  );
  assert_eq!(
    s4_r3_recover_with_flips(&image, seal, &[r3_hdr], Err(0)),
    (vec![1, 2, 4, 5], r5.end(), 1)
  );

  // Synchronous-close tail batch (`r5` via `commit()`).
  let (mut log_sc, _) = s4_sealed_sim(563, seal);
  let _ = append(&mut log_sc, 1, &payload(1, 3_000), 1_024);
  let _ = append_buffered(&mut log_sc, 2, &payload(2, 3_000), 1_024);
  let r3_sc = append_buffered(&mut log_sc, 3, &payload(3, 3_000), 1_024);
  let r4_sc = append_buffered(&mut log_sc, 4, &payload(4, 3_000), 1_024);
  let r5_sc = append(&mut log_sc, 5, &payload(5, 3_000), 1_024);
  let img_sc = s4_r4_image_of(log_sc);
  assert_eq!(
    s4_r3_recover_with_flips(
      &img_sc,
      seal,
      &[
        r3_sc.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
        r5_sc.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
      ],
      Err(0),
    ),
    (vec![1, 2, 4], r4_sc.end(), 2)
  );

  // Multiple intact records (`r4`, `r5`) between damaged `r3` and damaged final `r6`.
  let (mut log_m, _) = s4_sealed_sim(564, seal);
  let _ = append(&mut log_m, 1, &payload(1, 2_000), 1_024);
  let _ = append_buffered(&mut log_m, 2, &payload(2, 2_000), 1_024);
  let r3_m = append_buffered(&mut log_m, 3, &payload(3, 2_000), 1_024);
  let _ = append_buffered(&mut log_m, 4, &payload(4, 2_000), 1_024);
  let r5_m = append_buffered(&mut log_m, 5, &payload(5, 2_000), 1_024);
  let r6_m = append_buffered(&mut log_m, 6, &payload(6, 2_000), 1_024);
  assert_eq!(log_m.sync().unwrap(), r6_m.end());
  let img_m = s4_r4_image_of(log_m);
  assert_eq!(
    s4_r3_recover_with_flips(
      &img_m,
      seal,
      &[
        r3_m.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
        r6_m.offset + u64::try_from(HEADER_BYTES / 2).unwrap(),
      ],
      Err(0),
    ),
    (vec![1, 2, 4, 5], r5_m.end(), 2)
  );
}

/// Loads `bytes` durably into a fresh `SimFile` with `seed`.
fn s4_r6_load_image(seed: u64, bytes: &[u8]) -> SimFile {
  let sim = file(seed);
  sim.write_all_at(bytes, 0).unwrap();
  sim.sync_data().unwrap();
  sim
}

/// Asserts that reopening `image` at `from` classifies as clean (`0` barriers on idle `sync()` and
/// `begin()`/`commit_buffered()`, `1` barrier on batch `sync()`), returning `(new_end, new_image)`.
fn s4_r6_assert_clean_reopen_and_append(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  image: &[u8],
  from: u64,
  expected_end: u64,
  next_seq: u64,
) -> (u64, Vec<u8>) {
  let mut log =
    ChangesetLog::recover_sealed(s4_r6_load_image(seed, image), from, seal, |_, _| {}).unwrap();
  assert_eq!((log.end(), log.sync_barriers()), (expected_end, 0));
  assert_eq!(log.sync().unwrap(), expected_end);
  assert_eq!(log.sync_barriers(), 0);
  assert_eq!(log.sync().unwrap(), expected_end);
  assert_eq!(log.sync_barriers(), 0);
  let next = append_buffered(
    &mut log,
    next_seq,
    &payload(u8::try_from(next_seq).unwrap(), 128),
    64,
  );
  assert_eq!((next.offset, log.sync_barriers()), (expected_end, 0));
  let synced = log.sync().unwrap();
  assert_eq!((synced, log.sync_barriers()), (next.end(), 1));
  (synced, s4_r4_image_of(log))
}

/// Verifies that clearing a corrupted 48-byte EOF fence leaves an all-zero 48-byte tail that
/// reopens cleanly (`0` idle barriers, `1` batch barrier), and that a `< 48`-byte all-zero tail
/// also reopens cleanly while a single non-zero byte makes it stale.
fn s4_r6_assert_cleared_fence_and_short_zero_tails(seal: [u8; SEAL_BYTES]) {
  let (mut log, _) = s4_sealed_sim(570, seal);
  let _ = append(&mut log, 1, &payload(1, 1_024), 512);
  let r2 = append_buffered(&mut log, 2, &payload(2, 1_024), 512);
  let end = log.sync().unwrap();
  assert_eq!(end, r2.end());
  let mut corrupt_fence = s4_r4_image_of(log);
  assert_eq!(
    u64::try_from(corrupt_fence.len()).unwrap(),
    end + u64::try_from(SYNC_FENCE_BYTES).unwrap()
  );
  let last = corrupt_fence.len() - 1;
  corrupt_fence[last] ^= 0x01;

  // Session 2 clears the corrupted 48-byte fence to all zeros (1 barrier, same file length).
  let (mut cleared_log, _) = s4_recover_sealed(s4_r6_load_image(571, &corrupt_fence), seal);
  assert_eq!(cleared_log.sync().unwrap(), end);
  assert_eq!(cleared_log.sync_barriers(), 1);
  let zero_fence_image = s4_r4_image_of(cleared_log);
  assert_eq!(zero_fence_image.len(), corrupt_fence.len());
  assert!(
    zero_fence_image[usize::try_from(end).unwrap()..]
      .iter()
      .all(|b| *b == 0)
  );

  // Session 3 reopens the all-zero 48-byte tail cleanly.
  let _ = s4_r6_assert_clean_reopen_and_append(572, seal, &zero_fence_image, 0, end, 3);
  let _ = s4_r6_assert_clean_reopen_and_append(573, seal, &zero_fence_image, end, end, 3);

  // Short (< 48 B) all-zero tail is clean; flipping 1 byte inside it restores Stale.
  let mut short_zero = zero_fence_image[..usize::try_from(end).unwrap() + 16].to_vec();
  let _ = s4_r6_assert_clean_reopen_and_append(574, seal, &short_zero, 0, end, 3);
  let tail_last = short_zero.len() - 1;
  short_zero[tail_last] = 0x01;
  let (mut short_stale, _) = s4_recover_sealed(s4_r6_load_image(575, &short_zero), seal);
  assert_eq!(short_stale.sync().unwrap(), end);
  assert_eq!(short_stale.sync_barriers(), 1);
}

/// S4 R6 polish (P3 — `restale_and_partial_clear`): Do: recover a faulted stale post-cut tail and
/// clear it durably via idle `sync()`, leaving `[end, old_len)` all zero; reopen across two more
/// sessions (covering both an all-zero tail and a subsequent bound `SLSF` + all-zero suffix before
/// old EOF), plus a cleared 48-byte stale fence and a short `< 48`-byte zero tail.
/// Expect: every reopen after the finished clear pays `0` `sync_data` barriers on idle `sync()`
/// and `begin()`, and exactly `1` barrier on a buffered batch + `sync()`.
#[test]
fn s4_r6_reopen_after_cleared_stale_tail_pays_zero_extra_barriers() {
  let seal = [0x61u8; SEAL_BYTES];
  let (mut faulted, locs, _) = s4_r5_build_stale_record_session(565, seal, true);
  let (r5, r6) = (locs[4], locs[5]);
  for rec in [r5, r6] {
    let bit = usize::try_from(rec.offset).unwrap() + HEADER_BYTES / 2;
    faulted[bit] ^= 0x01;
  }

  // Session 2 clears the stale tail once (1 barrier) and leaves [r5.offset, len) all zero.
  let (mut log2, found2) = s4_recover_sealed(s4_r6_load_image(566, &faulted), seal);
  let seqs2: Vec<u64> = found2.iter().map(|loc| loc.header.sequence).collect();
  assert_eq!((seqs2, log2.end()), (vec![1, 2, 3, 4], r5.offset));
  assert_eq!(log2.sync().unwrap(), r5.offset);
  assert_eq!(log2.sync_barriers(), 1);
  let image2 = s4_r4_image_of(log2);
  assert!(
    image2[usize::try_from(r5.offset).unwrap()..]
      .iter()
      .all(|b| *b == 0)
  );

  // Session 3 (all-zero tail) and Session 4 (bound SLSF + all-zero suffix before old EOF).
  let (end3, image3) = s4_r6_assert_clean_reopen_and_append(567, seal, &image2, 0, r5.offset, 5);
  assert!(u64::try_from(image3.len()).unwrap() > end3 + u64::try_from(SYNC_FENCE_BYTES).unwrap());
  let _ = s4_r6_assert_clean_reopen_and_append(568, seal, &image2, r5.offset, r5.offset, 5);
  let _ = s4_r6_assert_clean_reopen_and_append(569, seal, &image3, 0, end3, 6);

  s4_r6_assert_cleared_fence_and_short_zero_tails(seal);
}

/// Asserts that mutating a single byte at `dirty_at` in an otherwise clean tail causes recovery to
/// classify the tail as `Stale` and durably clear `[end, len)` on the first write (`1` barrier,
/// surviving `Crash::LoseAll` with `[end, len)` zeroed).
fn s4_r6_assert_single_nonzero_tail_byte_clears_before_write(
  seed: u64,
  seal: [u8; SEAL_BYTES],
  clean_image: &[u8],
  end: u64,
  dirty_at: usize,
) {
  let mut dirty = clean_image.to_vec();
  dirty[dirty_at] ^= 0x80;
  let (mut log, _) = s4_recover_sealed(s4_r6_load_image(seed, &dirty), seal);
  assert_eq!((log.end(), log.sync_barriers()), (end, 0));
  let _ = append_buffered(&mut log, 9, &payload(9, 128), 64);
  assert_eq!(log.sync_barriers(), 1);
  let crashed = log.into_file();
  crashed.crash(Crash::LoseAll).unwrap();
  let mut after = vec![0u8; dirty.len()];
  crashed.read_exact_at(&mut after, 0).unwrap();
  assert!(
    after[usize::try_from(end).unwrap()..]
      .iter()
      .all(|b| *b == 0),
    "stale byte at {dirty_at} must be durably cleared before write"
  );
}

/// S4 R6 polish (P3 partial-clear safety): Do: construct an all-zero cleared tail exceeding
/// `VERIFY_PIECE` (> 64 KiB) and a post-append tail with bound `SLSF` + `> 64 KiB` zero suffix;
/// flip a single non-zero byte at the start, middle (across chunk boundary), final byte, and just
/// past the bound `SLSF`.
/// Expect: every single non-zero byte in `[end, len)` (outside an intact bound `SLSF` at `end`)
/// classifies as `Stale` and durably clears `[end, len)` before the first write (`sync_barriers ==
/// 1`), surviving `Crash::LoseAll` with zero stale bytes remaining.
#[test]
fn s4_r6_partially_zeroed_tail_stays_stale_and_clears_before_write() {
  let seal = [0x62u8; SEAL_BYTES];
  let (mut log, _) = s4_sealed_sim(576, seal);
  let r1 = append(&mut log, 1, &payload(1, 2_000), 1_024);
  let r2 = append_buffered(&mut log, 2, &payload(2, 80_000), 4_096);
  let _ = log.sync().unwrap();
  let mut faulted = s4_r4_image_of(log);
  let flip = usize::try_from(r2.offset).unwrap() + HEADER_BYTES / 2;
  faulted[flip] ^= 0x01;

  // Clear the > 64 KiB stale tail once.
  let (mut log2, _) = s4_recover_sealed(s4_r6_load_image(577, &faulted), seal);
  assert_eq!(log2.end(), r1.end());
  assert_eq!(log2.sync().unwrap(), r1.end());
  let zeroed_image = s4_r4_image_of(log2);
  let end = usize::try_from(r1.end()).unwrap();
  assert!(zeroed_image.len() - end > VERIFY_PIECE);

  // Single non-zero byte at tail start, past VERIFY_PIECE boundary, and at EOF - 1.
  for (offset, dirty_at) in [
    (0u64, end),
    (1, end + VERIFY_PIECE + 7),
    (2, zeroed_image.len() - 1),
  ] {
    s4_r6_assert_single_nonzero_tail_byte_clears_before_write(
      578 + offset,
      seal,
      &zeroed_image,
      r1.end(),
      dirty_at,
    );
  }

  // Bound SLSF followed by > 64 KiB zeros: any non-zero byte right after SLSF or at EOF stays Stale.
  let (end3, fence_zero_image) =
    s4_r6_assert_clean_reopen_and_append(581, seal, &zeroed_image, 0, r1.end(), 3);
  let after_fence = usize::try_from(end3).unwrap() + SYNC_FENCE_BYTES;
  assert!(fence_zero_image.len() > after_fence + VERIFY_PIECE);
  s4_r6_assert_single_nonzero_tail_byte_clears_before_write(
    582,
    seal,
    &fence_zero_image,
    end3,
    after_fence,
  );
  s4_r6_assert_single_nonzero_tail_byte_clears_before_write(
    583,
    seal,
    &fence_zero_image,
    end3,
    fence_zero_image.len() - 1,
  );
}
