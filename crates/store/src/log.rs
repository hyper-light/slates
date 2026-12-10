//! The changeset log (A-767 item 2): a repository's history, an append-only file of landed changesets, each one record.
//!
//! **Store preamble.** A [`crate::store::Store`]'s changeset log begins at offset 0 with a [`SEAL_PREAMBLE_BYTES`]-byte
//! self-describing `SLSE` preamble (`SLSE`, [`FORMAT`] as little-endian `u16`, two reserved zero bytes, the store's
//! 32-byte random per-store seal, the CRC-32C of those 40 bytes, and its bitwise complement). Because the seal is
//! stored in the log's own preamble, it detects media faults, torn or misdirected writes, and cross-store or
//! cross-offset splices (not cryptographic tampering by an adversary with read/write access to the log file). Later
//! `SLSE` formats keep this 48-byte preamble layout and trailing CRC-32C + complement placement so
//! [`decode_seal_preamble`] validates the preamble checksum before checking `P_FORMAT`: a single-bit media flip in
//! `P_FORMAT` classifies as [`SealPreamble::Damaged`] (recoverable from `rows`'s backup `S` row) while a genuine
//! future format classifies as [`SealPreamble::UnsupportedFormat`]. The preamble makes the log self-contained so the
//! derived `rows` index can be deleted and rebuilt with every committed record intact and the log byte-identical from
//! the log alone, and lets `Store::open` refuse legacy `FORMAT = 1`, prior `FORMAT = 2`, or future format versions
//! with [`LogError::UnsupportedFormat`] before creating or mutating any file.
//!
//! **A record** (all integers little-endian):
//! - a header of [`HEADER_BYTES`]: magic `SLCS`, [`FORMAT`] (`4`), the tool, a flags byte, then the repository, the
//!   changeset's sequence in it, the sequence it was judged over, the grant, the work and the time (the repository a
//!   `u128`, the rest each a `u64`), the section count (`u16`), two zero bytes, `durable_end_at_write` (`u64`: the
//!   log's durable end at the moment this record was written, proving which preceding bytes had passed `sync_data`),
//!   `prev_identity_prefix` (`[u8; 8]`: the first 8 bytes of the immediately preceding committed record's keyed BLAKE3
//!   identity, chaining contiguous records against exact-length stale orphans), and the CRC-32C of the log's 32-byte
//!   seal, the record's file offset (`u64` little-endian), and the 84 header bytes before the CRC;
//! - its sections, each a head of [`SECTION_HEAD_BYTES`] followed by the section's bytes. Each section kind uses an
//!   extended Hamming(8,4) wire tag (pairwise distance `>= 4`, distance `4` from `0x00` and `0xFF`) so any 1-, 2-, or
//!   3-bit flip in `S_KIND` fails head decoding immediately. When a section opens before its pieces stream, its head
//!   holds the kind, `SECTION_OPEN_FLAG` (`0x80`), two zero bytes, its declared length (`u64`), and the
//!   `(seal, section_head_offset)`-keyed CRC-32C of those 12 bytes. When the section closes, those 16 bytes are
//!   overwritten with the closed head: the kind, a zero flags byte, the 16-bit keyed BLAKE3 section-head tag
//!   (`S_TAG`, binding `(seal, section_head_offset, kind_byte, flags, len, crc)` so each 4-bit `S_KIND` rewrite or
//!   length, flags, offset, or CRC corruption fails head decoding with probability `1 - 2^-16` per head under the
//!   media-fault threat model with zero wire expansion before body bytes are read), the actual
//!   length as a `u64`, and the CRC-32C over the section's 9-byte `(kind, len)` label followed by its body bytes;
//! - a trailer of [`TRAILER_BYTES`]: the changeset's identity, the commit magic `SLCC`, the record's whole length
//!   (`u64`), and the CRC-32C of the trailer before it. The identity is keyed BLAKE3 (keyed by the log's 32-byte seal)
//!   over the record's file offset (`u64` little-endian), the header bytes, and, for each section in order, its kind,
//!   its length (`u64`) and its bytes: bound to both position and per-store seal, hashed as bytes are written so
//!   nothing is read back to name a record.
//!
//! **Appending.** A record is written where the log ends, a section at a time and a section's bytes in pieces of any
//! size, so an import of any size holds one piece in memory; opening a section writes its authenticated open head, and
//! closing it overwrites those 16 bytes with the closed head and payload CRC. The trailer is written last, then one
//! flush of the file (`sync_data`: `F_FULLFSYNC` on macOS, `fdatasync` on Linux, `FlushFileBuffers` on Windows), and
//! only then does the log's end move past the record: a reader of the log sees a record only once it is committed and
//! durable. A record abandoned before its commit (its writer dropped, an error) leaves bytes past the end that the next
//! append overwrites.
//!
//! **Recovery.** The log is read from a committed offset the caller trusts (the engine's checkpoint, A-767 item 3, or
//! the file's start), record by record, each verified whole against `(offset, seal)`: the header's CRC, every section's
//! CRC, the trailer's CRC and length, and the keyed BLAKE3 identity recomputed over the record. A record whose header,
//! section heads, and commit trailer all verify at `cursor` (`Verify::Damaged`) but whose payload CRC or identity fails
//! has an authenticated boundary `[cursor, next)`: it is never indexed, recovery skips directly to `next`, and `end`
//! advances to `next` so a subsequent append never overwrites intact blocks of a damaged committed tail record. At
//! `FrameContext::Cursor` (never during resync), an authenticated `(offset, seal)` header whose next section head
//! decodes as a genuinely authenticated open-section head (`SECTION_OPEN_FLAG` with valid `(seal, head_offset)` CRC),
//! whose declared remaining record cannot finish before EOF, and whose prior closed sections all pass CRC verification
//! is an interrupted uncommitted write at EOF (`Verify::UnwrittenTail`): recovery logs the offset and trailing byte
//! count and stops cleanly in O(1) reads without scanning the uncommitted tail payload and without incrementing
//! `skipped`. An all-zero section head `[0u8; SECTION_HEAD_BYTES]` (from a lost 16 B, 512 B, or 4 KiB sector or a
//! flipped kind bit) is always `Verify::Broken`, never `Verify::UnwrittenTail`. Both cursor verification and linear
//! resync share the recovery-wide `ResyncBudget` (`section_heads = (len - from) / SECTION_HEAD_BYTES + 1` and
//! `payload_bytes = 2 * (len - from)` via `PAYLOAD_BUDGET_SPANS`): cursor outcomes that advance past every byte read
//! (`Preamble`, `Valid`, `Damaged`) or halt (`UnwrittenTail`) restore the saved budget, whereas `Verify::Broken` retains
//! its spend so repeated cursor `Verify::Broken` storms remain linear. Whenever header decoding, section-head framing,
//! or commit-trailer verification fails at `cursor`, recovery never trusts an unverified `section.len` to stop early or
//! jump past siblings; it scans linearly from `cursor + 1` in `VERIFY_PIECE` chunks (overlapping by
//! `HEADER_OVERLAP`) through a monotonic `ScanWindow`, verifying framed candidates directly under the shared budget
//! and stopping fail-closed at the last verified record on `Verify::BudgetExhausted` (never skipping an unverified
//! candidate as `Verify::Damaged`). False `SLCS` occurrences inside payloads or torn EOF
//! tails fail `(offset, seal)` header CRC verification immediately in memory without touching disk or section heads,
//! so mid-file faults (including zeroed sectors and every single-bit media fault in a header, section descriptor,
//! payload, or trailer) recover healthy trailing siblings while uncommitted torn EOF tails stop cleanly at the last
//! genuine committed record. Note the single-16B-burst coverage boundary at a checkpoint boundary: a burst destroying
//! BOTH the `SLCS` header and section 0's head (`record_start + 64..80`) leaves neither an authentic header nor an
//! authentic section-0 `S_TAG` chain, so boundary verification refuses it fail-closed rather than accepting an
//! unauthenticated boundary. A record whose trailer reached the device before a crash is whole and is kept, as any
//! write that completed.

use std::fmt;

use hyper_block::DiskError;
use hyper_block::block::BlockFile;

use crate::digest::{IdentityForest, KeyedBlake3CvStack};

/// Format: the record header's magic.
const MAGIC: [u8; 4] = *b"SLCS";
/// Format: the trailer's commit magic.
const COMMIT: [u8; 4] = *b"SLCC";
/// Format: the store seal preamble's magic at offset 0 of a `Store`'s changeset log.
const SEAL_MAGIC: [u8; 4] = *b"SLSE";
/// Format: the sync-proof fence marker's magic written at `durable_end` after `sync_data` returns
/// so tail-batch media faults can prove the preceding buffered batch was synced with zero extra
/// `sync_data` barriers (S4 / A-904). Overwritten cleanly by the next record's header at
/// `durable_end`.
pub const SYNC_FENCE_MAGIC: [u8; 4] = *b"SLSF";
/// Format: this layout's number (4 = sealed + offset-bound + authenticated open-section head +
/// Hamming(8,4) `S_KIND` + `S_TAG` closed section-head tag + header-bound `SectionCrc` +
/// header-authenticated `durable_end_at_write` & `prev_identity_prefix` hash chain + `SLSF`
/// sync-proof fence marker, A-946 + A-904).
pub const FORMAT: u16 = 4;
/// Format: width in bytes of the preceding committed record's keyed BLAKE3 identity prefix stored
/// in each record header (`H_PREV_ID`).
pub const PREV_ID_BYTES: usize = 8;
/// Format: a `u16` field's width.
const U16: usize = size_of::<u16>();
/// Format: a `u32` field's width.
const U32: usize = size_of::<u32>();
/// Format: a `u64` field's width.
const U64: usize = size_of::<u64>();
/// Format: a `u128` field's width (a repository's id: its creator host, owner partition and counter, A-515).
const U128: usize = size_of::<u128>();
/// Format: an identity's width (BLAKE3).
const IDENTITY: usize = blake3::OUT_LEN;
/// Format: a per-store log seal's width (keyed BLAKE3 key size).
pub const SEAL_BYTES: usize = blake3::KEY_LEN;
/// Format: the all-zero seal used by unit tests over bare logs (records still bind to their exact
/// file offset). Restricted to tests so production callers always pass the store's real seal.
#[cfg(test)]
pub(crate) const UNSEALED: [u8; SEAL_BYTES] = [0u8; SEAL_BYTES];

/// Format: the seal preamble's format field, after its magic.
const P_FORMAT: usize = SEAL_MAGIC.len();
/// Format: the seal preamble's two reserved zero bytes, after its format.
const P_RESERVED: usize = P_FORMAT + U16;
/// Format: the seal preamble's 32-byte per-store seal, after its reserved bytes.
const P_SEAL: usize = P_RESERVED + U16;
/// Format: the seal preamble's CRC-32C, after its seal: the bytes its CRC covers.
const SEAL_PREAMBLE_COVERED: usize = P_SEAL + SEAL_BYTES;
/// Format: the seal preamble's bitwise-complement CRC guard, after its CRC.
const P_CRC_COMPLEMENT: usize = SEAL_PREAMBLE_COVERED + U32;
/// Format: the store seal preamble's width in bytes (48 bytes).
pub const SEAL_PREAMBLE_BYTES: usize = P_CRC_COMPLEMENT + U32;

/// Format: the `SLSF` sync-proof fence marker's format field, after its magic.
const F_FORMAT: usize = SYNC_FENCE_MAGIC.len();
/// Format: the `SLSF` sync-proof fence marker's two reserved zero bytes, after its format.
const F_RESERVED: usize = F_FORMAT + U16;
/// Format: the `SLSF` sync-proof fence marker's `durable_end` field (`u64` LE, equal to its file offset).
const F_DURABLE_END: usize = F_RESERVED + U16;
/// Format: the `SLSF` sync-proof fence marker's `prev_identity_prefix` (`[u8; 8]` of the last synced record).
const F_PREV_ID: usize = F_DURABLE_END + U64;
/// Format: the `SLSF` sync-proof fence marker's 128-bit keyed BLAKE3 MAC, after `F_PREV_ID`.
const F_MAC: usize = F_PREV_ID + PREV_ID_BYTES;
/// Format: width in bytes of an `SLSF` sync-proof fence marker's keyed BLAKE3 MAC (128 bits).
const SYNC_FENCE_MAC_BYTES: usize = 16;
/// Format: the `SLSF` sync-proof fence marker's CRC-32C, after its MAC: the 40 bytes its CRC covers.
const SYNC_FENCE_COVERED: usize = F_MAC + SYNC_FENCE_MAC_BYTES;
/// Format: the `SLSF` sync-proof fence marker's bitwise-complement CRC guard, after its CRC.
const F_CRC_COMPLEMENT: usize = SYNC_FENCE_COVERED + U32;
/// Format: the `SLSF` sync-proof fence marker's width in bytes (48 bytes).
pub const SYNC_FENCE_BYTES: usize = F_CRC_COMPLEMENT + U32;
/// Format: domain separator mixed into an `SLSF` sync-proof fence marker's 128-bit keyed BLAKE3 MAC.
const SYNC_FENCE_MAC_DOMAIN: &[u8] = b"slates-log-sync-fence-v4\0";

/// Format: the header's format field, after its magic.
const H_FORMAT: usize = MAGIC.len();
/// Format: the header's tool byte, after the format.
const H_TOOL: usize = H_FORMAT + U16;
/// Format: the header's flags byte (zero), after the tool.
const H_FLAGS: usize = H_TOOL + 1;
/// Format: the header's repository, after the flags.
const H_REPOSITORY: usize = H_FLAGS + 1;
/// Format: the header's sequence, after the repository.
const H_SEQUENCE: usize = H_REPOSITORY + U128;
/// Format: the header's judged-over sequence, after the sequence.
const H_JUDGED: usize = H_SEQUENCE + U64;
/// Format: the header's grant, after the judged-over sequence.
const H_GRANT: usize = H_JUDGED + U64;
/// Format: the header's work, after the grant.
const H_WORK: usize = H_GRANT + U64;
/// Format: the header's time, after the work.
const H_TIME: usize = H_WORK + U64;
/// Format: the header's section count, after the time.
const H_SECTIONS: usize = H_TIME + U64;
/// Format: the header's two reserved zero bytes, after the section count.
const H_RESERVED: usize = H_SECTIONS + U16;
/// Format: the log's durable end offset stamped at record write time (`u64` LE), after the
/// reserved bytes.
const H_DURABLE_END: usize = H_RESERVED + U16;
/// Format: the first [`PREV_ID_BYTES`] bytes of the immediately preceding committed record's keyed
/// BLAKE3 identity, after `H_DURABLE_END`.
const H_PREV_ID: usize = H_DURABLE_END + U64;
/// Format: the header's CRC, after `H_PREV_ID`: the 84 header bytes its CRC covers.
const HEADER_COVERED: usize = H_PREV_ID + PREV_ID_BYTES;
/// Format: the header's bytes (88 bytes), its CRC last.
pub const HEADER_BYTES: usize = HEADER_COVERED + U32;

/// Format: a section head's flags byte, after its kind byte (`0` for a closed section,
/// [`SECTION_OPEN_FLAG`] for an open section written before its bytes stream).
const S_FLAGS: usize = 1;
/// Format: flags byte value marking an open, uncommitted section head authenticated against
/// `(seal, section_head_offset)` rather than holding a payload CRC.
const SECTION_OPEN_FLAG: u8 = 0x80;

/// The length a let-go record's first section head declares, written back open
/// ([`ChangesetLog::abandon_open`]). Format: no file holds `u64::MAX` bytes past a section's
/// start, so [`open_record_exceeds_file`] finds such a record past every file's end, and the
/// next open passes it as the unwritten tail in one step whatever the file's length.
const UNWRITTEN_TAIL_LEN: u64 = u64::MAX;
/// Format: the mark a recovery stops at before a let-go record: its header and its first section's head,
/// open ([`ChangesetLog::write_abandoned_tail`]).
const UNWRITTEN_MARK_BYTES: usize = HEADER_BYTES + SECTION_HEAD_BYTES;
/// Format: a closed section head's 16-bit keyed section-head tag (`S_TAG`), after its flags byte
/// (replacing the prior two reserved zero bytes in `FORMAT = 3`; open-section heads keep zero here
/// because their 32-bit keyed CRC in `S_CRC` authenticates the entire open head; `S_LEN` remains
/// `u64`-aligned).
const S_TAG: usize = S_FLAGS + 1;
/// Format: a section head's length, after its tag bytes.
const S_LEN: usize = S_TAG + U16;
/// Format: a section head's CRC, after its length.
const S_CRC: usize = S_LEN + U64;
/// Format: a section head's bytes.
pub const SECTION_HEAD_BYTES: usize = S_CRC + U32;
/// Format: domain separator mixed into a closed section head's 16-bit keyed BLAKE3 `S_TAG`.
const SECTION_HEAD_TAG_DOMAIN: &[u8] = b"slates-log-section-head-v3\0";

/// Format: the trailer's commit magic, after the identity.
const T_COMMIT: usize = IDENTITY;
/// Format: the trailer's record length, after the commit magic.
const T_LEN: usize = T_COMMIT + COMMIT.len();
/// Format: the trailer's CRC, after the record length: the bytes its CRC covers.
const TRAILER_COVERED: usize = T_LEN + U64;
/// Format: the trailer's bytes, its CRC last.
pub const TRAILER_BYTES: usize = TRAILER_COVERED + U32;
/// Format: a section's label in its record's identity: its kind byte and its length.
const LABEL_BYTES: usize = 1 + U64;
/// Format: the bytes a recovery's verification reads at a time, a buffer it keeps across sections. The
/// identity's hash and the CRC take pieces of any length; this is the read's size, not a tuning of either.
const VERIFY_PIECE: usize = 1 << 16;
/// Format: the fewest bytes a committed record can occupy: a zero-section header and its commit trailer.
pub(crate) const MIN_RECORD_BYTES: u64 = (HEADER_BYTES + TRAILER_BYTES) as u64;
/// Format: bytes overlapped between adjacent [`VERIFY_PIECE`] scan chunks so every candidate record
/// header in `[scan_start, len - MIN_RECORD_BYTES]` lies wholly inside one chunk and rejects false
/// [`MAGIC`] bytes in memory without disk reads.
const HEADER_OVERLAP: usize = HEADER_BYTES.saturating_sub(1);
/// Derived: `1x (len - from)` covers all honest non-overlapping damaged records in `[from, len)`,
/// plus `1x (len - from)` headroom so one overlapping known-seal candidate cannot starve
/// verification of a trailing intact valid record up to `len - from` (which refunds on `Valid`);
/// total failed payload reads stay `<= 2x (len - from)`.
const PAYLOAD_BUDGET_SPANS: u64 = 2;

/// The tool whose changeset a record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
  /// git.
  Git,
  /// Mercurial.
  Mercurial,
  /// Subversion.
  Subversion,
}

impl Tool {
  /// The tool's byte in a header and a row.
  pub(crate) fn byte(self) -> u8 {
    // Format: the tool's byte in the log (the format agreed with w-hg, w-git, w-svn).
    match self {
      Tool::Git => 1,
      Tool::Mercurial => 2,
      Tool::Subversion => 3,
    }
  }

  pub(crate) fn from_byte(byte: u8) -> Option<Self> {
    // Format: the tool's byte in the log, as `byte` writes it.
    match byte {
      1 => Some(Tool::Git),
      2 => Some(Tool::Mercurial),
      3 => Some(Tool::Subversion),
      _ => None,
    }
  }
}

/// What a section holds (A-767 item 2; the format agreed with w-hg, w-git, w-svn).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKind {
  /// The tool's own record bytes (git's update commands and push entry, Mercurial's heads, bookmarks, phases and
  /// obsolescence parts, Subversion's revision record).
  Record,
  /// The bytes the client sent, or the normalized edits and wholes they land as.
  Payload,
  /// The work's path changes: path, change and content identity.
  Work,
  /// Each object's tool id and place in the payload, where the arrival computed them.
  Names,
  /// Each touched path's full-text identity and length, with its edit's base (w-hg's ask).
  Texts,
}

/// Format: extended Hamming(8,4) wire tag for [`SectionKind::Record`] (pairwise distance `>= 4`
/// across all five kinds and distance `4` from `0x00`/`0xFF`).
const KIND_RECORD: u8 = 0x0F;
/// Format: extended Hamming(8,4) wire tag for [`SectionKind::Payload`] (pairwise distance `>= 4`).
const KIND_PAYLOAD: u8 = 0x33;
/// Format: extended Hamming(8,4) wire tag for [`SectionKind::Work`] (pairwise distance `>= 4`).
const KIND_WORK: u8 = 0x55;
/// Format: extended Hamming(8,4) wire tag for [`SectionKind::Names`] (pairwise distance `>= 4`).
const KIND_NAMES: u8 = 0x66;
/// Format: extended Hamming(8,4) wire tag for [`SectionKind::Texts`] (pairwise distance `>= 4`).
const KIND_TEXTS: u8 = 0x99;
/// Format: the five wire section kinds in [`SectionKind`], used to authenticate a damaged closed
/// section head against the record's 256-bit keyed BLAKE3 trailer identity.
const ALL_SECTION_KINDS: [SectionKind; 5] = [
  SectionKind::Record,
  SectionKind::Payload,
  SectionKind::Work,
  SectionKind::Names,
  SectionKind::Texts,
];

impl SectionKind {
  /// Whether the store keys a section of this kind by its identity, the plain BLAKE3 of its bytes, so a reader brings it
  /// back by that identity alone (`Store::piece`): a `Payload` (A-767 C5: git's pack, Mercurial's chunks), a `Record` and
  /// a `Texts` (main 01a20182's ruling R of 2026-11-26 and its ruling on piece (ii): a Mercurial segment is homed in the
  /// region as it landed, each section by its identity, and let go at its home once landed, as git's pack is).
  #[must_use]
  pub fn keyed(self) -> bool {
    matches!(
      self,
      SectionKind::Payload | SectionKind::Record | SectionKind::Texts
    )
  }

  fn byte(self) -> u8 {
    match self {
      SectionKind::Record => KIND_RECORD,
      SectionKind::Payload => KIND_PAYLOAD,
      SectionKind::Work => KIND_WORK,
      SectionKind::Names => KIND_NAMES,
      SectionKind::Texts => KIND_TEXTS,
    }
  }

  fn from_byte(byte: u8) -> Option<Self> {
    match byte {
      KIND_RECORD => Some(SectionKind::Record),
      KIND_PAYLOAD => Some(SectionKind::Payload),
      KIND_WORK => Some(SectionKind::Work),
      KIND_NAMES => Some(SectionKind::Names),
      KIND_TEXTS => Some(SectionKind::Texts),
      _ => None,
    }
  }
}

/// A record's header fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
  /// The tool.
  pub tool: Tool,
  /// The repository (slates' 128-bit repository id, A-515).
  pub repository: u128,
  /// The changeset's sequence in its repository.
  pub sequence: u64,
  /// The sequence of the changeset it was judged over.
  pub judged_over: u64,
  /// The standing grant it landed under.
  pub grant: u64,
  /// The work that carried it.
  pub work: u64,
  /// When it landed, the caller's clock in ns.
  pub time_ns: u64,
  /// Its sections.
  pub sections: u16,
}

/// Authenticated durability and hash-chain metadata stamped automatically by [`ChangesetLog`] into
/// every `FORMAT = 4` record header (covered by both the `(seal, offset)` header CRC-32C and the
/// 256-bit keyed BLAKE3 `SLCC` trailer identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RecordChain {
  durable_end_at_write: u64,
  prev_identity_prefix: [u8; PREV_ID_BYTES],
}

/// A committed record: where it is, its header, its identity and its length; its authenticated
/// write-time durability and hash-chain proof; and, as its commit returns it, how long that
/// commit's flush took. Two are equal where they name the same record, whatever its commit's flush
/// took (a record read back carries none).
#[derive(Clone, Copy, Debug)]
pub struct Located {
  /// The record's first byte in the log.
  pub offset: u64,
  /// Its header.
  pub header: Header,
  /// Its identity (keyed BLAKE3 bound to `(offset, seal)` over the header and each section's kind,
  /// length and bytes).
  pub identity: [u8; IDENTITY],
  /// Its whole length, trailer included.
  pub len: u64,
  /// The nanoseconds its commit's flush took (`sync_data`, on the host's monotonic clock): the device's own durable
  /// write, no queue and no write before it; zero for a record read back from the log.
  pub flush_ns: u64,
  /// Log durable end (`ChangesetLog::durable_end`) stamped in this record's header when written.
  pub durable_end_at_write: u64,
  /// First [`PREV_ID_BYTES`] bytes of the immediately preceding committed record's keyed BLAKE3
  /// identity stamped in this record's header when written (`[0u8; 8]` at log start or after an
  /// unverified boundary).
  pub prev_identity_prefix: [u8; PREV_ID_BYTES],
}

impl PartialEq for Located {
  fn eq(&self, other: &Self) -> bool {
    (
      self.offset,
      self.header,
      self.identity,
      self.len,
      self.durable_end_at_write,
      self.prev_identity_prefix,
    ) == (
      other.offset,
      other.header,
      other.identity,
      other.len,
      other.durable_end_at_write,
      other.prev_identity_prefix,
    )
  }
}

impl Eq for Located {}

impl Located {
  /// Where the next record begins.
  pub fn end(&self) -> u64 {
    self.offset.saturating_add(self.len)
  }
}

/// One section of a committed record: its kind, where its bytes are, and its CRC-32C checksum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
  /// The kind.
  pub kind: SectionKind,
  /// Its first byte in the log.
  pub offset: u64,
  /// Its length.
  pub len: u64,
  /// CRC-32C of the section's `(kind, len)` label followed by its body bytes, as recorded in its
  /// closed section head.
  pub crc: u32,
}

/// Incremental CRC-32C verifier for a [`Section`]'s `(kind, len)` label and body bytes streamed
/// across pieces.
#[derive(Clone, Copy, Debug)]
pub struct SectionCrc {
  expected: u32,
  running: u32,
}

impl SectionCrc {
  /// Starts verifying a section of `(kind, len)` whose closed head recorded `expected` CRC-32C.
  pub fn for_section(kind: SectionKind, len: u64, expected: u32) -> Self {
    Self {
      expected,
      running: section_crc_seed(kind, len),
    }
  }

  /// Feeds the next contiguous piece of the section's bytes into the running CRC-32C.
  pub fn update(&mut self, piece: &[u8]) {
    self.running = mantle_crc::crc32c_extend(self.running, piece);
  }

  /// Verifies that the accumulated CRC-32C matches the section head's checksum.
  pub fn finish(self) -> Result<(), LogError> {
    if self.running == self.expected {
      Ok(())
    } else {
      Err(LogError::Corrupt("a section's bytes"))
    }
  }
}

impl Section {
  /// Verifies that `bytes` matches this section's recorded length and header-bound CRC-32C.
  pub fn verify_bytes(&self, bytes: &[u8]) -> Result<(), LogError> {
    let len = u64::try_from(bytes.len()).map_err(|_| LogError::TooLarge)?;
    if len != self.len {
      return Err(LogError::Corrupt("a section's bytes"));
    }
    let crc = mantle_crc::crc32c_extend(section_crc_seed(self.kind, self.len), bytes);
    if crc != self.crc {
      return Err(LogError::Corrupt("a section's bytes"));
    }
    Ok(())
  }

  /// Starts an incremental CRC-32C verifier for streaming this section piece by piece.
  pub fn crc_verifier(&self) -> SectionCrc {
    SectionCrc::for_section(self.kind, self.len, self.crc)
  }
}

/// Why the log refused.
#[derive(Debug)]
pub enum LogError {
  /// The file refused a read, a write or the flush. After a failed flush the log trusts nothing it wrote since its
  /// last commit (Rebello et al., ATC 2020): the record is not committed.
  Disk(DiskError),
  /// A record appended out of order: more sections than its header says, a section's bytes past its length, or a
  /// commit before every section was written whole.
  OutOfOrder(&'static str),
  /// An offset or length past what the format or the file can hold.
  TooLarge,
  /// A record read where a committed one was expected does not verify (the caller's offset is not a record's start, or
  /// the bytes changed under the log).
  Corrupt(&'static str),
  /// The changeset log's on-disk format version is not supported by this binary.
  UnsupportedFormat(u16),
}

impl fmt::Display for LogError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Disk(error) => write!(f, "the changeset log's file: {error}"),
      Self::OutOfOrder(what) => write!(f, "a changeset appended out of order: {what}"),
      Self::TooLarge => f.write_str("a changeset past what the log can hold"),
      Self::Corrupt(what) => write!(f, "a changeset that does not verify: {what}"),
      Self::UnsupportedFormat(found) => write!(
        f,
        "unsupported changeset log format version {found} (this binary expects format {FORMAT})"
      ),
    }
  }
}

impl LogError {
  /// This refusal for another asker it is also owed (every landing of a group whose shared flush
  /// failed).
  pub(crate) fn again(&self) -> Self {
    match self {
      Self::Disk(error) => Self::Disk(disk_error_again(error)),
      Self::OutOfOrder(what) => Self::OutOfOrder(what),
      Self::TooLarge => Self::TooLarge,
      Self::Corrupt(what) => Self::Corrupt(what),
      Self::UnsupportedFormat(found) => Self::UnsupportedFormat(*found),
    }
  }
}

/// `error` made again: the OS's own error, which `std` does not let be cloned, from its number, or
/// from its kind and words where it has none.
pub(crate) fn disk_error_again(error: &DiskError) -> DiskError {
  match error {
    DiskError::Io { op, path, source } => DiskError::Io {
      op,
      path: path.clone(),
      source: source.raw_os_error().map_or_else(
        || std::io::Error::new(source.kind(), source.to_string()),
        std::io::Error::from_raw_os_error,
      ),
    },
    other => DiskError::Io {
      op: "block file",
      path: std::path::PathBuf::new(),
      source: std::io::Error::other(other.to_string()),
    },
  }
}

/// Result of inspecting the leading bytes of a non-empty store changeset log.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SealPreamble {
  /// Valid `SLSE` preamble matching [`FORMAT`], carrying the store's 32-byte seal.
  Valid([u8; SEAL_BYTES]),
  /// Recognized `SLSE` or legacy unprefixed `SLCS` log whose format version differs from [`FORMAT`].
  UnsupportedFormat(u16),
  /// Damaged, truncated, or unrecognized preamble bytes.
  Damaged,
}

impl fmt::Debug for SealPreamble {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Valid(_) => f.write_str("Valid([redacted])"),
      Self::UnsupportedFormat(found) => f.debug_tuple("UnsupportedFormat").field(found).finish(),
      Self::Damaged => f.write_str("Damaged"),
    }
  }
}

impl std::error::Error for LogError {}

impl From<DiskError> for LogError {
  fn from(error: DiskError) -> Self {
    Self::Disk(error)
  }
}

/// Per-store 32-byte seal binding record headers, section heads, and BLAKE3 identities to one
/// store; redacted in `Debug` output so raw seal bytes are not printed into logs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seal(pub(crate) [u8; SEAL_BYTES]);

impl fmt::Debug for Seal {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("Seal([redacted])")
  }
}

/// Whether a record commit flushes the log to durable media immediately or buffers the flush
/// until an explicit [`ChangesetLog::sync`] barrier (S4 / A-904).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncPolicy {
  /// Flush the log (`sync_data`) before returning from commit.
  Sync,
  /// Write the sealed `SLCC` trailer without calling `sync_data`; call [`ChangesetLog::sync`] to
  /// make buffered records durable.
  Buffered,
}

/// Start offset, normalized header (`sections >= 1`), and first section kind of a synchronous
/// commit whose `sync_data` failed while prior buffered records awaited [`ChangesetLog::sync`]:
/// written back as an authenticated [`UNWRITTEN_TAIL_LEN`] open-section head at `start` before
/// any retry flush succeeds so the refused commit can never resurrect on recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AbandonedTail {
  start: u64,
  header: Header,
  chain: RecordChain,
  first_kind: SectionKind,
}

impl AbandonedTail {
  /// The tail that lets the committed record `located` go. Its first section's kind is not kept: a
  /// recovery stops at the open head whatever kind it names.
  fn of_committed(located: &Located) -> Self {
    let mut header = located.header;
    header.sections = header.sections.max(1);
    Self {
      start: located.offset,
      header,
      chain: RecordChain {
        durable_end_at_write: located.durable_end_at_write,
        prev_identity_prefix: located.prev_identity_prefix,
      },
      first_kind: SectionKind::Payload,
    }
  }
}

/// Authenticated boundary facts of the last durable record ending at `offset`, persisted by
/// [`crate::store::Store`] in its `A` anchor row and handed to
/// [`ChangesetLog::recover_sealed_from_anchor`] so recovery seeds its chain invariants directly
/// from the durable checkpoint without re-reading pre-anchor bytes before `offset`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchorFacts {
  /// Recovery start offset (the exclusive end of the checkpointed boundary record, or `0`/preamble).
  pub offset: u64,
  /// `durable_end_at_write` stamped on the boundary record ending at `offset` (`<= offset`).
  pub durable_end: u64,
  /// First [`PREV_ID_BYTES`] bytes of the boundary record's keyed BLAKE3 identity (`None` when
  /// unknown).
  pub identity_prefix: Option<[u8; PREV_ID_BYTES]>,
}

/// Complete persisted boundary metadata for the last durable committed record frame ending at a
/// log offset: its `(offset, len)` span together with its `FORMAT = 4` chain facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogAnchor {
  pub(crate) offset: u64,
  pub(crate) len: u64,
  pub(crate) durable_end_at_write: u64,
  pub(crate) identity_prefix: [u8; PREV_ID_BYTES],
}

impl LogAnchor {
  pub(crate) fn from_located(located: &Located) -> Self {
    Self {
      offset: located.offset,
      len: located.len,
      durable_end_at_write: located.durable_end_at_write,
      identity_prefix: id_prefix(&located.identity),
    }
  }

  pub(crate) fn end(self) -> Option<u64> {
    self.offset.checked_add(self.len)
  }

  pub(crate) fn frame(self) -> (u64, u64) {
    (self.offset, self.len)
  }
}

/// Verified `SLSF` sync-proof fence marker decoded at `durable_end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SyncFence {
  durable_end: u64,
  prev_identity_prefix: [u8; PREV_ID_BYTES],
}

/// Explicit durability state of [`ChangesetLog`] relative to its last completed `sync_data`
/// barrier (`end`): tracks buffered records past `end` and fences a failed flush (Rebello et al.,
/// ATC 2020) so a retry re-verifies and re-dirties `[end, buffered_end)` before trusting a
/// subsequent `sync_data`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncState {
  /// Every committed record up to `end` is durable on media (`buffered_end == durable_end`).
  Synced,
  /// One or more records were committed with [`SyncPolicy::Buffered`] past `end` and await
  /// [`ChangesetLog::sync`].
  Buffered {
    /// Offset immediately after the last buffered record.
    end: u64,
    /// Boundary anchor of the last buffered record ending at `end`.
    last_anchor: LogAnchor,
  },
  /// A `sync_data` barrier over buffered records failed: the page cache may have dropped dirty
  /// bits, so further appends are refused until [`ChangesetLog::sync`] re-verifies and re-dirties
  /// the span (and durably neutralizes any refused trailing synchronous commit) and succeeds, or
  /// the log is reopened from disk.
  SyncFailed {
    /// Offset immediately after the last buffered record in the failed sync span.
    end: u64,
    /// Boundary anchor of the last buffered record ending at `end`.
    last_anchor: LogAnchor,
    /// Refused synchronous commit appended past `end` that must be neutralized as an
    /// `UnwrittenTail` before [`ChangesetLog::sync`] completes.
    abandoned_tail: Option<AbandonedTail>,
  },
  /// Every committed record is durable up to `end`, but the device may also hold records past it
  /// whose landers were refused, and the mark a recovery stops at before them (`tail`) is not durable
  /// yet. Nothing is appended, flushed or answered until it is ([`ChangesetLog::settle_tail`]): a
  /// record written first would take the place of the mark, and what follows it could be read back.
  TailOwed {
    /// The first of the refused records, reopened as the unwritten tail.
    tail: AbandonedTail,
  },
}

/// Explicit state of bytes past [`ChangesetLog::end`] observed when recovery finishes: any
/// unrecovered non-zero trailing bytes outside an intact bound `SLSF` sync-proof fence at `end`
/// must be durably zeroed before the first append or sync so stale records or fences from earlier
/// sessions can never prove unsynced writes in a later session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TailState {
  /// EOF sits at `end`, or `[end, len)` contains only an optional intact bound `SLSF` sync-proof
  /// fence at `end` followed by zero bytes to EOF (including an already-zeroed `[end, len)` left
  /// by a prior session's finished [`ChangesetLog::clear_stale_tail`]).
  Clean,
  /// Recovery stopped at `end < tail_end` with stale non-zero bytes in `[end, tail_end)` outside
  /// a bound `SLSF` fence at `end` that must be durably zeroed before writing any new record past
  /// `end`.
  Stale { tail_end: u64 },
}

/// The changeset log over the block file `F`.
#[derive(Debug)]
pub struct ChangesetLog<F: BlockFile> {
  file: F,
  /// Per-store 32-byte seal mixed into every record header CRC, section-head tag, and BLAKE3 identity.
  seal: Seal,
  /// Where the durably committed records end (`durable_end <= buffered_end`).
  end: u64,
  /// Boundary anchor of the last durably committed record frame ending at `end` (applied or
  /// skipped), if any record was committed or recovered past the starting offset.
  last_anchor: Option<LogAnchor>,
  /// First [`PREV_ID_BYTES`] bytes of the last durably committed record's keyed BLAKE3 identity
  /// ending at `end` (`[0u8; 8]` at log start or after an unverified boundary).
  last_identity_prefix: [u8; PREV_ID_BYTES],
  /// Durability state past `end`: synced, buffered awaiting [`ChangesetLog::sync`], or failed
  /// flush awaiting retry/reopen.
  sync_state: SyncState,
  /// Whether unrecovered stale bytes past `end` must be durably zeroed before the first append or
  /// sync of this session.
  tail_state: TailState,
  /// Count of completed `sync_data` barriers executed on this log since open.
  sync_barriers: u64,
  /// Damaged committed records or broken mid-file spans skipped during recovery (non-vacuity counter).
  skipped: u64,
  /// Whether recovery stopped early because its linear read budget ran out before EOF.
  budget_exhausted: bool,
  /// The record being appended, if one is: its state lives here, not in a borrow, so a record appended a slice at a
  /// time over many requests leaves the log readable between them (the owner's sliced landing).
  open: Option<OpenRecord>,
  /// How many of the next [`ChangesetLog::flush_buffered`] barriers refuse as a failed flush does, once
  /// their records have reached the device: the one fault a real file will not show a test.
  #[cfg(all(test, unix))]
  failing_syncs: u32,
  /// The nanoseconds its reads of committed records have taken, all told ([`ChangesetLog::read_ns`]): the disk's share
  /// of a store request's service (goal 93, main's order of 2026-11-25: a clone's store wait split by part).
  read_ns: core::cell::Cell<u64>,
}

/// A record being appended: its header, where it starts and where its next byte goes, its identity so far, the sections
/// begun, the closed sections recorded in order, and the open one.
#[derive(Debug)]
struct OpenRecord {
  header: Header,
  chain: RecordChain,
  start: u64,
  at: u64,
  identity: KeyedBlake3CvStack,
  written: u16,
  closed_sections: Vec<Section>,
  section: Option<OpenSection>,
  /// The raw bytes of each `SectionKind::Texts` section begun, in section order (the last one
  /// still filling while it is the open section), decoded before the `SLCC` trailer is written.
  texts: Vec<Vec<u8>>,
}

/// What a pre-commit check sees of the record [`ChangesetLog::commit_open_checked_with`] is about
/// to commit: the log's committed prefix and the record's sections and place in the log.
pub(crate) struct PreCommit<'a, F> {
  /// The block file under the log.
  pub(crate) file: &'a F,
  /// The end of the committed prefix, where the open record starts.
  pub(crate) end: u64,
  /// The store's seal.
  pub(crate) seal: &'a [u8; SEAL_BYTES],
  /// What the commit will answer, its flush not yet timed (`flush_ns` 0): the record's offset,
  /// identity and length once its trailer is written.
  pub(crate) located: &'a Located,
  /// The open record's closed sections, in order.
  pub(crate) sections: &'a [Section],
}

impl<F: BlockFile> ChangesetLog<F> {
  /// Opens the log over `file` with [`UNSEALED`] (records still bind to their exact file offset),
  /// recovering committed records from `from` on and calling `each` with every verified record.
  /// Restricted to unit tests so production callers always pass the store's real seal.
  #[cfg(test)]
  pub(crate) fn recover(
    file: F,
    from: u64,
    each: impl FnMut(&F, &Located),
  ) -> Result<Self, LogError> {
    Self::recover_sealed(file, from, UNSEALED, each)
  }

  /// Opens the log over `file` from committed offset `from`, verifying every record's header CRC,
  /// section-head tags, and keyed BLAKE3 identity against `(offset, seal)` and storing `seal` for
  /// all future appends. Infers the anchor's chain facts from the prior record ending at `from`
  /// when `from >= MIN_RECORD_BYTES`.
  pub fn recover_sealed(
    file: F,
    from: u64,
    seal: [u8; SEAL_BYTES],
    each: impl FnMut(&F, &Located),
  ) -> Result<Self, LogError> {
    let len = file.len()?;
    if from > len {
      return Err(LogError::Corrupt("a recovery offset past the log's end"));
    }
    let seed = infer_anchor_from_log(&file, from, &seal)?;
    Self::recover_with_seed(file, (from, len), seed, seal, each)
  }

  /// Opens the log over `file` seeded directly from durable checkpoint [`AnchorFacts`], verifying
  /// every record past `anchor.offset` against `(offset, seal)` without needing to re-read
  /// pre-anchor trailer or header bytes before `anchor.offset`.
  pub fn recover_sealed_from_anchor(
    file: F,
    anchor: AnchorFacts,
    seal: [u8; SEAL_BYTES],
    each: impl FnMut(&F, &Located),
  ) -> Result<Self, LogError> {
    let len = file.len()?;
    if anchor.offset > len {
      return Err(LogError::Corrupt("a recovery offset past the log's end"));
    }
    if anchor.durable_end > anchor.offset {
      return Err(LogError::Corrupt("an anchor durable end past its offset"));
    }
    let seed = AnchorSeed {
      min_durable_end: anchor.durable_end,
      durability: AnchorDurability::Known,
      expected_prev_id: anchor.identity_prefix,
      last_identity_prefix: anchor.identity_prefix.unwrap_or([0u8; PREV_ID_BYTES]),
    };
    Self::recover_with_seed(file, (anchor.offset, len), seed, seal, each)
  }

  /// Unified recovery loop backing both [`Self::recover_sealed`] and
  /// [`Self::recover_sealed_from_anchor`].
  fn recover_with_seed(
    file: F,
    (from, len): (u64, u64),
    seed: AnchorSeed,
    seal: [u8; SEAL_BYTES],
    mut each: impl FnMut(&F, &Located),
  ) -> Result<Self, LogError> {
    let mut progress = RecoverState {
      from,
      end: from,
      last_anchor: None,
      cursor: from,
      min_durable_end: seed.min_durable_end,
      proven_durable_end: from,
      anchor_durability: seed.durability,
      expected_prev_id: seed.expected_prev_id,
      last_identity_prefix: seed.last_identity_prefix,
      skipped: 0,
      budget_exhausted: false,
      seal,
      budget: ResyncBudget::for_span(from, len)?,
    };
    let mut verify_buf = Vec::new();
    let mut scan_window = ScanWindow::new();
    while progress.cursor < len {
      let keep_going = step_recover(
        &file,
        len,
        &mut progress,
        (&mut scan_window, &mut verify_buf),
        &mut each,
      )?;
      if !keep_going {
        break;
      }
    }
    let tail_state = classify_tail_state(&file, len, &progress, &mut verify_buf)?;
    Ok(Self {
      file,
      seal: Seal(seal),
      end: progress.end,
      last_anchor: progress.last_anchor,
      last_identity_prefix: progress.last_identity_prefix,
      sync_state: SyncState::Synced,
      tail_state,
      sync_barriers: 0,
      skipped: progress.skipped,
      budget_exhausted: progress.budget_exhausted,
      open: None,
      #[cfg(all(test, unix))]
      failing_syncs: 0,
      read_ns: core::cell::Cell::new(0),
    })
  }

  /// Makes the next `count` barriers over buffered records, or over the mark that lets refused ones go,
  /// refuse after the device took them.
  #[cfg(all(test, unix))]
  pub(crate) fn fail_next_syncs(&mut self, count: u32) {
    self.failing_syncs = count;
  }

  /// [`BlockFile::sync_data`] for the records a [`Self::sync`] covers, for the mark that lets refused
  /// ones go ([`Self::settle_tail`]), and for the clearing of their bytes ([`Self::clear_stale_tail`]).
  fn flush_buffered(&mut self) -> Result<(), DiskError> {
    self.file.sync_data()?;
    #[cfg(all(test, unix))]
    if let Some(left) = self.failing_syncs.checked_sub(1) {
      self.failing_syncs = left;
      return Err(DiskError::Io {
        op: "sync_data",
        path: std::path::PathBuf::from("injected"),
        source: std::io::Error::from(std::io::ErrorKind::Other),
      });
    }
    Ok(())
  }

  /// The 32-byte seal this log authenticates its records with.
  pub fn seal(&self) -> [u8; SEAL_BYTES] {
    self.seal.0
  }

  /// Where the durably committed records end (equal to [`ChangesetLog::durable_end`]).
  pub fn end(&self) -> u64 {
    self.end
  }

  /// Where the durably synced records end (`durable_end <= buffered_end`).
  pub fn durable_end(&self) -> u64 {
    self.end
  }

  /// Where the next record will append: past any buffered records awaiting [`ChangesetLog::sync`],
  /// or equal to [`ChangesetLog::durable_end`] when synced.
  pub fn buffered_end(&self) -> u64 {
    match self.sync_state {
      SyncState::Synced | SyncState::TailOwed { .. } => self.end,
      SyncState::Buffered { end, .. } | SyncState::SyncFailed { end, .. } => end,
    }
  }

  /// First [`PREV_ID_BYTES`] bytes of the immediately preceding committed record's keyed BLAKE3
  /// identity (including buffered records awaiting [`ChangesetLog::sync`]).
  fn buffered_identity_prefix(&self) -> [u8; PREV_ID_BYTES] {
    match self.sync_state {
      SyncState::Synced | SyncState::TailOwed { .. } => self.last_identity_prefix,
      SyncState::Buffered { last_anchor, .. } | SyncState::SyncFailed { last_anchor, .. } => {
        last_anchor.identity_prefix
      }
    }
  }

  /// Count of completed `sync_data` barriers executed on this log since open.
  pub fn sync_barriers(&self) -> u64 {
    self.sync_barriers
  }

  /// Whether a prior `sync_data` barrier failed and awaits retry or reopen: one over buffered records,
  /// or the one that makes refused records' going durable ([`Self::owes_tail`]).
  pub(crate) fn is_sync_failed(&self) -> bool {
    matches!(self.sync_state, SyncState::SyncFailed { .. }) || self.owes_tail()
  }

  /// Whether refused records past the log's end are not yet durably let go ([`SyncState::TailOwed`]).
  pub(crate) fn owes_tail(&self) -> bool {
    matches!(self.sync_state, SyncState::TailOwed { .. })
  }

  /// Boundary anchor of the last durably committed record frame ending at [`ChangesetLog::end`],
  /// when at least one record was durably committed or recovered past the log's starting offset.
  pub(crate) fn last_anchor(&self) -> Option<LogAnchor> {
    self.last_anchor
  }

  /// `(offset, len)` of the last durably committed record frame ending at [`ChangesetLog::end`],
  /// when at least one record was durably committed or recovered past the log's starting offset.
  pub(crate) fn last_frame(&self) -> Option<(u64, u64)> {
    self.last_anchor.map(LogAnchor::frame)
  }

  /// Damaged committed records or broken mid-file spans skipped during recovery.
  pub fn skipped(&self) -> u64 {
    self.skipped
  }

  /// Whether recovery stopped early because its linear read budget ran out before EOF.
  pub fn budget_exhausted(&self) -> bool {
    self.budget_exhausted
  }

  /// The block file under the log.
  pub fn file(&self) -> &F {
    &self.file
  }

  /// The block file, the log let go (a recovery opens a new log over it).
  pub fn into_file(self) -> F {
    self.file
  }

  /// Begins a record with `header` where the log ends ([`Appending`], which abandons the record when dropped uncommitted).
  pub fn begin(&mut self, header: Header) -> Result<Appending<'_, F>, LogError> {
    self.open_record(header)?;
    Ok(Appending { log: self })
  }

  /// Opens a record with `header` where the log's buffered cursor ends, its header written.
  /// Durably clears any stale bytes past `end` left by a prior recovery cut before writing the
  /// first record header, and lets refused records go first where that is still owed
  /// ([`SyncState::TailOwed`]). Refused while another record is open or while a prior
  /// [`ChangesetLog::sync`] failure awaits retry or reopen.
  pub fn open_record(&mut self, header: Header) -> Result<(), LogError> {
    if self.open.is_some() {
      return Err(LogError::OutOfOrder("a record is already open"));
    }
    if matches!(self.sync_state, SyncState::SyncFailed { .. }) {
      return Err(LogError::OutOfOrder("a prior sync failed"));
    }
    self.settle_tail()?;
    let start = self.buffered_end();
    let chain = RecordChain {
      durable_end_at_write: self.end,
      prev_identity_prefix: self.buffered_identity_prefix(),
    };
    let at = offset_after(start, HEADER_BYTES)?;
    let mut closed_sections = Vec::new();
    closed_sections
      .try_reserve_exact(usize::from(header.sections))
      .map_err(|_| LogError::TooLarge)?;
    self.clear_stale_tail()?;
    let mut bytes = [0u8; HEADER_BYTES];
    encode_header(&header, chain, start, &self.seal.0, &mut bytes);
    self.file.write_all_at(&bytes, start)?;
    let mut identity = KeyedBlake3CvStack::new(self.seal);
    identity.update(&identity_opening(start, &bytes))?;
    self.open = Some(OpenRecord {
      header,
      chain,
      start,
      at,
      identity,
      written: 0,
      closed_sections,
      section: None,
      texts: Vec::new(),
    });
    Ok(())
  }

  /// Whether a record is open.
  pub fn is_open(&self) -> bool {
    self.open.is_some()
  }

  /// The repository the open record lands in, if one is open.
  pub(crate) fn open_repository(&self) -> Option<u128> {
    self.open.as_ref().map(|record| record.header.repository)
  }

  /// Validates that an open record is structurally ready to commit (a record is open, any active
  /// section has received all declared bytes, and every declared section has been opened) without
  /// writing a trailer or mutating the log.
  pub(crate) fn check_open_ready(&self) -> Result<Header, LogError> {
    let record = self
      .open
      .as_ref()
      .ok_or(LogError::OutOfOrder("a commit with no record open"))?;
    if let Some(section) = record.section
      && section.done != section.len
    {
      return Err(LogError::OutOfOrder(
        "a section closed before its bytes were whole",
      ));
    }
    if record.written != record.header.sections {
      return Err(LogError::OutOfOrder("fewer sections than the header names"));
    }
    Ok(record.header)
  }

  /// Byte offset in the log where the currently open section's body starts, if a section is open.
  pub(crate) fn open_section_offset(&self) -> Option<u64> {
    let section = self.open.as_ref()?.section?;
    offset_after(section.head, SECTION_HEAD_BYTES).ok()
  }

  /// Where the currently open section's body starts in its record's identity stream (the bytes
  /// [`Located::identity`] hashes, in order), if a section is open: what an off-owner helper needs
  /// to hash the section's whole chunks at their own places ([`crate::digest::IdentityForest`]).
  pub(crate) fn open_identity_offset(&self) -> Option<u64> {
    let record = self.open.as_ref()?;
    record.identity.position().checked_sub(record.section?.done)
  }

  /// Validates that a new section of `len` bytes can be opened on the active open record without
  /// mutating disk: a record is open, any active section has received all declared bytes, fewer
  /// than `header.sections` sections have been opened, and the section head, body, and trailing
  /// commit trailer all fit in `u64`.
  fn check_open_section_ready(&self, len: u64) -> Result<(u64, u64), LogError> {
    let record = self
      .open
      .as_ref()
      .ok_or(LogError::OutOfOrder("a section with no record open"))?;
    if let Some(section) = record.section
      && section.done != section.len
    {
      return Err(LogError::OutOfOrder(
        "a section closed before its bytes were whole",
      ));
    }
    if record.written >= record.header.sections {
      return Err(LogError::OutOfOrder("more sections than the header names"));
    }
    let head = record.at;
    let next_at = offset_after(head, SECTION_HEAD_BYTES)?;
    let section_end = next_at.checked_add(len).ok_or(LogError::TooLarge)?;
    let _ = offset_after(section_end, TRAILER_BYTES)?;
    Ok((head, next_at))
  }

  /// Begins the open record's next section, `len` bytes of `kind`; writes an authenticated open-section head before its
  /// bytes follow through [`ChangesetLog::open_piece`]. A `Texts` section's buffer is reserved only once the record can
  /// take the section, so an out-of-order or oversized request allocates nothing.
  pub fn open_section(&mut self, kind: SectionKind, len: u64) -> Result<(), LogError> {
    let (head, next_at) = self.check_open_section_ready(len)?;
    let texts = reserve_texts_section(kind, len)?;
    self.close_section()?;
    let seal = self.seal.0;
    let mut open_head = [0u8; SECTION_HEAD_BYTES];
    encode_open_section_head(kind, len, head, &seal, &mut open_head);
    self.file.write_all_at(&open_head, head)?;
    let record = self
      .open
      .as_mut()
      .ok_or(LogError::OutOfOrder("a section with no record open"))?;
    record.identity.update(&section_label(kind, len))?;
    record.at = next_at;
    record.written = record.written.saturating_add(1);
    record.section = Some(OpenSection {
      head,
      kind,
      len,
      done: 0,
      crc: section_crc_seed(kind, len),
    });
    if let Some(buffer) = texts {
      record.texts.push(buffer);
    }
    Ok(())
  }

  /// Writes the next `bytes` of the open record's open section.
  pub fn open_piece(&mut self, bytes: &[u8]) -> Result<(), LogError> {
    self.write_open_piece(bytes, None)
  }

  /// Writes the next `bytes` of an open non-`Texts` section whose CRC-32C (`body_crc`) and whole
  /// identity chunks (`identity_forest`) were computed off the owner
  /// ([`crate::digest::PreDigestedSlab`]): the CRC is combined (`mantle_crc::crc32c_combine`), the
  /// chunks' subtrees are folded, and fewer than two chunks of `bytes` are hashed here, with the
  /// record exactly what [`Self::open_piece`] makes of the same bytes.
  pub(crate) fn open_piece_predigested(
    &mut self,
    bytes: &[u8],
    body_crc: u32,
    identity_forest: &IdentityForest,
  ) -> Result<(), LogError> {
    self.write_open_piece(bytes, Some((body_crc, identity_forest)))
  }

  /// Shared implementation of [`Self::open_piece`] and [`Self::open_piece_predigested`].
  fn write_open_piece(
    &mut self,
    bytes: &[u8],
    predigested: Option<(u32, &IdentityForest)>,
  ) -> Result<(), LogError> {
    let record = self
      .open
      .as_mut()
      .ok_or(LogError::OutOfOrder("bytes with no record open"))?;
    let Some(mut section) = record.section else {
      return Err(LogError::OutOfOrder("bytes with no section begun"));
    };
    if let Some((_, forest)) = predigested {
      if section.kind == SectionKind::Texts {
        return Err(LogError::OutOfOrder(
          "pre-digested piece on a Texts section",
        ));
      }
      record.identity.validate_forest(bytes, forest)?;
    }
    let count = u64::try_from(bytes.len()).map_err(|_| LogError::TooLarge)?;
    let done = section.done.checked_add(count).ok_or(LogError::TooLarge)?;
    if done > section.len {
      return Err(LogError::OutOfOrder("a section's bytes past its length"));
    }
    let next_at = record.at.checked_add(count).ok_or(LogError::TooLarge)?;
    self.file.write_all_at(bytes, record.at)?;
    if section.kind == SectionKind::Texts
      && let Some(buffer) = record.texts.last_mut()
    {
      buffer.extend_from_slice(bytes);
    }
    section.crc = match predigested {
      Some((body_crc, forest)) => {
        record.identity.push_forest(bytes, forest)?;
        mantle_crc::crc32c_combine(section.crc, body_crc, count)
      }
      None => {
        record.identity.update(bytes)?;
        mantle_crc::crc32c_extend(section.crc, bytes)
      }
    };
    record.at = next_at;
    section.done = done;
    record.section = Some(section);
    Ok(())
  }

  /// Writes the open section's head now that its bytes are whole and their CRC known.
  fn close_section(&mut self) -> Result<(), LogError> {
    let Some(section) = self.open.as_ref().and_then(|record| record.section) else {
      return Ok(());
    };
    if section.done != section.len {
      return Err(LogError::OutOfOrder(
        "a section closed before its bytes were whole",
      ));
    }
    let seal = self.seal.0;
    let mut head = [0u8; SECTION_HEAD_BYTES];
    encode_section_head(
      section.kind,
      section.len,
      section.crc,
      section.head,
      &seal,
      &mut head,
    );
    self.file.write_all_at(&head, section.head)?;
    let offset = offset_after(section.head, SECTION_HEAD_BYTES)?;
    if let Some(record) = self.open.as_mut() {
      record.closed_sections.push(Section {
        kind: section.kind,
        offset,
        len: section.len,
        crc: section.crc,
      });
      record.section = None;
    }
    Ok(())
  }

  /// Commits the open record: the trailer written, the log flushed, and only then the log's end moved past it. Refused,
  /// with nothing committed and the record let go, when a section is not whole, fewer sections were written than the
  /// header names, or a `Texts` section does not decode (`Corrupt("an invalid texts section")`).
  pub fn commit_open(&mut self) -> Result<Located, LogError> {
    self.commit_open_with(SyncPolicy::Sync)
  }

  /// Commits the open record's sealed `SLCC` trailer without calling `sync_data`, advancing
  /// [`ChangesetLog::buffered_end`] while keeping [`ChangesetLog::durable_end`] unchanged until
  /// [`ChangesetLog::sync`] completes. Runs the exact same pre-`SLCC` completeness and `Texts`
  /// validation as [`ChangesetLog::commit_open`].
  pub fn commit_open_buffered(&mut self) -> Result<Located, LogError> {
    self.commit_open_with(SyncPolicy::Buffered)
  }

  /// Unified commit helper for [`ChangesetLog::commit_open`] and
  /// [`ChangesetLog::commit_open_buffered`].
  fn commit_open_with(&mut self, policy: SyncPolicy) -> Result<Located, LogError> {
    self
      .commit_open_checked_with(policy, |_, _| Ok::<(), LogError>(()), |()| Ok(()))
      .map(|(located, ())| located)
  }

  /// The single unified commit path for synchronous and buffered commits
  /// ([`Appending::commit`], [`Appending::commit_buffered`], [`crate::store::Store::commit_landing`],
  /// [`crate::store::Store::commit_landing_buffered`], [`ChangesetLog::commit_open`], and
  /// [`ChangesetLog::commit_open_buffered`]): closes the open section and decodes every `Texts`
  /// section, invokes `check` before writing `SLCC`, abandons cleanly on any refusal, and writes
  /// the `SLCC` trailer according to `policy`.
  pub(crate) fn commit_open_checked_with<E: From<LogError>, T>(
    &mut self,
    policy: SyncPolicy,
    check: impl FnOnce(PreCommit<'_, F>, Vec<crate::texts::TextEntry>) -> Result<T, E>,
    abandon: impl FnOnce(T) -> Result<(), E>,
  ) -> Result<(Located, T), E> {
    let (located, texts) = match self.preview() {
      Ok(previewed) => previewed,
      Err(error) => {
        self.abandon_open();
        return Err(error.into());
      }
    };
    let sections = self.open.as_ref().map_or(&[] as &[Section], |record| {
      record.closed_sections.as_slice()
    });
    let checked = check(
      PreCommit {
        file: &self.file,
        end: self.end,
        seal: &self.seal.0,
        located: &located,
        sections,
      },
      texts,
    );
    let approved = match checked {
      Ok(approved) => approved,
      Err(error) => {
        self.abandon_open();
        return Err(error);
      }
    };
    match self.write_commit(located, policy) {
      Ok(located) => Ok((located, approved)),
      Err(error) => {
        abandon(approved)?;
        Err(error.into())
      }
    }
  }

  /// Lets every record committed since the log was last flushed go, `first` the first of them: the
  /// flush they shared was refused, or is never made. Their landers are refused, so none may ever be
  /// read back: not by a later [`Self::sync`], not by the store's closing one, and not by a recovery of
  /// whatever part of them a failed flush did write (Rebello et al., ATC 2020). What a landing refused
  /// after the last of them left past it goes with them.
  pub(crate) fn abandon_group(&mut self, first: &Located) {
    let buffered = self.buffered_end();
    let tail_end = self.file.len().unwrap_or(buffered).max(buffered);
    self.owe_tail(first, tail_end);
  }

  /// Lets the last record, `refused`, go though its flush was made: its rows were refused after it, and
  /// its lander with them. The log ends again where the record before it, `before`, does.
  pub(crate) fn take_back_last(&mut self, refused: &Located, before: LogAnchor) {
    // The sync-proof fence after the record goes with it.
    let fence_bytes = u64::try_from(SYNC_FENCE_BYTES).unwrap_or(u64::MAX);
    let tail_end = self.end.saturating_add(fence_bytes);
    self.end = refused.offset;
    self.last_anchor = Some(before);
    self.last_identity_prefix = before.identity_prefix;
    self.owe_tail(refused, tail_end);
  }

  /// Ends the log before `first`, whose bytes and those after it up to `tail_end` are let go: `first`
  /// is reopened as the unwritten tail, at which a recovery stops, and that mark is flushed alone at
  /// once. The bytes are then stale ([`TailState::Stale`]), zeroed durably before the next append.
  ///
  /// A refusal here is logged, not returned, since the landers are owed the one that brought them here:
  /// the log then stays in [`SyncState::TailOwed`], and whatever comes next settles it first or is
  /// refused.
  fn owe_tail(&mut self, first: &Located, tail_end: u64) {
    self.tail_state = TailState::Stale { tail_end };
    self.sync_state = SyncState::TailOwed {
      tail: AbandonedTail::of_committed(first),
    };
    if let Err(error) = self.settle_tail() {
      slates_machine::log_line!(
        "slates-store: refused landings at offset {} are not yet neutralized on the device ({error}); the log takes nothing until they are",
        first.offset
      );
    }
  }

  /// Makes the mark at which a recovery stops before refused records durable, where that is still owed
  /// ([`SyncState::TailOwed`]); refused, it is owed still.
  fn settle_tail(&mut self) -> Result<(), LogError> {
    let SyncState::TailOwed { tail } = self.sync_state else {
      return Ok(());
    };
    self.write_abandoned_tail(tail)?;
    self.flush_buffered()?;
    self.sync_barriers = self.sync_barriers.saturating_add(1);
    self.sync_state = SyncState::Synced;
    Ok(())
  }

  /// Executes one durable flush barrier (`sync_data`: `F_FULLFSYNC` on macOS, `fdatasync` on
  /// Linux, `FlushFileBuffers` on Windows) covering every buffered record written since the last
  /// barrier, advancing [`ChangesetLog::durable_end`] (`end`) to [`ChangesetLog::buffered_end`]
  /// and returning the new durable end offset.
  ///
  /// Once `sync_data` returns (and when no neutralized trailing commit occupies `target_end`),
  /// appends a best-effort [`SYNC_FENCE_BYTES`]-byte authenticated `SLSF` sync-proof fence marker
  /// at `target_end` without advancing `end` or issuing a second flush: if a single-bit media fault
  /// later strikes inside the tail buffered batch before any subsequent record lands, recovery
  /// verifies the `SLSF` marker and preserves healthy trailing records; the next record cleanly
  /// overwrites `SLSF` at `target_end`.
  ///
  /// Idempotent when already synced with a clean tail — at EOF, with an optional bound `SLSF`
  /// fence at `end` followed by zero bytes to EOF, or with an already-zeroed `[end, len)` —
  /// executing zero flush syscalls; if recovery stopped below EOF leaving stale non-zero trailing
  /// bytes, clears `[end, tail_end)` durably once, and where refused records' going is still owed
  /// ([`SyncState::TailOwed`]), makes it durable before that. Refused while
  /// a record is open. After a failed flush (Rebello et al., ATC 2020), a retry re-verifies every
  /// buffered record in `[durable_end, buffered_end)` against `(offset, seal)` and re-writes those
  /// pages dirty in bounded chunks before calling `sync_data`, failing closed if any page was lost.
  pub fn sync(&mut self) -> Result<u64, LogError> {
    if self.open.is_some() {
      return Err(LogError::OutOfOrder("a sync with a record open"));
    }
    let (target_end, target_anchor, abandoned_tail) = match self.sync_state {
      SyncState::Synced | SyncState::TailOwed { .. } => {
        self.settle_tail()?;
        self.clear_stale_tail()?;
        return Ok(self.end);
      }
      SyncState::Buffered { end, last_anchor } => (end, last_anchor, None),
      SyncState::SyncFailed {
        end,
        last_anchor,
        abandoned_tail,
      } => {
        reverify_and_redirty_span(&self.file, (self.end, end), &self.seal.0)?;
        if let Some(tail) = abandoned_tail {
          self.write_abandoned_tail(tail)?;
        }
        (end, last_anchor, abandoned_tail)
      }
    };
    if let Err(error) = self.flush_buffered() {
      self.sync_state = SyncState::SyncFailed {
        end: target_end,
        last_anchor: target_anchor,
        abandoned_tail,
      };
      return Err(error.into());
    }
    self.sync_barriers = self.sync_barriers.saturating_add(1);
    self.end = target_end;
    self.last_anchor = Some(target_anchor);
    self.last_identity_prefix = target_anchor.identity_prefix;
    self.sync_state = SyncState::Synced;
    if abandoned_tail.is_none() {
      self.write_sync_fence(target_end, target_anchor.identity_prefix);
    }
    Ok(self.end)
  }

  /// Writes the best-effort [`SYNC_FENCE_BYTES`]-byte authenticated `SLSF` sync-proof marker at
  /// `offset` after `sync_data` has already persisted `[0, offset)`. Logs and ignores any write
  /// failure because the synced records are already durable on media.
  fn write_sync_fence(&self, offset: u64, prev_identity_prefix: [u8; PREV_ID_BYTES]) {
    let fence = encode_sync_fence(offset, prev_identity_prefix, &self.seal.0);
    if let Err(error) = self.file.write_all_at(&fence, offset) {
      slates_machine::log_line!(
        "slates-store: failed to write sync-proof fence at offset {offset} ({error})"
      );
    }
  }

  /// Durably zeroes any stale bytes in `[self.end, tail_end)` left past a recovery cut or by refused
  /// records before the next append or sync, preserving [`TailState::Stale`] on any write or flush
  /// error so retries re-zero and re-sync before any new record can land over stale bytes.
  ///
  /// Where the bytes begin with the mark a recovery stops at, the mark goes last, after a flush of the
  /// rest: were it gone first, a power cut would leave a taken-back record's sync-proof fence
  /// ([`Self::take_back_last`]) for the next recovery to read as the loss of a durable record.
  fn clear_stale_tail(&mut self) -> Result<(), LogError> {
    let TailState::Stale { tail_end } = self.tail_state else {
      return Ok(());
    };
    if tail_end > self.end {
      let mark_end = unwritten_mark_end(&self.file, (self.end, tail_end), &self.seal.0)?;
      self.zero_durably((mark_end, tail_end))?;
      self.zero_durably((self.end, mark_end))?;
    }
    self.tail_state = TailState::Clean;
    Ok(())
  }

  /// Zeroes `span` and flushes it; an empty one needs neither.
  fn zero_durably(&mut self, span: (u64, u64)) -> Result<(), LogError> {
    if span.0 >= span.1 {
      return Ok(());
    }
    zero_span(&self.file, span)?;
    self.flush_buffered()?;
    self.sync_barriers = self.sync_barriers.saturating_add(1);
    Ok(())
  }

  /// The open record checked whole, its `Texts` sections decoded and its last section closed ([`Self::preview_open`]):
  /// what it will commit, and its entries.
  fn preview(&mut self) -> Result<(Located, Vec<crate::texts::TextEntry>), LogError> {
    let header = self.check_open_ready()?;
    let texts = self.open.as_ref().map_or_else(
      || Ok(Vec::new()),
      |record| decode_texts_sections(&record.texts),
    )?;
    let located = self.preview_open(header)?;
    Ok((located, texts))
  }

  /// Closes the open record's last section and answers what committing it will: its offset, identity and length,
  /// with no flush timed yet. Nothing is committed: the trailer is not written.
  fn preview_open(&mut self, header: Header) -> Result<Located, LogError> {
    self.close_section()?;
    let record = self
      .open
      .as_ref()
      .ok_or(LogError::OutOfOrder("a commit with no record open"))?;
    let past = offset_after(record.at, TRAILER_BYTES)?;
    let located = Located {
      offset: record.start,
      header,
      identity: record.identity.finalize()?,
      len: past.checked_sub(record.start).ok_or(LogError::TooLarge)?,
      flush_ns: 0,
      durable_end_at_write: record.chain.durable_end_at_write,
      prev_identity_prefix: record.chain.prev_identity_prefix,
    };
    Ok(located)
  }

  /// Writes the checked open record's trailer for `located`, then either buffers (`SyncPolicy::Buffered`)
  /// or flushes (`SyncPolicy::Sync`) and advances the log cursors accordingly. When a `SyncPolicy::Sync`
  /// commit closes pending buffered records (`record.chain.durable_end_at_write < record.start`), it
  /// appends the best-effort [`SYNC_FENCE_BYTES`]-byte authenticated `SLSF` sync-proof fence at `past`
  /// with zero extra flush barriers, matching [`ChangesetLog::sync`]. A refused trailer write lets the
  /// record go ([`Self::abandon_record`]): the commit is refused, so the record must read uncommitted
  /// whatever part of the trailer reached the file. On a refused flush while [`SyncState::Synced`], the
  /// trailer reached the file and may already be durable so the first section's closed head stays as
  /// written (A-946 R22). On a refused flush while [`SyncState::Buffered`], the refused synchronous
  /// record past `end` is neutralized as an authenticated `UnwrittenTail` and recorded in
  /// [`SyncState::SyncFailed`] so [`ChangesetLog::sync`] durably invalidates it alongside
  /// `[durable_end, end)` and never resurrects the failed commit.
  fn write_commit(
    &mut self,
    mut located: Located,
    policy: SyncPolicy,
  ) -> Result<Located, LogError> {
    let record = self
      .open
      .take()
      .ok_or(LogError::OutOfOrder("a commit with no record open"))?;
    let mut trailer = [0u8; TRAILER_BYTES];
    encode_trailer(&located.identity, located.len, &mut trailer);
    let written = offset_after(record.at, TRAILER_BYTES).and_then(|past| {
      self.file.write_all_at(&trailer, record.at)?;
      Ok(past)
    });
    let past = match written {
      Ok(past) => past,
      Err(error) => {
        self.abandon_record(&record);
        return Err(error);
      }
    };
    let anchor = LogAnchor::from_located(&located);
    match policy {
      SyncPolicy::Buffered => {
        self.sync_state = SyncState::Buffered {
          end: past,
          last_anchor: anchor,
        };
        Ok(located)
      }
      SyncPolicy::Sync => {
        let flushing = slates_machine::clock::monotonic_ns();
        if let Err(error) = self.file.sync_data() {
          self.note_failed_sync_commit(&record);
          return Err(error.into());
        }
        located.flush_ns = slates_machine::clock::monotonic_ns().saturating_sub(flushing);
        self.sync_barriers = self.sync_barriers.saturating_add(1);
        self.end = past;
        self.last_anchor = Some(anchor);
        self.last_identity_prefix = anchor.identity_prefix;
        self.sync_state = SyncState::Synced;
        if record.chain.durable_end_at_write < record.start {
          self.write_sync_fence(past, anchor.identity_prefix);
        }
        Ok(located)
      }
    }
  }

  /// Transitions a buffered log to [`SyncState::SyncFailed`] when a trailing synchronous commit's
  /// `sync_data` fails, writing an authenticated `UnwrittenTail` marker over `record`'s header
  /// and first section head and recording it so [`ChangesetLog::sync`] re-writes and flushes it.
  fn note_failed_sync_commit(&mut self, record: &OpenRecord) {
    let SyncState::Buffered { end, last_anchor } = self.sync_state else {
      return;
    };
    let tail = abandoned_tail_for(record);
    if let Err(mark_error) = self.write_abandoned_tail(tail) {
      slates_machine::log_line!(
        "slates-store: failed to neutralize refused sync commit at offset {} ({mark_error})",
        tail.start
      );
    }
    self.sync_state = SyncState::SyncFailed {
      end,
      last_anchor,
      abandoned_tail: Some(tail),
    };
  }

  /// Writes `tail`'s normalized `(start, seal)` header (`sections >= 1`) followed immediately by an
  /// authenticated [`UNWRITTEN_TAIL_LEN`] open-section head so recovery stops cleanly at
  /// `tail.start` even if `record`'s `SLCC` trailer reached media during a failed flush.
  fn write_abandoned_tail(&self, tail: AbandonedTail) -> Result<(), LogError> {
    let head_at = offset_after(tail.start, HEADER_BYTES)?;
    let mut header_bytes = [0u8; HEADER_BYTES];
    encode_header(
      &tail.header,
      tail.chain,
      tail.start,
      &self.seal.0,
      &mut header_bytes,
    );
    let mut open_head = [0u8; SECTION_HEAD_BYTES];
    encode_open_section_head(
      tail.first_kind,
      UNWRITTEN_TAIL_LEN,
      head_at,
      &self.seal.0,
      &mut open_head,
    );
    let mut marker = [0u8; UNWRITTEN_MARK_BYTES];
    put_bytes(&mut marker, 0, &header_bytes);
    put_bytes(&mut marker, HEADER_BYTES, &open_head);
    self.file.write_all_at(&marker, tail.start)?;
    Ok(())
  }

  /// Lets the open record go uncommitted: the log's end stays where it was, and the next record overwrites its bytes.
  ///
  /// The record is reopened in place as the unwritten tail (`abandon_record`), so the next open passes it in one
  /// step rather than reading and hashing every section closed before the refusal, however many there were and whatever
  /// an earlier, longer record left past it (A-946 R21, R22). A failed write-back costs only that read, and is logged,
  /// not returned: a caller letting a refused record go is owed that refusal.
  pub fn abandon_open(&mut self) {
    if let Some(record) = self.open.take() {
      self.abandon_record(&record);
    }
  }

  /// Writes `record`'s first section head back open, declaring [`UNWRITTEN_TAIL_LEN`], over whatever head it held
  /// (closed by a later section's start, by a commit's preview, or left by an earlier, longer record that started at the
  /// same offset). A record with no section begun is given one when the file runs past its header: its header is
  /// rewritten to name one section if it named none (a recovery reads a section-less record's trailer straight after
  /// its header, and found an earlier record's bytes there, A-946 R22), and its first head is written open as a payload
  /// section's. A file that ends at the header leaves nothing to pass. Every refusal is logged, never returned.
  fn abandon_record(&mut self, record: &OpenRecord) {
    let Ok(head_at) = offset_after(record.start, HEADER_BYTES) else {
      return;
    };
    let begun = record
      .closed_sections
      .first()
      .map(|section| section.kind)
      .or_else(|| record.section.map(|section| section.kind));
    let reopened = match begun {
      Some(kind) => self.write_open_head(kind, head_at),
      None => self.reopen_unbegun(record, head_at),
    };
    if let Err(error) = reopened {
      slates_machine::log_line!(
        "slates-store: a let-go record at offset {} was not reopened as the unwritten tail ({error})",
        record.start
      );
    }
  }

  /// Reopens a let-go record that began no section, when the file holds bytes past its header: a header that named no
  /// section rewritten to name one, then that section's head written open ([`Self::write_open_head`]).
  fn reopen_unbegun(&mut self, record: &OpenRecord, head_at: u64) -> Result<(), DiskError> {
    if self.file.len()? <= head_at {
      return Ok(());
    }
    if record.header.sections == 0 {
      let mut header = record.header;
      header.sections = 1;
      let mut bytes = [0u8; HEADER_BYTES];
      encode_header(
        &header,
        record.chain,
        record.start,
        &self.seal.0,
        &mut bytes,
      );
      self.file.write_all_at(&bytes, record.start)?;
    }
    self.write_open_head(SectionKind::Payload, head_at)
  }

  /// Writes an open head of `kind` declaring [`UNWRITTEN_TAIL_LEN`] at `head_at`, a let-go record's first section head.
  fn write_open_head(&mut self, kind: SectionKind, head_at: u64) -> Result<(), DiskError> {
    let mut open = [0u8; SECTION_HEAD_BYTES];
    encode_open_section_head(kind, UNWRITTEN_TAIL_LEN, head_at, &self.seal.0, &mut open);
    self.file.write_all_at(&open, head_at)
  }

  /// The sections of the committed record `located`, in order.
  pub fn sections(&self, located: &Located) -> Result<Vec<Section>, LogError> {
    sections_in(&self.file, located, &self.seal.0)
  }

  /// The header of the committed record at `offset` (a row's offset): read and its CRC checked.
  pub fn header_at(&self, offset: u64) -> Result<Header, LogError> {
    header_in(&self.file, offset, self.end, &self.seal.0)
  }

  /// Reads `buf.len()` bytes of the log from `offset` (inside a committed record's section, by its [`Section`]).
  pub fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), LogError> {
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
    if offset < preamble_len {
      return Err(LogError::Corrupt("a read inside the store seal preamble"));
    }
    let past = offset_after(offset, buf.len())?;
    if past > self.end {
      return Err(LogError::Corrupt("a read past the committed records"));
    }
    let began = slates_machine::clock::monotonic_ns();
    let read = self.file.read_exact_at(buf, offset);
    let took = slates_machine::clock::monotonic_ns().saturating_sub(began);
    self.read_ns.set(self.read_ns.get().saturating_add(took));
    read?;
    Ok(())
  }

  /// The nanoseconds its reads of committed records have taken so far ([`ChangesetLog::read_at`]).
  pub fn read_ns(&self) -> u64 {
    self.read_ns.get()
  }
}

/// A record being appended in one borrow of the log: its sections written in order, its commit the last step
/// ([`Appending::commit`]). Any `SectionKind::Texts` sections are buffered with bounded exact reservation and
/// validated before the `SLCC` trailer is written, so an undecodable `Texts` section is refused without advancing the
/// log's end. Dropped before its commit, it lets the record go and leaves the log's end where it was.
#[derive(Debug)]
pub struct Appending<'a, F: BlockFile> {
  log: &'a mut ChangesetLog<F>,
}

#[derive(Debug, Clone, Copy)]
struct OpenSection {
  head: u64,
  kind: SectionKind,
  len: u64,
  done: u64,
  crc: u32,
}

/// Reserves an exact buffer for a `SectionKind::Texts` section of `len` bytes before its first
/// byte reaches disk ([`ChangesetLog::open_section`]), so the section is decoded by
/// [`decode_texts_sections`] before its record's `SLCC` trailer is written.
fn reserve_texts_section(kind: SectionKind, len: u64) -> Result<Option<Vec<u8>>, LogError> {
  if kind != SectionKind::Texts {
    return Ok(None);
  }
  let cap = usize::try_from(len).map_err(|_| LogError::TooLarge)?;
  let mut buf = Vec::new();
  buf.try_reserve_exact(cap).map_err(|_| LogError::TooLarge)?;
  Ok(Some(buf))
}

/// Decodes the buffered `SectionKind::Texts` sections of one record, in section order, into one
/// flat ordinal sequence that `u32` ordinals can index, refusing
/// `Corrupt("an invalid texts section")` before the record's `SLCC` trailer is written.
fn decode_texts_sections(sections: &[Vec<u8>]) -> Result<Vec<crate::texts::TextEntry>, LogError> {
  let mut combined = Vec::new();
  for raw in sections {
    let mut entries =
      crate::texts::decode(raw).map_err(|_| LogError::Corrupt("an invalid texts section"))?;
    combined.append(&mut entries);
  }
  if combined
    .len()
    .checked_sub(1)
    .is_some_and(|last| u32::try_from(last).is_err())
  {
    return Err(LogError::Corrupt("an invalid texts section"));
  }
  Ok(combined)
}

impl<F: BlockFile> Appending<'_, F> {
  /// Begins the next section, `len` bytes of `kind`; its bytes follow through [`Appending::piece`].
  pub fn section(&mut self, kind: SectionKind, len: u64) -> Result<(), LogError> {
    self.log.open_section(kind, len)
  }

  /// Writes the next `bytes` of the open section.
  pub fn piece(&mut self, bytes: &[u8]) -> Result<(), LogError> {
    self.log.open_piece(bytes)
  }

  /// Commits the record ([`ChangesetLog::commit_open`]); an undecodable `Texts` section lets it go
  /// without writing `SLCC` or advancing the log's end.
  pub fn commit(self) -> Result<Located, LogError> {
    self.log.commit_open()
  }

  /// Commits the record's sealed `SLCC` trailer without calling `sync_data`
  /// ([`ChangesetLog::commit_open_buffered`]); call [`ChangesetLog::sync`] to make buffered
  /// records durable.
  pub fn commit_buffered(self) -> Result<Located, LogError> {
    self.log.commit_open_buffered()
  }
}

/// Extracts the normalized [`AbandonedTail`] metadata needed to neutralize `record` on disk.
fn abandoned_tail_for(record: &OpenRecord) -> AbandonedTail {
  let mut header = record.header;
  if header.sections == 0 {
    header.sections = 1;
  }
  let first_kind = record
    .closed_sections
    .first()
    .map(|section| section.kind)
    .or_else(|| record.section.map(|section| section.kind))
    .unwrap_or(SectionKind::Payload);
  AbandonedTail {
    start: record.start,
    header,
    chain: record.chain,
    first_kind,
  }
}

/// Walks every contiguous sealed record in `[from, end)` against `(offset, seal)` in one linear
/// pass (no skipped spans), invoking `each` for every verified record and refusing `corrupt_msg`
/// if any page is missing or fails verification.
fn visit_contiguous_span<F: BlockFile>(
  file: &F,
  (from, end): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  buffer: &mut Vec<u8>,
  corrupt_msg: &'static str,
  mut each: impl FnMut(Located),
) -> Result<(), LogError> {
  if file.len()? < end {
    return Err(LogError::Corrupt(corrupt_msg));
  }
  let mut cursor = from;
  let mut budget = ResyncBudget::for_span(from, end)?;
  while cursor < end {
    match verify_at(file, (cursor, end), seal, &mut budget, buffer)? {
      Verify::Valid(located) if located.end() > cursor && located.end() <= end => {
        cursor = located.end();
        each(located);
      }
      _ => return Err(LogError::Corrupt(corrupt_msg)),
    }
  }
  Ok(())
}

/// Verifies and collects every contiguous sealed record in `[from, end)` against `(offset, seal)`
/// without mutating the log (used by `Store` to reconcile records committed via
/// [`Appending::commit_buffered`] with its `PendingBuffered` queue).
pub(crate) fn collect_committed_span<F: BlockFile>(
  file: &F,
  span: (u64, u64),
  seal: &[u8; SEAL_BYTES],
) -> Result<Vec<Located>, LogError> {
  let mut buffer = Vec::new();
  let mut found = Vec::new();
  visit_contiguous_span(
    file,
    span,
    seal,
    &mut buffer,
    "an untracked buffered span is corrupt",
    |located| found.push(located),
  )?;
  Ok(found)
}

/// Verifies every contiguous sealed record in `[from, end)` against `(offset, seal)` in one linear
/// pass (no skipped spans), refusing if any page was lost or corrupted after a prior failed flush.
fn verify_buffered_span<F: BlockFile>(
  file: &F,
  span: (u64, u64),
  seal: &[u8; SEAL_BYTES],
  buffer: &mut Vec<u8>,
) -> Result<(), LogError> {
  visit_contiguous_span(
    file,
    span,
    seal,
    buffer,
    "a failed sync lost buffered pages",
    |_| {},
  )
}

/// Where the mark a recovery stops at ends, when `[offset, end)` begins with one
/// ([`UNWRITTEN_MARK_BYTES`]), or `offset` when it does not.
fn unwritten_mark_end<F: BlockFile>(
  file: &F,
  (offset, end): (u64, u64),
  seal: &[u8; SEAL_BYTES],
) -> Result<u64, LogError> {
  let Some(mark_end) = fits_after(offset, UNWRITTEN_MARK_BYTES, end)? else {
    return Ok(offset);
  };
  let head_at = offset_after(offset, HEADER_BYTES)?;
  let mut header = [0u8; HEADER_BYTES];
  file.read_exact_at(&mut header, offset)?;
  let mut open_head = [0u8; SECTION_HEAD_BYTES];
  file.read_exact_at(&mut open_head, head_at)?;
  let marked = decode_header_with_chain(&header, offset, seal).is_some()
    && decode_open_section_head(&open_head, head_at, seal).is_some();
  Ok(if marked { mark_end } else { offset })
}

/// Zeroes `[from, end)` in `file` in bounded [`VERIFY_PIECE`] chunks without heap allocation.
fn zero_span<F: BlockFile>(file: &F, (from, end): (u64, u64)) -> Result<(), LogError> {
  static ZEROS: [u8; VERIFY_PIECE] = [0u8; VERIFY_PIECE];
  let piece_cap = u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?;
  let mut at = from;
  while at < end {
    let take =
      usize::try_from(end.saturating_sub(at).min(piece_cap)).map_err(|_| LogError::TooLarge)?;
    let slice = ZEROS.get(..take).ok_or(LogError::TooLarge)?;
    file.write_all_at(slice, at)?;
    let step = u64::try_from(take).map_err(|_| LogError::TooLarge)?;
    at = at.checked_add(step).ok_or(LogError::TooLarge)?;
  }
  Ok(())
}

/// Re-writes `[from, end)` back to `file` in bounded [`VERIFY_PIECE`] chunks so every page in a
/// failed-sync span is marked dirty again before retrying `sync_data` (Rebello et al., ATC 2020).
fn redirty_span<F: BlockFile>(
  file: &F,
  (from, end): (u64, u64),
  buffer: &mut Vec<u8>,
) -> Result<(), LogError> {
  let piece_cap = u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?;
  let mut at = from;
  while at < end {
    let take =
      usize::try_from(end.saturating_sub(at).min(piece_cap)).map_err(|_| LogError::TooLarge)?;
    buffer.resize(take, 0);
    file.read_exact_at(buffer, at)?;
    file.write_all_at(buffer, at)?;
    let step = u64::try_from(take).map_err(|_| LogError::TooLarge)?;
    at = at.checked_add(step).ok_or(LogError::TooLarge)?;
  }
  Ok(())
}

/// Re-verifies every record in `[from, end)` and re-dirties every page before retrying `sync_data`
/// after a prior flush error (Rebello et al., ATC 2020).
fn reverify_and_redirty_span<F: BlockFile>(
  file: &F,
  span: (u64, u64),
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let mut buffer = Vec::new();
  verify_buffered_span(file, span, seal, &mut buffer)?;
  redirty_span(file, span, &mut buffer)
}

impl<F: BlockFile> Drop for Appending<'_, F> {
  fn drop(&mut self) {
    self.log.abandon_open();
  }
}

/// Reads the checked header, its authenticated [`RecordChain`], and its raw [`HEADER_BYTES`] bytes
/// at `offset` within `end`.
fn header_chain_bytes_in<F: BlockFile>(
  file: &F,
  offset: u64,
  end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(Header, RecordChain, [u8; HEADER_BYTES]), LogError> {
  if offset_after(offset, HEADER_BYTES)? > end {
    return Err(LogError::Corrupt("a header past the committed records"));
  }
  let mut head = [0u8; HEADER_BYTES];
  file.read_exact_at(&mut head, offset)?;
  let (header, chain) =
    decode_header_with_chain(&head, offset, seal).ok_or(LogError::Corrupt("a header"))?;
  Ok((header, chain, head))
}

/// Reads the checked header and its raw [`HEADER_BYTES`] bytes at `offset` within `end`.
fn header_bytes_in<F: BlockFile>(
  file: &F,
  offset: u64,
  end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(Header, [u8; HEADER_BYTES]), LogError> {
  header_chain_bytes_in(file, offset, end, seal).map(|(header, _, head)| (header, head))
}

/// Reads the checked header at a row's offset within the committed prefix ending at `end`.
pub(crate) fn header_in<F: BlockFile>(
  file: &F,
  offset: u64,
  end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<Header, LogError> {
  header_bytes_in(file, offset, end, seal).map(|(header, _)| header)
}

/// Reads and verifies the committed record's [`TRAILER_BYTES`]-byte `SLCC` trailer at the end of
/// `[located.offset, located.offset + located.len)` within `committed_end`, refusing
/// [`LogError::Corrupt`] if decoding fails or the trailer disagrees with `located.len` or
/// `located.identity`.
pub(crate) fn verify_trailer_in<F: BlockFile>(
  file: &F,
  committed_end: u64,
  located: &Located,
) -> Result<(), LogError> {
  if located.len < MIN_RECORD_BYTES {
    return Err(LogError::Corrupt("a record's length"));
  }
  let record_end = located
    .offset
    .checked_add(located.len)
    .ok_or(LogError::Corrupt("a record's length"))?;
  if record_end > committed_end {
    return Err(LogError::Corrupt("a record past the committed records"));
  }
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let header_bytes = u64::try_from(HEADER_BYTES).map_err(|_| LogError::TooLarge)?;
  let trailer_at = record_end
    .checked_sub(trailer_bytes)
    .filter(|at| *at >= located.offset.saturating_add(header_bytes))
    .ok_or(LogError::Corrupt("a record's trailer"))?;
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((identity, record_len)) = decode_trailer(&trailer) else {
    return Err(LogError::Corrupt("a record's trailer"));
  };
  if record_len != located.len || identity != located.identity {
    return Err(LogError::Corrupt("a record's trailer"));
  }
  Ok(())
}

/// Verifies that `[record_start, applied)` holds a valid `(record_start, seal)` header and closed
/// section heads framing cleanly to `applied - TRAILER_BYTES`.
fn verify_boundary_frame<F: BlockFile>(
  file: &F,
  (record_start, record_len, applied): (u64, u64, u64),
  identity: &[u8; IDENTITY],
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let (header, chain, _) = header_chain_bytes_in(file, record_start, applied, seal)?;
  let located = Located {
    offset: record_start,
    header,
    identity: *identity,
    len: record_len,
    flush_ns: 0,
    durable_end_at_write: chain.durable_end_at_write,
    prev_identity_prefix: chain.prev_identity_prefix,
  };
  let _ = sections_in(file, &located, seal)?;
  Ok(())
}

/// Checkpoint boundary hints supplied by `rows` to [`verify_record_boundary_at`].
#[derive(Clone, Copy, Default)]
pub(crate) struct BoundaryHint {
  /// The boundary record ending at `applied` (`(offset, len)`), from persisted `A` or a `C` row.
  pub(crate) row: Option<(u64, u64)>,
  /// Optional 32-byte record identity checked against an intact `SLCC` trailer (e.g., `Store::scrub`).
  pub(crate) row_identity: Option<[u8; IDENTITY]>,
  /// `(offset, end)` of the `C` row with the largest `end < applied`, if any.
  pub(crate) max_prior_row: Option<(u64, u64)>,
}

/// Refusal emitted whenever `applied` is not proven to end a committed record under `seal`.
fn not_boundary_error() -> LogError {
  LogError::Corrupt("a checkpoint offset not at a record boundary")
}

/// Maps any [`LogError::Corrupt`] into [`not_boundary_error`] while propagating I/O and overflow
/// errors directly.
fn corrupt_to_not_boundary(error: LogError) -> LogError {
  match error {
    LogError::Corrupt(_) => not_boundary_error(),
    other => other,
  }
}

/// Converts a boundary proof `Result` into `Ok(true)` on success, `Ok(false)` on
/// [`LogError::Corrupt`], and propagates I/O or overflow errors immediately.
fn boundary_proof_ok(result: Result<(), LogError>) -> Result<bool, LogError> {
  match result {
    Ok(()) => Ok(true),
    Err(LogError::Corrupt(_)) => Ok(false),
    Err(error) => Err(error),
  }
}

/// Walks `sections` closed `S_TAG`-authenticated section heads starting at `sections_start` within
/// `sections_end`, charging each read to `budget` and returning the offset immediately after the
/// final section body.
fn walk_record_sections_budgeted<F: BlockFile>(
  file: &F,
  (sections_start, sections_end): (u64, u64),
  sections: u16,
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<u64, LogError> {
  let mut at = sections_start;
  for _ in 0..sections {
    if !budget.take_section_head() {
      return Err(not_boundary_error());
    }
    let (_, next) =
      read_bounded_section(file, at, sections_end, seal).map_err(corrupt_to_not_boundary)?;
    at = next;
  }
  Ok(at)
}

/// Verifies an intermediate record's `SLCC` trailer at `[sec_end, next_record)` during
/// [`walk_sealed_frames_to`], returning `next_record` when `record_len == next_record - at` and at
/// least [`MIN_RECORD_BYTES`] remain before `target_end`.
fn verify_intermediate_trailer_budgeted<F: BlockFile>(
  file: &F,
  (at, sec_end, target_end): (u64, u64, u64),
  budget: &mut ResyncBudget,
) -> Result<u64, LogError> {
  let next_record = offset_after(sec_end, TRAILER_BYTES)?;
  if next_record
    .checked_add(MIN_RECORD_BYTES)
    .is_none_or(|min_end| min_end > target_end)
    || !budget.take_section_head()
  {
    return Err(not_boundary_error());
  }
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, sec_end)?;
  let Some((_, rec_len)) = decode_trailer(&trailer) else {
    return Err(not_boundary_error());
  };
  if next_record.checked_sub(at) != Some(rec_len) {
    return Err(not_boundary_error());
  }
  Ok(next_record)
}

/// Walks `header.sections` closed `S_TAG` heads from `at + HEADER_BYTES` within `sections_end`,
/// returning `Ok(None)` when the closed chain lands at exact `sections_end` or `Ok(Some(next_at))`
/// after verifying the intermediate `SLCC` trailer.
fn step_walk_decoded_frame<F: BlockFile>(
  file: &F,
  (at, sections_end, target_end): (u64, u64, u64),
  header: Header,
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<Option<u64>, LogError> {
  let sections_start = offset_after(at, HEADER_BYTES)?;
  let sec_end = walk_record_sections_budgeted(
    file,
    (sections_start, sections_end),
    header.sections,
    seal,
    budget,
  )?;
  if sec_end == sections_end {
    return Ok(None);
  }
  verify_intermediate_trailer_budgeted(file, (at, sec_end, target_end), budget).map(Some)
}

/// Advances one record frame at `at` during [`walk_sealed_frames_to`], returning `Ok(None)` when
/// its closed `S_TAG` sections land at exact `sections_end` or `Ok(Some(next_at))` after verifying
/// its intermediate `SLCC` trailer.
fn step_walk_sealed_frame<F: BlockFile>(
  file: &F,
  (at, sections_end, target_end): (u64, u64, u64),
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<Option<u64>, LogError> {
  if !at
    .checked_add(MIN_RECORD_BYTES)
    .is_some_and(|min_end| min_end <= target_end)
    || !budget.take_section_head()
  {
    return Err(not_boundary_error());
  }
  let header = header_in(file, at, target_end, seal).map_err(corrupt_to_not_boundary)?;
  step_walk_decoded_frame(file, (at, sections_end, target_end), header, seal, budget)
}

/// Outcome of walking contiguous seal-authenticated frames from an already-decoded header.
enum ContiguousWalk {
  /// A closed `S_TAG` chain landed at exact `sections_end`.
  ReachedTarget,
  /// Walking stopped at `end_at`: `candidate` when the first frame failed, or the start offset of
  /// the first failing frame after `>= 1` complete authentic frames.
  StoppedAt(u64),
}

/// Walks one already-decoded `(candidate, seal)` header and any following contiguous intact
/// records up to `sections_end`, returning [`ContiguousWalk::ReachedTarget`] when a closed `S_TAG`
/// chain lands at exact `sections_end` or [`ContiguousWalk::StoppedAt`] with the failing frame's
/// start offset so [`resync_walk_sealed_frames_to`] never re-walks already-verified frames.
fn walk_contiguous_from_decoded<F: BlockFile>(
  file: &F,
  (candidate, sections_end, target_end): (u64, u64, u64),
  header: Header,
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<ContiguousWalk, LogError> {
  let mut next = match step_walk_decoded_frame(
    file,
    (candidate, sections_end, target_end),
    header,
    seal,
    budget,
  ) {
    Ok(next) => next,
    Err(LogError::Corrupt(_)) => return Ok(ContiguousWalk::StoppedAt(candidate)),
    Err(error) => return Err(error),
  };
  while let Some(at) = next {
    match step_walk_sealed_frame(file, (at, sections_end, target_end), seal, budget) {
      Ok(advanced) => next = advanced,
      Err(LogError::Corrupt(_)) => return Ok(ContiguousWalk::StoppedAt(at)),
      Err(error) => return Err(error),
    }
  }
  Ok(ContiguousWalk::ReachedTarget)
}

/// Outcome of checking one [`MAGIC`] candidate inside [`probe_sealed_frame_chunk`].
enum CandidateProbe {
  /// Candidate bytes do not decode as an authentic `(candidate, seal)` header.
  NotHeader,
  /// An authentic `(candidate, seal)` header's closed `S_TAG` chain reached exact `sections_end`.
  Found,
  /// Contiguous walk stopped at `stopped_at`; resume scanning strictly after `stopped_at`.
  ResumeAfter(u64),
  /// The shared [`ResyncBudget`] ran out before completing the scan.
  BudgetExhausted,
}

/// Outcome of scanning one [`VERIFY_PIECE`] chunk in [`resync_walk_sealed_frames_to`].
enum FrameScanProbe {
  /// An authentic `(candidate, seal)` header's closed `S_TAG` chain reached exact `sections_end`.
  Found,
  /// Complete authentic frame(s) walked past the current chunk; resume monotonically at `next_scan`.
  JumpTo(u64),
  /// No matching frame starts in this chunk.
  Exhausted,
  /// The shared [`ResyncBudget`] ran out before completing the scan.
  BudgetExhausted,
}

/// Checks one in-memory [`MAGIC`] candidate during [`resync_walk_sealed_frames_to`], rejecting
/// non-matching headers without disk I/O and walking authentic `(candidate, seal)` frames under
/// `budget`.
fn probe_sealed_frame_candidate<F: BlockFile>(
  file: &F,
  (candidate, sections_end, target_end): (u64, u64, u64),
  head_slice: &[u8],
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<CandidateProbe, LogError> {
  let Ok(head_bytes): Result<[u8; HEADER_BYTES], _> = head_slice.try_into() else {
    return Ok(CandidateProbe::NotHeader);
  };
  let Some(header) = decode_header(&head_bytes, candidate, seal) else {
    return Ok(CandidateProbe::NotHeader);
  };
  if !budget.take_section_head() {
    return Ok(CandidateProbe::BudgetExhausted);
  }
  match walk_contiguous_from_decoded(
    file,
    (candidate, sections_end, target_end),
    header,
    seal,
    budget,
  )? {
    ContiguousWalk::ReachedTarget => Ok(CandidateProbe::Found),
    ContiguousWalk::StoppedAt(_) if budget.section_heads == 0 => {
      Ok(CandidateProbe::BudgetExhausted)
    }
    ContiguousWalk::StoppedAt(stopped_at) => Ok(CandidateProbe::ResumeAfter(stopped_at)),
  }
}

/// One in-bounds [`MAGIC`] candidate found in a [`VERIFY_PIECE`] scan chunk.
struct ChunkCandidate<'a> {
  at: usize,
  offset: u64,
  head: &'a [u8],
}

/// Finds the next in-bounds [`MAGIC`] candidate header slice in `chunk` at or after `pos`.
fn next_candidate_in_chunk(
  scan: u64,
  chunk: &[u8],
  pos: usize,
  target_end: u64,
) -> Result<Option<ChunkCandidate<'_>>, LogError> {
  let Some(at) = find_magic(chunk, pos) else {
    return Ok(None);
  };
  let Some(head) = chunk.get(at..at.saturating_add(HEADER_BYTES)) else {
    return Ok(None);
  };
  let offset = offset_after(scan, at)?;
  if !offset
    .checked_add(MIN_RECORD_BYTES)
    .is_some_and(|min_end| min_end <= target_end)
  {
    return Ok(None);
  }
  Ok(Some(ChunkCandidate { at, offset, head }))
}

/// Converts file offset `next_scan` into an index inside `chunk` when at least [`HEADER_BYTES`]
/// remain in `chunk`; otherwise returns `None` so the caller advances `ScanWindow` directly.
fn chunk_resume_pos(scan: u64, next_scan: u64, chunk_len: usize) -> Option<usize> {
  let rel = usize::try_from(next_scan.checked_sub(scan)?).ok()?;
  (rel.saturating_add(HEADER_BYTES) <= chunk_len).then_some(rel)
}

/// Probes [`MAGIC`] candidates in `chunk` (starting at `scan`) within
/// `[scan, target_end - MIN_RECORD_BYTES]` under `budget`, jumping strictly past any already-walked
/// contiguous chain so each intact frame is walked at most once.
fn probe_sealed_frame_chunk<F: BlockFile>(
  file: &F,
  (scan, sections_end, target_end): (u64, u64, u64),
  chunk: &[u8],
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<FrameScanProbe, LogError> {
  let mut pos = 0usize;
  while let Some(candidate) = next_candidate_in_chunk(scan, chunk, pos, target_end)? {
    match probe_sealed_frame_candidate(
      file,
      (candidate.offset, sections_end, target_end),
      candidate.head,
      seal,
      budget,
    )? {
      CandidateProbe::NotHeader => pos = candidate.at.saturating_add(1),
      CandidateProbe::Found => return Ok(FrameScanProbe::Found),
      CandidateProbe::BudgetExhausted => return Ok(FrameScanProbe::BudgetExhausted),
      CandidateProbe::ResumeAfter(stopped_at) => {
        let next_scan = stopped_at.saturating_add(1);
        let Some(next_pos) = chunk_resume_pos(scan, next_scan, chunk.len()) else {
          return Ok(FrameScanProbe::JumpTo(next_scan));
        };
        pos = next_pos;
      }
    }
  }
  Ok(FrameScanProbe::Exhausted)
}

/// Bounded monotonic [`ScanWindow`] fallback over `[scan_start, target_end - MIN_RECORD_BYTES]`
/// under `budget` when a prior `Verify::Broken` resync interrupts the zero-payload fast path in
/// [`walk_sealed_frames_to`]: walks each intact record at most once (`O(N)`) and succeeds only when
/// an authentic `(candidate, seal)` header's closed `S_TAG` chain lands at exact `sections_end`.
fn resync_walk_sealed_frames_to<F: BlockFile>(
  file: &F,
  (scan_start, sections_end, target_end): (u64, u64, u64),
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<(), LogError> {
  let overlap = u64::try_from(HEADER_OVERLAP).map_err(|_| LogError::TooLarge)?;
  let mut scan_window = ScanWindow::new();
  let mut scan = scan_start;
  while scan
    .checked_add(MIN_RECORD_BYTES)
    .is_some_and(|need| need <= target_end)
  {
    let chunk = scan_window.slice_at(file, scan, target_end)?;
    let read = u64::try_from(chunk.len()).map_err(|_| LogError::TooLarge)?;
    match probe_sealed_frame_chunk(file, (scan, sections_end, target_end), chunk, seal, budget)? {
      FrameScanProbe::Found => return Ok(()),
      FrameScanProbe::BudgetExhausted => return Err(not_boundary_error()),
      FrameScanProbe::JumpTo(next_scan) => {
        scan = scan.saturating_add(1).max(next_scan);
      }
      FrameScanProbe::Exhausted => {
        if scan.checked_add(read).is_none_or(|end| end >= target_end) {
          break;
        }
        let step = read.saturating_sub(overlap).max(1);
        scan = scan.checked_add(step).ok_or(LogError::TooLarge)?;
      }
    }
  }
  Err(not_boundary_error())
}

/// Walks one or more seal-authenticated records from `start` to `target_end` under [`ResyncBudget`]:
/// uses a zero-payload fast path (`step_walk_sealed_frame`) across contiguous intact records, and
/// if a prior `Verify::Broken` resync span interrupts the walk before `sections_end`, falls back
/// to a bounded monotonic [`ScanWindow`] scan over `[at + 1, target_end - MIN_RECORD_BYTES]` under
/// the same budget, succeeding only when an authentic `(cand, seal)` header's closed `S_TAG` chain
/// lands at exact `target_end - TRAILER_BYTES` (tolerating a damaged final `SLCC` trailer).
fn walk_sealed_frames_to<F: BlockFile>(
  file: &F,
  start: u64,
  target_end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  if !target_end
    .checked_sub(start)
    .is_some_and(|span| span >= MIN_RECORD_BYTES)
  {
    return Err(not_boundary_error());
  }
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let sections_end = target_end
    .checked_sub(trailer_bytes)
    .ok_or_else(not_boundary_error)?;
  let mut budget = ResyncBudget::for_span(start, target_end)?;
  let mut at = start;
  loop {
    match step_walk_sealed_frame(file, (at, sections_end, target_end), seal, &mut budget) {
      Ok(Some(next_at)) => at = next_at,
      Ok(None) => return Ok(()),
      Err(LogError::Corrupt(_)) => {
        return resync_walk_sealed_frames_to(
          file,
          (at.saturating_add(1), sections_end, target_end),
          seal,
          &mut budget,
        );
      }
      Err(error) => return Err(error),
    }
  }
}

/// Proves that a preceding intact seal-authenticated record ends cleanly at `boundary` (`> preamble_len`).
fn verify_preceding_record_ends_at<F: BlockFile>(
  file: &F,
  boundary: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let trailer_at = boundary
    .checked_sub(trailer_bytes)
    .filter(|at| *at >= preamble_len)
    .ok_or_else(not_boundary_error)?;
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((prev_id, prev_len)) = decode_trailer(&trailer) else {
    return Err(not_boundary_error());
  };
  let Some(prev_start) = boundary
    .checked_sub(prev_len)
    .filter(|start| prev_len >= MIN_RECORD_BYTES && *start >= preamble_len)
  else {
    return Err(not_boundary_error());
  };
  verify_boundary_frame(file, (prev_start, prev_len, boundary), &prev_id, seal)
    .map_err(corrupt_to_not_boundary)
}

/// Proves that `record_start` ends a preceding record whose `SLCS` header was damaged (for example,
/// skipped during an earlier recovery) while its `SLCC` trailer and closed `S_TAG` section chain
/// remain intact (`prev_len > MIN_RECORD_BYTES`).
fn verify_preceding_damaged_header_record<F: BlockFile>(
  file: &F,
  record_start: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let trailer_at = record_start
    .checked_sub(trailer_bytes)
    .filter(|at| *at >= preamble_len)
    .ok_or_else(not_boundary_error)?;
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((_, prev_len)) = decode_trailer(&trailer) else {
    return Err(not_boundary_error());
  };
  let Some(prev_start) = record_start
    .checked_sub(prev_len)
    .filter(|start| prev_len > MIN_RECORD_BYTES && *start >= preamble_len)
  else {
    return Err(not_boundary_error());
  };
  let sections_start = offset_after(prev_start, HEADER_BYTES)?;
  verify_closed_sections_exact(file, sections_start, trailer_at, seal)
}

/// Proves that `record_start` ends a preceding record whose closed section head was damaged (for
/// example, skipped during an earlier recovery) while its `(prev_start, seal)` `SLCS` header and
/// `SLCC` trailer remain intact, authenticating it via 256-bit keyed BLAKE3 `prev_id`.
fn verify_preceding_damaged_section_record<F: BlockFile>(
  file: &F,
  record_start: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let trailer_at = record_start
    .checked_sub(trailer_bytes)
    .filter(|at| *at >= preamble_len)
    .ok_or_else(not_boundary_error)?;
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((prev_id, prev_len)) = decode_trailer(&trailer) else {
    return Err(not_boundary_error());
  };
  let Some(prev_start) = record_start
    .checked_sub(prev_len)
    .filter(|start| prev_len > MIN_RECORD_BYTES && *start >= preamble_len)
  else {
    return Err(not_boundary_error());
  };
  if !hint
    .max_prior_row
    .is_none_or(|(ps, pe)| (pe == record_start && prev_start == ps) || prev_start >= pe)
  {
    return Err(not_boundary_error());
  }
  let (prev_hdr, prev_hdr_bytes) =
    header_bytes_in(file, prev_start, record_start, seal).map_err(corrupt_to_not_boundary)?;
  verify_damaged_closed_section_authenticated(
    file,
    (prev_start, record_start),
    (prev_hdr, &prev_hdr_bytes),
    &prev_id,
    seal,
  )
}

/// Proves that `record_start` ends a preceding record whose `SLCC` trailer was damaged (such as a
/// contiguous boundary-spanning fault hitting the preceding trailer and current header) by framing
/// from `hint.max_prior_row` (in O(1) when it ends at `record_start`, or via
/// [`walk_sealed_frames_to`] across intermediate dead or resynced records) or from `preamble_len`.
fn verify_preceding_damaged_trailer_record<F: BlockFile>(
  file: &F,
  record_start: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  let Some((prior_start, prior_end)) = hint.max_prior_row else {
    return walk_sealed_frames_to(file, preamble_len, record_start, seal);
  };
  if prior_end < preamble_len || prior_end > record_start {
    return Err(not_boundary_error());
  }
  if prior_end < record_start {
    return walk_sealed_frames_to(file, prior_end, record_start, seal);
  }
  let Some(prior_len) = prior_end
    .checked_sub(prior_start)
    .filter(|len| *len >= MIN_RECORD_BYTES && prior_start >= preamble_len)
  else {
    return Err(not_boundary_error());
  };
  verify_boundary_frame(
    file,
    (prior_start, prior_len, record_start),
    &[0u8; IDENTITY],
    seal,
  )
  .map_err(corrupt_to_not_boundary)
}

/// Proves that `record_start` (`> preamble_len`) sits at a genuine preceding record boundary:
/// accepts an intact preceding record (O(1) fast path), a preceding header-damaged record with an
/// intact `SLCC` trailer and closed `S_TAG` section chain, a preceding closed-section-head-damaged
/// record authenticated via 256-bit keyed BLAKE3 `prev_id`, or a preceding trailer-damaged /
/// boundary-spanning-fault record framed from `hint.max_prior_row` or `preamble_len`.
fn verify_preceding_record_boundary<F: BlockFile>(
  file: &F,
  record_start: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  if boundary_proof_ok(verify_preceding_record_ends_at(
    file,
    record_start,
    preamble_len,
    seal,
  ))? {
    return Ok(());
  }
  if boundary_proof_ok(verify_preceding_damaged_header_record(
    file,
    record_start,
    preamble_len,
    seal,
  ))? {
    return Ok(());
  }
  if boundary_proof_ok(verify_preceding_damaged_section_record(
    file,
    record_start,
    preamble_len,
    seal,
    hint,
  ))? {
    return Ok(());
  }
  if boundary_proof_ok(verify_preceding_damaged_trailer_record(
    file,
    record_start,
    preamble_len,
    seal,
    hint,
  ))? {
    return Ok(());
  }
  Err(not_boundary_error())
}

/// Walks closed `S_TAG`-authenticated section heads from `sections_start`, accepting only when the
/// chain ends at `sections_end` within `u16::MAX` heads (for a boundary record whose `SLCS` header
/// suffered a post-checkpoint media fault).
fn verify_closed_sections_exact<F: BlockFile>(
  file: &F,
  sections_start: u64,
  sections_end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let mut at = sections_start;
  for _ in 0..u16::MAX {
    if at == sections_end {
      return Ok(());
    }
    match read_bounded_section(file, at, sections_end, seal) {
      Ok((_, next)) => at = next,
      Err(LogError::Corrupt(_)) => return Err(not_boundary_error()),
      Err(error) => return Err(error),
    }
  }
  if at == sections_end {
    Ok(())
  } else {
    Err(not_boundary_error())
  }
}

/// Intact prefix sections and location of the first damaged closed section head in a boundary
/// record whose `SLCS` header verified.
struct DamagedHead {
  prefix: Vec<Section>,
  damaged_idx: u16,
  body_at: u64,
  raw_len: u64,
}

/// Outcome of probing one section head inside [`find_first_damaged_section_head`].
enum DamagedSectionProbe {
  /// Closed `S_TAG`-authenticated head whose body fits within `sections_end`.
  Intact(Section, u64),
  /// Damaged non-open section head inside `[sections_start, sections_end)`.
  Damaged { body_at: u64, raw_len: u64 },
  /// Head runs past `sections_end`, decodes as an uncommitted open head, exceeds budget, or spans
  /// past `sections_end`.
  Invalid,
}

/// Probes one section head at `at` within `sections_end` under `budget`.
fn probe_damaged_section_head<F: BlockFile>(
  file: &F,
  (at, sections_end): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<DamagedSectionProbe, LogError> {
  let Some(body_at) = fits_after(at, SECTION_HEAD_BYTES, sections_end)? else {
    return Ok(DamagedSectionProbe::Invalid);
  };
  if !budget.take_section_head() {
    return Ok(DamagedSectionProbe::Invalid);
  }
  let mut head = [0u8; SECTION_HEAD_BYTES];
  file.read_exact_at(&mut head, at)?;
  if decode_open_section_head(&head, at, seal).is_some() {
    return Ok(DamagedSectionProbe::Invalid);
  }
  let Some((kind, len, crc)) = decode_section_head(&head, at, seal) else {
    let raw_len = get_u64(&head, S_LEN).ok_or_else(not_boundary_error)?;
    return Ok(DamagedSectionProbe::Damaged { body_at, raw_len });
  };
  let Some(next) = body_at.checked_add(len).filter(|end| *end <= sections_end) else {
    return Ok(DamagedSectionProbe::Invalid);
  };
  Ok(DamagedSectionProbe::Intact(
    Section {
      kind,
      offset: body_at,
      len,
      crc,
    },
    next,
  ))
}

/// Walks closed `S_TAG` section heads from `sections_start` until the first damaged non-open head
/// under `budget`, rejecting uncommitted open heads, sections spanning past `sections_end`, and
/// records whose heads all decoded cleanly.
fn find_first_damaged_section_head<F: BlockFile>(
  file: &F,
  (sections_start, sections_end): (u64, u64),
  sections: u16,
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
) -> Result<DamagedHead, LogError> {
  let mut prefix = Vec::new();
  let mut at = sections_start;
  for idx in 0..sections {
    match probe_damaged_section_head(file, (at, sections_end), seal, budget)? {
      DamagedSectionProbe::Intact(section, next) => {
        prefix.push(section);
        at = next;
      }
      DamagedSectionProbe::Damaged { body_at, raw_len } => {
        return Ok(DamagedHead {
          prefix,
          damaged_idx: idx,
          body_at,
          raw_len,
        });
      }
      DamagedSectionProbe::Invalid => return Err(not_boundary_error()),
    }
  }
  Err(not_boundary_error())
}

/// Derived: recovery budget for authenticating one boundary record whose closed section head is
/// damaged — `resync_section_budget(record_start, applied)` for distinct real section heads plus
/// `u64::BITS + 1` initial probe misses across `raw_len` and the `u64::BITS` single-bit `S_LEN`
/// flips (with [`SuffixMemo`] guaranteeing every distinct head offset is read from disk at most
/// once).
fn damaged_section_budget(record_start: u64, applied: u64) -> Result<ResyncBudget, LogError> {
  let mut budget = ResyncBudget::for_span(record_start, applied)?;
  let probe_misses = u64::from(u64::BITS).saturating_add(1);
  budget.section_heads = budget.section_heads.saturating_add(probe_misses);
  Ok(budget)
}

/// Returns `true` when at least `remaining_left` closed section heads fit in `[at, sections_end]`.
fn fits_remaining_heads(at: u64, remaining_left: u16, sections_end: u64) -> Result<bool, LogError> {
  let head_bytes = u64::try_from(SECTION_HEAD_BYTES).map_err(|_| LogError::TooLarge)?;
  Ok(
    at.checked_add(u64::from(remaining_left).saturating_mul(head_bytes))
      .is_some_and(|min_end| min_end <= sections_end),
  )
}

/// Bounded memoization cache over closed `S_TAG` section heads within
/// `[damaged.body_at, sections_end)` during [`verify_damaged_middle_section_authenticated`]:
/// every distinct head offset is read from disk and charged to [`ResyncBudget`] at most once across
/// all `1 + u64::BITS` length candidates, and one `Vec<Section>` buffer is reused across attempts.
struct SuffixMemo {
  /// Cached single-step closed `S_TAG` head decode at each probed offset (`None` = invalid head).
  heads: std::collections::BTreeMap<u64, Option<(Section, u64)>>,
  /// Cached exact closed `S_TAG` section count from an offset to `sections_end` (`None` = proven
  /// dead end that cannot reach `sections_end`).
  tail_counts: std::collections::BTreeMap<u64, Option<u16>>,
  /// Reusable suffix section buffer materialized only when a candidate matches `remaining` heads.
  suffix: Vec<Section>,
  /// Reusable offset walk stack used to backfill `tail_counts` on walk resolution.
  visited: Vec<u64>,
}

impl SuffixMemo {
  fn new() -> Self {
    Self {
      heads: std::collections::BTreeMap::new(),
      tail_counts: std::collections::BTreeMap::new(),
      suffix: Vec::new(),
      visited: Vec::new(),
    }
  }

  /// Returns `Some(count)` when `at` already has a known exact distance to `sections_end`.
  fn known_tail_count(&mut self, at: u64, sections_end: u64) -> Option<Option<u16>> {
    if let Some(&cached) = self.tail_counts.get(&at) {
      return Some(cached);
    }
    if at == sections_end {
      self.tail_counts.insert(sections_end, Some(0));
      return Some(Some(0));
    }
    None
  }

  /// Reads and caches one closed `S_TAG` head at `at` within `sections_end`, spending from
  /// `budget` only on a cache miss.
  fn read_head_cached<F: BlockFile>(
    &mut self,
    file: &F,
    (at, sections_end): (u64, u64),
    seal: &[u8; SEAL_BYTES],
    budget: &mut ResyncBudget,
  ) -> Result<Option<(Section, u64)>, LogError> {
    if let Some(&cached) = self.heads.get(&at) {
      return Ok(cached);
    }
    if !budget.take_section_head() {
      return Err(not_boundary_error());
    }
    let decoded = match read_bounded_section(file, at, sections_end, seal) {
      Ok(pair) => Some(pair),
      Err(LogError::Corrupt(_)) => None,
      Err(error) => return Err(error),
    };
    self.heads.insert(at, decoded);
    Ok(decoded)
  }

  /// Backfills exact `tail_counts` for every offset in `self.visited` from resolved `base_count`,
  /// returning the total section count from the walk's start offset.
  fn backfill_counts(&mut self, base_count: Option<u16>) -> Option<u16> {
    let mut running = base_count;
    for &offset in self.visited.iter().rev() {
      running = running.and_then(|count| count.checked_add(1));
      self.tail_counts.insert(offset, running);
    }
    running
  }

  /// Walks closed `S_TAG` heads from `start` up to `remaining` steps under `budget`, stopping
  /// early on cached `tail_counts`, `sections_end`, a dead end, or an impossible remaining-head
  /// fit bound.
  fn walk_to_tail_count<F: BlockFile>(
    &mut self,
    file: &F,
    (start, sections_end): (u64, u64),
    remaining: u16,
    seal: &[u8; SEAL_BYTES],
    budget: &mut ResyncBudget,
  ) -> Result<Option<u16>, LogError> {
    self.visited.clear();
    let mut at = start;
    for step in 0..=remaining {
      if let Some(known) = self.known_tail_count(at, sections_end) {
        return Ok(self.backfill_counts(known));
      }
      let left = remaining.saturating_sub(step);
      if left == 0 || !fits_remaining_heads(at, left, sections_end)? {
        return Ok(None);
      }
      let Some((_, next)) = self.read_head_cached(file, (at, sections_end), seal, budget)? else {
        self.tail_counts.insert(at, None);
        return Ok(self.backfill_counts(None));
      };
      self.visited.push(at);
      at = next;
    }
    Ok(None)
  }

  /// Populates reusable `self.suffix` from cached `self.heads` for an exact `remaining`-section
  /// match starting at `start` (zero disk reads, zero budget spend).
  fn materialize_suffix(&mut self, start: u64, remaining: u16) -> Result<bool, LogError> {
    self.suffix.clear();
    let need = usize::from(remaining);
    if self.suffix.capacity() < need {
      self
        .suffix
        .try_reserve_exact(need)
        .map_err(|_| LogError::TooLarge)?;
    }
    let mut at = start;
    for _ in 0..remaining {
      let Some(&(section, next)) = self.heads.get(&at).and_then(Option::as_ref) else {
        self.suffix.clear();
        return Ok(false);
      };
      self.suffix.push(section);
      at = next;
    }
    Ok(true)
  }

  /// Attempts to frame `remaining` closed `S_TAG` section heads from `start` to exact
  /// `sections_end` into reusable `self.suffix`, returning `Ok(true)` only on an exact match.
  fn try_frame_remaining<F: BlockFile>(
    &mut self,
    file: &F,
    (start, sections_end): (u64, u64),
    remaining: u16,
    seal: &[u8; SEAL_BYTES],
    budget: &mut ResyncBudget,
  ) -> Result<bool, LogError> {
    let total = self.walk_to_tail_count(file, (start, sections_end), remaining, seal, budget)?;
    if total != Some(remaining) {
      return Ok(false);
    }
    self.materialize_suffix(start, remaining)
  }
}

/// Streams `len` bytes from `offset` in [`VERIFY_PIECE`] chunks into every hasher in `hashers`,
/// charging each read to `budget` and returning `Ok(false)` when payload budget runs out.
fn stream_range_into_hashers<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  hashers: &mut [blake3::Hasher],
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<bool, LogError> {
  buffer.resize(VERIFY_PIECE, 0);
  let piece_cap = u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?;
  let mut done = 0u64;
  while done < len {
    let left = len.checked_sub(done).ok_or(LogError::TooLarge)?;
    let take_u64 = left.min(piece_cap);
    if !spend_bytes(budget, take_u64) {
      return Ok(false);
    }
    let take = usize::try_from(take_u64).map_err(|_| LogError::TooLarge)?;
    let piece = buffer.get_mut(..take).ok_or(LogError::TooLarge)?;
    file.read_exact_at(piece, offset.checked_add(done).ok_or(LogError::TooLarge)?)?;
    for hasher in hashers.iter_mut() {
      hasher.update(piece);
    }
    done = done.checked_add(take_u64).ok_or(LogError::TooLarge)?;
  }
  Ok(true)
}

/// Feeds each section's `(kind, len)` label and body bytes into every hasher in `hashers` under
/// `budget`.
fn hash_intact_sections<F: BlockFile>(
  file: &F,
  sections: &[Section],
  hashers: &mut [blake3::Hasher],
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<bool, LogError> {
  for section in sections {
    let label = section_label(section.kind, section.len);
    for hasher in hashers.iter_mut() {
      hasher.update(&label);
    }
    if !stream_range_into_hashers(file, (section.offset, section.len), hashers, budget, buffer)? {
      return Ok(false);
    }
  }
  Ok(true)
}

/// Stream-verifies `base_hasher` (covering `(seal, record_start, hdr_bytes)` and intact prefix
/// sections), followed by the damaged section `(body_at, damaged_len)` branched across all five
/// [`ALL_SECTION_KINDS`] and intact `suffix` sections in one pass under `budget`, returning
/// `Ok(true)` only when one finalized digest equals the 256-bit keyed BLAKE3 `trailer_id`.
fn authenticate_damaged_section_candidate<F: BlockFile>(
  file: &F,
  base_hasher: &blake3::Hasher,
  (body_at, damaged_len): (u64, u64),
  suffix: &[Section],
  trailer_id: &[u8; IDENTITY],
  (budget, buffer): (&mut ResyncBudget, &mut Vec<u8>),
) -> Result<bool, LogError> {
  let mut hashers: [blake3::Hasher; ALL_SECTION_KINDS.len()] = core::array::from_fn(|index| {
    let mut hasher = base_hasher.clone();
    if let Some(&kind) = ALL_SECTION_KINDS.get(index) {
      hasher.update(&section_label(kind, damaged_len));
    }
    hasher
  });
  if !stream_range_into_hashers(file, (body_at, damaged_len), &mut hashers, budget, buffer)? {
    return Ok(false);
  }
  if !hash_intact_sections(file, suffix, &mut hashers, budget, buffer)? {
    return Ok(false);
  }
  Ok(
    hashers
      .iter()
      .any(|hasher| hasher.finalize().as_bytes() == trailer_id),
  )
}

/// Tests one candidate `cand_len` (bounded by `max_cand_len`) for a non-final damaged section
/// head: frames remaining closed `S_TAG` suffix sections to exact `sections_end` via `memo` and
/// authenticates against `trailer_id`.
fn try_authenticate_candidate_len<F: BlockFile>(
  file: &F,
  base_hasher: &blake3::Hasher,
  (body_at, cand_len, max_cand_len, sections_end): (u64, u64, u64, u64),
  (remaining, seal, trailer_id): (u16, &[u8; SEAL_BYTES], &[u8; IDENTITY]),
  (budget, buffer, memo): (&mut ResyncBudget, &mut Vec<u8>, &mut SuffixMemo),
) -> Result<bool, LogError> {
  if cand_len > max_cand_len {
    return Ok(false);
  }
  let suffix_start = body_at
    .checked_add(cand_len)
    .ok_or_else(not_boundary_error)?;
  if !memo.try_frame_remaining(file, (suffix_start, sections_end), remaining, seal, budget)? {
    return Ok(false);
  }
  authenticate_damaged_section_candidate(
    file,
    base_hasher,
    (body_at, cand_len),
    &memo.suffix,
    trailer_id,
    (budget, buffer),
  )
}

/// Tries `damaged.raw_len` and each single-bit `S_LEN` flip for a non-final damaged section head
/// (`remaining > 0`), memoizing suffix heads in one [`SuffixMemo`] so every distinct head offset
/// is read from disk at most once, and succeeding only when remaining closed `S_TAG` sections
/// frame to exact `sections_end` and one of the five 256-bit keyed BLAKE3 digests equals
/// `trailer_id`.
fn verify_damaged_middle_section_authenticated<F: BlockFile>(
  file: &F,
  base_hasher: &blake3::Hasher,
  (damaged, sections_end, remaining): (&DamagedHead, u64, u16),
  (seal, trailer_id): (&[u8; SEAL_BYTES], &[u8; IDENTITY]),
  (budget, buffer): (&mut ResyncBudget, &mut Vec<u8>),
) -> Result<(), LogError> {
  let head_bytes = u64::try_from(SECTION_HEAD_BYTES).map_err(|_| LogError::TooLarge)?;
  let min_tail = u64::from(remaining)
    .checked_mul(head_bytes)
    .ok_or_else(not_boundary_error)?;
  let max_cand_len = sections_end
    .checked_sub(damaged.body_at)
    .and_then(|avail| avail.checked_sub(min_tail))
    .ok_or_else(not_boundary_error)?;
  let mut memo = SuffixMemo::new();
  if try_authenticate_candidate_len(
    file,
    base_hasher,
    (damaged.body_at, damaged.raw_len, max_cand_len, sections_end),
    (remaining, seal, trailer_id),
    (budget, buffer, &mut memo),
  )? {
    return Ok(());
  }
  for bit in 0..u64::BITS {
    let cand_len = damaged.raw_len ^ (1u64 << bit);
    if try_authenticate_candidate_len(
      file,
      base_hasher,
      (damaged.body_at, cand_len, max_cand_len, sections_end),
      (remaining, seal, trailer_id),
      (budget, buffer, &mut memo),
    )? {
      return Ok(());
    }
  }
  Err(not_boundary_error())
}

/// Authenticates a damaged final (or sole) section head whose body spans `[body_at, sections_end)`.
fn verify_damaged_final_section_authenticated<F: BlockFile>(
  file: &F,
  base_hasher: &blake3::Hasher,
  (body_at, sections_end): (u64, u64),
  trailer_id: &[u8; IDENTITY],
  (budget, buffer): (&mut ResyncBudget, &mut Vec<u8>),
) -> Result<(), LogError> {
  let damaged_len = sections_end
    .checked_sub(body_at)
    .ok_or_else(not_boundary_error)?;
  if authenticate_damaged_section_candidate(
    file,
    base_hasher,
    (body_at, damaged_len),
    &[],
    trailer_id,
    (budget, buffer),
  )? {
    Ok(())
  } else {
    Err(not_boundary_error())
  }
}

/// Authenticates a boundary record whose `(record_start, seal)` `SLCS` header and `SLCC` trailer
/// decoded cleanly but whose closed section head suffered a media fault: rejects uncommitted open
/// heads and intact sections spanning past `applied`, determines the damaged section's framed
/// length (`sections_end - body_at` when final, or `raw_len` / single-bit `S_LEN` flip framing all
/// remaining closed `S_TAG` heads to exact `sections_end`), and verifies the 256-bit keyed BLAKE3
/// `trailer_id` across all five [`SectionKind`] variants in one pass under [`ResyncBudget`].
fn verify_damaged_closed_section_authenticated<F: BlockFile>(
  file: &F,
  (record_start, applied): (u64, u64),
  (header, head_bytes): (Header, &[u8; HEADER_BYTES]),
  trailer_id: &[u8; IDENTITY],
  seal: &[u8; SEAL_BYTES],
) -> Result<(), LogError> {
  let sections_start = offset_after(record_start, HEADER_BYTES)?;
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let sections_end = applied
    .checked_sub(trailer_bytes)
    .ok_or_else(not_boundary_error)?;
  let mut budget = damaged_section_budget(record_start, applied)?;
  let damaged = find_first_damaged_section_head(
    file,
    (sections_start, sections_end),
    header.sections,
    seal,
    &mut budget,
  )?;
  let mut base_hasher = new_record_hasher(seal, record_start, head_bytes);
  let mut buffer = Vec::new();
  if !hash_intact_sections(
    file,
    &damaged.prefix,
    core::slice::from_mut(&mut base_hasher),
    &mut budget,
    &mut buffer,
  )? {
    return Err(not_boundary_error());
  }
  let remaining = header
    .sections
    .saturating_sub(damaged.damaged_idx.saturating_add(1));
  if remaining == 0 {
    return verify_damaged_final_section_authenticated(
      file,
      &base_hasher,
      (damaged.body_at, sections_end),
      trailer_id,
      (&mut budget, &mut buffer),
    );
  }
  verify_damaged_middle_section_authenticated(
    file,
    &base_hasher,
    (&damaged, sections_end, remaining),
    (seal, trailer_id),
    (&mut budget, &mut buffer),
  )
}

/// Verifies a boundary record whose `SLCC` trailer decoded cleanly but whose header or closed
/// section head suffered a post-checkpoint media fault:
/// - Checks `header_bytes_in(file, record_start, applied, seal)` first: when `Ok((hdr, bytes))`,
///   authenticates the damaged closed section head against the 256-bit keyed BLAKE3 `trailer_id`
///   via [`verify_damaged_closed_section_authenticated`] without requiring an intact preceding
///   record.
/// - When `header_bytes_in` fails with `LogError::Corrupt(_)`:
///   - For `record_len > MIN_RECORD_BYTES`, proves the `(seal, head_offset)`-keyed `S_TAG` closed
///     section chain frames cleanly to `applied - TRAILER_BYTES` and, when
///     `record_start > preamble_len`, verifies `record_start` against the preceding record via
///     [`verify_preceding_record_boundary`].
///   - For `record_len == MIN_RECORD_BYTES` (zero-section record), accepts at `preamble_len` or
///     after a verified preceding record boundary. `FORMAT = 3` wire-format limit: because the
///     `SLCC` trailer CRC-32C is unkeyed and a zero-section record has no `S_TAG`-keyed section
///     heads, a damaged `SLCS` header on a `MIN_RECORD_BYTES` record cannot be cryptographically
///     distinguished from a zero-section record carrying an unkeyed `SLCC(MIN_RECORD_BYTES)`
///     trailer without changing the `FORMAT = 3` wire layout.
fn verify_damaged_boundary_record<F: BlockFile>(
  file: &F,
  (record_start, record_len, applied): (u64, u64, u64),
  preamble_len: u64,
  trailer_id: &[u8; IDENTITY],
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let sections_start = offset_after(record_start, HEADER_BYTES)?;
  let sections_end = applied
    .checked_sub(trailer_bytes)
    .ok_or_else(not_boundary_error)?;
  match header_bytes_in(file, record_start, applied, seal) {
    Ok((hdr, hdr_bytes)) => verify_damaged_closed_section_authenticated(
      file,
      (record_start, applied),
      (hdr, &hdr_bytes),
      trailer_id,
      seal,
    ),
    Err(LogError::Corrupt(_)) => {
      if record_len > MIN_RECORD_BYTES {
        verify_closed_sections_exact(file, sections_start, sections_end, seal)?;
      }
      if record_start > preamble_len {
        verify_preceding_record_boundary(file, record_start, preamble_len, seal, hint)?;
      }
      Ok(())
    }
    Err(error) => Err(error),
  }
}

/// Verifies a boundary record whose `SLCC` trailer failed decoding or bounds checks: uses the O(1)
/// [`verify_boundary_frame`] fast path when `hint.row` names the unique boundary `C` row ending at
/// `applied`, and otherwise walks seal-authenticated dead tail records from
/// `hint.max_prior_row.map_or(preamble_len, |(_, end)| end)` to `applied` via
/// [`walk_sealed_frames_to`].
fn verify_damaged_boundary_trailer<F: BlockFile>(
  file: &F,
  applied: u64,
  preamble_len: u64,
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  if let Some((row_start, row_len)) = hint.row {
    let valid = row_len >= MIN_RECORD_BYTES
      && row_start >= preamble_len
      && row_start.checked_add(row_len) == Some(applied)
      && hint
        .max_prior_row
        .is_none_or(|(_, prior_end)| row_start >= prior_end);
    if !valid {
      return Err(not_boundary_error());
    }
    return verify_boundary_frame(file, (row_start, row_len, applied), &[0u8; IDENTITY], seal)
      .map_err(corrupt_to_not_boundary);
  }
  let start = hint.max_prior_row.map_or(preamble_len, |(_, end)| end);
  if start < preamble_len {
    return Err(not_boundary_error());
  }
  walk_sealed_frames_to(file, start, applied, seal)
}

/// Verifies that `applied` (`>= SEAL_PREAMBLE_BYTES + MIN_RECORD_BYTES`) is the exact end boundary
/// of a seal-authenticated committed record in `file` under `seal`:
/// - When `[applied - TRAILER_BYTES, applied)` decodes as a valid in-bounds `SLCC` trailer:
///   refuses any disagreement with `hint.row` and any overlap with `hint.max_prior_row`, accepts
///   immediately when `verify_boundary_frame` verifies `(record_start, seal)` `SLCS` + closed
///   `S_TAG` sections, and on header/section-head media fault delegates to header-first,
///   keyed-BLAKE3-authenticated, preceding-fault-tolerant [`verify_damaged_boundary_record`]
///   (rejecting uncommitted abandoned `open_record` tails, mid-payload unsealed `SLCC` trailers,
///   truncated multi-section records, intact sections spanning past `applied`, and open
///   uncommitted tails).
/// - When the `SLCC` trailer fails decoding or bounds (trailer media fault): verifies `hint.row`
///   directly in O(1) when present, or walks seal-authenticated dead tail records from
///   `hint.max_prior_row.map_or(SEAL_PREAMBLE_BYTES, |(_, end)| end)` to `applied - TRAILER_BYTES`
///   under [`ResyncBudget`] via [`walk_sealed_frames_to`] (zero-payload fast path on contiguous
///   records, bounded monotonic [`ScanWindow`] fallback across prior `Verify::Broken` resync spans).
pub(crate) fn verify_record_boundary_at<F: BlockFile>(
  file: &F,
  applied: u64,
  seal: &[u8; SEAL_BYTES],
  hint: BoundaryHint,
) -> Result<(), LogError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let Some((record_start, record_len, identity)) = trailer_frame_at(file, applied, preamble_len)?
  else {
    return verify_damaged_boundary_trailer(file, applied, preamble_len, seal, hint);
  };
  if hint
    .row
    .is_some_and(|expected| expected != (record_start, record_len))
    || hint
      .row_identity
      .is_some_and(|expected| expected != identity)
    || hint
      .max_prior_row
      .is_some_and(|(_, prior_end)| record_start < prior_end)
  {
    return Err(not_boundary_error());
  }
  match verify_boundary_frame(file, (record_start, record_len, applied), &identity, seal) {
    Ok(()) => Ok(()),
    Err(LogError::Corrupt(_)) => verify_damaged_boundary_record(
      file,
      (record_start, record_len, applied),
      preamble_len,
      &identity,
      seal,
      hint,
    ),
    Err(error) => Err(error),
  }
}

/// The record frame whose `SLCC` trailer ends at `end`: its start, length, and identity, or `None`
/// when the trailer fails its commit mark or CRC-32C, or names a record shorter than
/// [`MIN_RECORD_BYTES`] or starting before `preamble_len`.
fn trailer_frame_at<F: BlockFile>(
  file: &F,
  end: u64,
  preamble_len: u64,
) -> Result<Option<(u64, u64, [u8; IDENTITY])>, LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let trailer_at = end
    .checked_sub(trailer_bytes)
    .ok_or_else(not_boundary_error)?;
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  Ok(decode_trailer(&trailer).and_then(|(identity, record_len)| {
    let start = end
      .checked_sub(record_len)
      .filter(|start| record_len >= MIN_RECORD_BYTES && *start >= preamble_len)?;
    Some((start, record_len, identity))
  }))
}

/// Verifies strictly that `frame` (`(offset, len)`, the log's last committed frame) is the record
/// ending at `end` under `seal`: its `SLCC` trailer decodes in bounds and names `frame`, its
/// `(offset, seal)` header authenticates, and its `S_TAG`-authenticated section heads frame exactly
/// to the trailer; refuses [`LogError::Corrupt`] otherwise. Unlike [`verify_record_boundary_at`],
/// which proves a checkpoint's boundary through media faults on a record whose rows it already
/// holds, it never falls back to a damaged-record proof: a committed record whose rows are not
/// applied yet is applied from this very frame, so `Store::scrub` must refuse a damaged one.
pub(crate) fn verify_committed_frame_at<F: BlockFile>(
  file: &F,
  end: u64,
  seal: &[u8; SEAL_BYTES],
  frame: Option<(u64, u64)>,
) -> Result<(), LogError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let Some((record_start, record_len, identity)) = trailer_frame_at(file, end, preamble_len)?
  else {
    return Err(LogError::Corrupt("a record's trailer"));
  };
  if frame != Some((record_start, record_len)) {
    return Err(not_boundary_error());
  }
  verify_boundary_frame(file, (record_start, record_len, end), &identity, seal)
}

/// Verifies strictly, as [`verify_committed_frame_at`] verifies one, every committed record frame
/// between `start` (the record boundary the rows are applied up to) and `end` (the log's end), the
/// last first: the frame ending at `end` must be `last`, and each earlier frame must end where the
/// later one starts, down to `start` exactly. A damaged record anywhere in the unapplied tail
/// refuses [`LogError::Corrupt`], not only the last one, since `Store::open` applies every one of
/// them from these very frames (A-946 R18). A non-empty tail with no `last` refuses too, so the
/// first frame is never left unmatched (A-946 R19).
pub(crate) fn verify_committed_frames_between<F: BlockFile>(
  file: &F,
  (start, end): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  last: Option<(u64, u64)>,
) -> Result<(), LogError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if start < end && last.is_none() {
    return Err(not_boundary_error());
  }
  let mut frame_end = end;
  let mut expected = last;
  while frame_end > start {
    let Some((record_start, record_len, identity)) =
      trailer_frame_at(file, frame_end, preamble_len)?
    else {
      return Err(LogError::Corrupt("a record's trailer"));
    };
    if record_start < start || expected.is_some_and(|frame| frame != (record_start, record_len)) {
      return Err(not_boundary_error());
    }
    verify_boundary_frame(file, (record_start, record_len, frame_end), &identity, seal)?;
    frame_end = record_start;
    expected = None;
  }
  Ok(())
}

/// Reads one closed section head at `at` bounded within `sections_end`, authenticating `S_TAG`
/// against `(seal, at)` and returning the section and the offset immediately after its body.
fn read_bounded_section<F: BlockFile>(
  file: &F,
  at: u64,
  sections_end: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<(Section, u64), LogError> {
  let offset =
    offset_after(at, SECTION_HEAD_BYTES).map_err(|_| LogError::Corrupt("a section's length"))?;
  if offset > sections_end {
    return Err(LogError::Corrupt("a section's length"));
  }
  let mut head = [0u8; SECTION_HEAD_BYTES];
  file.read_exact_at(&mut head, at)?;
  let (kind, len, crc) =
    decode_section_head(&head, at, seal).ok_or(LogError::Corrupt("a section's head"))?;
  let next = offset
    .checked_add(len)
    .ok_or(LogError::Corrupt("a section's length"))?;
  if next > sections_end {
    return Err(LogError::Corrupt("a section's length"));
  }
  Ok((
    Section {
      kind,
      offset,
      len,
      crc,
    },
    next,
  ))
}

/// The sections of the committed record `located` in `file`, in order: each head authenticated
/// against `(seal, head_offset)` for its kind, offset, length, and CRC-32C, bounded strictly by
/// `located`'s record frame.
pub fn sections_in<F: BlockFile>(
  file: &F,
  located: &Located,
  seal: &[u8; SEAL_BYTES],
) -> Result<Vec<Section>, LogError> {
  let record_end = located
    .offset
    .checked_add(located.len)
    .ok_or(LogError::Corrupt("a record's length"))?;
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let sections_end = record_end
    .checked_sub(trailer_bytes)
    .ok_or(LogError::Corrupt("a record's length"))?;
  let mut at = offset_after(located.offset, HEADER_BYTES)
    .map_err(|_| LogError::Corrupt("a record's length"))?;
  if at > sections_end {
    return Err(LogError::Corrupt("a record's length"));
  }
  let mut sections = Vec::new();
  sections
    .try_reserve_exact(usize::from(located.header.sections))
    .map_err(|_| LogError::TooLarge)?;
  for _ in 0..located.header.sections {
    let (section, next) = read_bounded_section(file, at, sections_end, seal)?;
    sections.push(section);
    at = next;
  }
  if at != sections_end {
    return Err(LogError::Corrupt("a record's section layout"));
  }
  Ok(sections)
}

/// BLAKE3 of `section`'s bytes in `file`, refusing [`LogError::Corrupt`] if their header-bound
/// CRC-32C does not match `section.crc`.
pub fn verified_identity_of_section<F: BlockFile>(
  file: &F,
  section: &Section,
  buffer: &mut Vec<u8>,
) -> Result<[u8; IDENTITY], LogError> {
  let mut hasher = blake3::Hasher::new();
  let seed = section_crc_seed(section.kind, section.len);
  let HashRange::Done(crc) = hash_range(
    file,
    &mut hasher,
    (section.offset, section.len),
    seed,
    None,
    buffer,
  )?
  else {
    return Err(LogError::TooLarge);
  };
  if crc != section.crc {
    return Err(LogError::Corrupt("a section's bytes"));
  }
  Ok(*hasher.finalize().as_bytes())
}

/// Format: what a section adds to its record's identity and section CRC before its bytes: its kind
/// and its length.
fn section_label(kind: SectionKind, len: u64) -> [u8; LABEL_BYTES] {
  let mut label = [0u8; LABEL_BYTES];
  if let Some(byte) = label.first_mut() {
    *byte = kind.byte();
  }
  put_u64(&mut label, 1, len);
  label
}

/// Initial CRC-32C seed covering a section's 9-byte `(kind, len)` label before its body bytes.
fn section_crc_seed(kind: SectionKind, len: u64) -> u32 {
  mantle_crc::crc32c(&section_label(kind, len))
}

/// `offset` plus `count` bytes, refused past `u64`.
fn offset_after(offset: u64, count: usize) -> Result<u64, LogError> {
  let count = u64::try_from(count).map_err(|_| LogError::TooLarge)?;
  offset.checked_add(count).ok_or(LogError::TooLarge)
}

/// Outcome of reading and hashing a byte range under a [`FrameContext`].
enum HashRange {
  /// Every byte was read and hashed, yielding this running CRC-32C.
  Done(u32),
  /// The resync payload-read byte budget ran out before reading the next piece.
  BudgetExhausted,
}

/// Outcome of verifying a record's sections under a [`FrameContext`].
enum SectionsVerified {
  /// Every section head and body CRC verified, ending at this trailer offset.
  Complete(u64),
  /// A section head failed to decode, ran past `len`, or failed its body CRC.
  Failed,
  /// The resync payload-read byte budget ran out while reading section heads or payloads.
  BudgetExhausted,
}

/// Feeds `len` bytes of `file` from `offset` to `hasher`, `VERIFY_PIECE` at a time, charging each
/// piece to `budget` (when present) before reading, and extends `seed_crc` across those bytes to
/// give back the final CRC-32C.
fn hash_range<F: BlockFile>(
  file: &F,
  hasher: &mut blake3::Hasher,
  (offset, len): (u64, u64),
  seed_crc: u32,
  mut budget: Option<&mut ResyncBudget>,
  buffer: &mut Vec<u8>,
) -> Result<HashRange, LogError> {
  buffer.resize(VERIFY_PIECE, 0);
  let mut crc = seed_crc;
  let mut done = 0u64;
  while done < len {
    let left = len.checked_sub(done).ok_or(LogError::TooLarge)?;
    let take_u64 = left.min(u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?);
    if let Some(budget) = budget.as_deref_mut()
      && !spend_bytes(budget, take_u64)
    {
      return Ok(HashRange::BudgetExhausted);
    }
    let take = usize::try_from(take_u64).map_err(|_| LogError::TooLarge)?;
    let piece = buffer.get_mut(..take).ok_or(LogError::TooLarge)?;
    file.read_exact_at(piece, offset.checked_add(done).ok_or(LogError::TooLarge)?)?;
    hasher.update(piece);
    crc = mantle_crc::crc32c_extend(crc, piece);
    done = done.checked_add(take_u64).ok_or(LogError::TooLarge)?;
  }
  Ok(HashRange::Done(crc))
}

/// Verifies one section starting at `at` within `len`, returning the offset past its body,
/// [`SectionsVerified::Failed`], or [`SectionsVerified::BudgetExhausted`].
fn verify_one_section<F: BlockFile>(
  file: &F,
  (at, len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  identity: &mut blake3::Hasher,
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<SectionsVerified, LogError> {
  let Some(bytes_at) = fits_after(at, SECTION_HEAD_BYTES, len)? else {
    return Ok(SectionsVerified::Failed);
  };
  let head_bytes = u64::try_from(SECTION_HEAD_BYTES).map_err(|_| LogError::TooLarge)?;
  if !spend_bytes(budget, head_bytes) {
    return Ok(SectionsVerified::BudgetExhausted);
  }
  let mut section = [0u8; SECTION_HEAD_BYTES];
  file.read_exact_at(&mut section, at)?;
  let Some((kind, section_len, crc)) = decode_section_head(&section, at, seal) else {
    return Ok(SectionsVerified::Failed);
  };
  let Some(past) = bytes_at
    .checked_add(section_len)
    .filter(|past| *past <= len)
  else {
    return Ok(SectionsVerified::Failed);
  };
  identity.update(&section_label(kind, section_len));
  let seed = section_crc_seed(kind, section_len);
  match hash_range(
    file,
    identity,
    (bytes_at, section_len),
    seed,
    Some(budget),
    buffer,
  )? {
    HashRange::Done(got) if got == crc => Ok(SectionsVerified::Complete(past)),
    HashRange::Done(_) => Ok(SectionsVerified::Failed),
    HashRange::BudgetExhausted => Ok(SectionsVerified::BudgetExhausted),
  }
}

/// The record's `sections` sections from `at` in a file of `len` bytes, each head authenticated
/// against `(seal, head_offset)`, read whole within the file under `budget`, its label and bytes
/// hashed into `identity`, its bytes matching its CRC.
fn sections_verified<F: BlockFile>(
  file: &F,
  (mut at, len): (u64, u64),
  sections: u16,
  seal: &[u8; SEAL_BYTES],
  identity: &mut blake3::Hasher,
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<SectionsVerified, LogError> {
  for _ in 0..sections {
    match verify_one_section(file, (at, len), seal, identity, budget, buffer)? {
      SectionsVerified::Complete(past) => at = past,
      other => return Ok(other),
    }
  }
  Ok(SectionsVerified::Complete(at))
}

/// A record whose header, section heads, and `SLCC` commit trailer all decoded and matched lengths.
struct Framed {
  header: Header,
  chain: RecordChain,
  recorded: [u8; IDENTITY],
  past: u64,
}

/// Provenance of the recovery anchor's batch `durable_end_at_write` at `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnchorDurability {
  /// `min_durable_end` is known from `from < MIN_RECORD_BYTES`, from durable [`AnchorFacts`],
  /// from verifying the prior record ending at `from`, or once resolved by proof at `from`.
  Known,
  /// Pre-anchor trailer or header bytes before `from` did not verify during `recover_sealed`:
  /// `min_durable_end` starts at `from`, and a contiguous record at `from` with
  /// `durable_end_at_write < from` must be proven by a later record or `SLSF` sync fence before
  /// acceptance.
  UnverifiedPrior,
}

/// Initial chain seed handed into [`ChangesetLog::recover_with_seed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AnchorSeed {
  min_durable_end: u64,
  durability: AnchorDurability,
  expected_prev_id: Option<[u8; PREV_ID_BYTES]>,
  last_identity_prefix: [u8; PREV_ID_BYTES],
}

/// Result of checking Rules A and B on a contiguous frame at `cursor`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChainCheck {
  /// Satisfies Rules A and B immediately; accept the frame.
  Accept,
  /// Contiguous frame at `from` with `durable_end_at_write < from` while the pre-anchor record
  /// before `from` was unverified (`AnchorDurability::UnverifiedPrior`): accept only once a later
  /// verified record or `SLSF` sync fence proves `proven_durable_end > from`.
  NeedsMidBatchProof,
  /// Violates Rule A or Rule B; stop cleanly as a stale unchained record.
  Reject,
}

/// Mutable cursor and accounting state carried through [`ChangesetLog::recover_sealed`] and
/// [`ChangesetLog::recover_sealed_from_anchor`].
struct RecoverState {
  from: u64,
  end: u64,
  last_anchor: Option<LogAnchor>,
  cursor: u64,
  /// Monotonic lower bound on `durable_end_at_write` for accepted records.
  min_durable_end: u64,
  /// Highest log offset proven to have passed `sync_data` before a subsequent verified record or
  /// `SLSF` sync fence was written (or trusted at `from` / `Preamble`).
  proven_durable_end: u64,
  /// Whether `min_durable_end` came from a verified anchor or still awaits mid-batch proof at `from`.
  anchor_durability: AnchorDurability,
  /// Expected [`PREV_ID_BYTES`]-byte identity prefix of the immediately preceding committed record
  /// for contiguous chain verification (`None` after an unverified boundary or proven-durable gap).
  expected_prev_id: Option<[u8; PREV_ID_BYTES]>,
  /// Last committed record's identity prefix ending at `end` (persisted onto [`ChangesetLog`]).
  last_identity_prefix: [u8; PREV_ID_BYTES],
  skipped: u64,
  budget_exhausted: bool,
  seal: [u8; SEAL_BYTES],
  budget: ResyncBudget,
}

/// Outcome of framing a record's section heads without reading payload bytes.
enum SectionsFrame {
  /// Every section head decoded cleanly and fit within `len`, ending at this trailer offset.
  Complete(u64),
  /// A genuinely authenticated open-section head after `prior_sections` closed sections whose
  /// declared remaining record cannot finish before EOF (an interrupted uncommitted write at EOF).
  UnwrittenTail { prior_sections: u16 },
  /// A section head failed to decode (including all-zeroes) or a section ran past `len`.
  Broken,
  /// The resync section-head read budget ran out before all sections were framed.
  BudgetExhausted,
}

/// Structural framing check of a record at `offset` before hashing any section payload.
enum Frame {
  /// Valid `(offset, seal)` header, valid section heads fitting in the file, and a valid `SLCC`
  /// commit trailer whose `record_len` matches `past - offset`.
  Committed(Framed),
  /// Valid `(offset, seal)` header followed by an authenticated open-section head after
  /// `prior_sections` framed sections whose declared remaining record cannot finish before EOF.
  UnwrittenTail { prior_sections: u16 },
  /// Header, section heads, or commit trailer failed verification or ran past `len`.
  Broken,
  /// A recovery read budget (section heads or payload bytes) ran out while verifying this
  /// candidate.
  BudgetExhausted,
}

/// Outcome of verifying a record at `offset`.
enum Verify {
  /// A valid store `SLSE` seal preamble at offset `0` matching this recovery's `seal`.
  Preamble { next: u64 },
  /// An authenticated `SLSF` sync-proof fence marker at `offset` proving `[0, offset)` passed
  /// `sync_data` before any subsequent record overwrote it.
  SyncFence(SyncFence),
  /// A verified committed record.
  Valid(Located),
  /// A structurally committed record whose header, section heads, and `SLCC` trailer all verified
  /// at `offset`, but whose payload CRC or keyed BLAKE3 identity failed: never indexed, judged
  /// through the unified post-gap durability proof before advancing past `next`.
  Damaged {
    next: u64,
    chain: RecordChain,
    recorded_prefix: [u8; PREV_ID_BYTES],
  },
  /// Valid `(offset, seal)` header followed by a genuinely authenticated open-section head whose
  /// declared remaining record cannot finish before EOF and whose prior sections all verify: stop
  /// cleanly without scanning the uncommitted tail payload.
  UnwrittenTail,
  /// Header, section head, or commit trailer failed verification (or ran past `len`): never trust
  /// an unverified `section.len` to jump or stop early; resync linearly from `cursor + 1`.
  Broken,
  /// A recovery read budget (section heads or payload bytes) ran out while verifying this
  /// candidate.
  BudgetExhausted,
}

/// Recovery-wide linear work budgets shared across every [`resync_from`] scan of one recovery:
/// both section-head/trailer reads and failed candidate payload verification bytes stay
/// `O(len - from)`.
#[derive(Clone, Copy)]
struct ResyncBudget {
  /// Remaining section-head and trailer reads allowed during candidate framing.
  section_heads: u64,
  /// Remaining payload bytes allowed to be read and hashed across failed candidates.
  payload_bytes: u64,
}

impl ResyncBudget {
  /// Derived linear recovery-wide budget across `[from, len)`:
  /// - `section_heads`: at most one head/trailer read per [`SECTION_HEAD_BYTES`] of `[from, len)`
  ///   plus one;
  /// - `payload_bytes`: [`PAYLOAD_BUDGET_SPANS`] * `(len - from)` (`2x` the span: `1x` for honest
  ///   non-overlapping damaged records plus `1x` headroom so one overlapping known-seal candidate
  ///   cannot starve verification of a trailing intact valid record, which refunds on `Valid`).
  fn for_span(from: u64, len: u64) -> Result<Self, LogError> {
    Ok(Self {
      section_heads: resync_section_budget(from, len)?,
      payload_bytes: len
        .saturating_sub(from)
        .saturating_mul(PAYLOAD_BUDGET_SPANS),
    })
  }

  /// Consumes one header, section-head, or trailer read from this budget, returning `false` when
  /// exhausted.
  fn take_section_head(&mut self) -> bool {
    spend_read(self)
  }
}

/// Monotonic read window reused across every [`resync_from`] scan of one recovery so repeated
/// resyncs never re-read overlapping [`VERIFY_PIECE`] chunks from disk.
struct ScanWindow {
  /// File offset where `buf[..valid]` begins (`start == 0 && valid == 0` when empty).
  start: u64,
  /// Number of valid file bytes currently held in `buf[..valid]`.
  valid: usize,
  /// Backing chunk buffer grown lazily to [`VERIFY_PIECE`].
  buf: Vec<u8>,
}

impl ScanWindow {
  /// Creates an empty scan window with no allocated buffer yet.
  fn new() -> Self {
    Self {
      start: 0,
      valid: 0,
      buf: Vec::new(),
    }
  }

  /// Exclusive file offset at the end of the currently buffered bytes.
  fn end(&self) -> Result<u64, LogError> {
    offset_after(self.start, self.valid)
  }

  /// Shifts `keep` overlap bytes from `rel` to index `0` and reads only new bytes from disk up to
  /// `target` total bytes in `self.buf`.
  fn refill_from<F: BlockFile>(
    &mut self,
    file: &F,
    scan: u64,
    (keep, rel): (usize, usize),
    target: usize,
  ) -> Result<(), LogError> {
    self.buf.resize(VERIFY_PIECE, 0);
    if keep > 0 {
      let keep_end = rel.checked_add(keep).ok_or(LogError::TooLarge)?;
      self.buf.copy_within(rel..keep_end, 0);
    }
    let read_from = offset_after(scan, keep)?;
    let tail = self.buf.get_mut(keep..target).ok_or(LogError::TooLarge)?;
    if !tail.is_empty() {
      file.read_exact_at(tail, read_from)?;
    }
    self.start = scan;
    self.valid = target;
    Ok(())
  }

  /// Returns a buffered slice starting at `scan` (at least [`HEADER_BYTES`] bytes whenever
  /// `len - scan >= HEADER_BYTES`), reading each file byte at most once as `scan` advances.
  fn slice_at<F: BlockFile>(&mut self, file: &F, scan: u64, len: u64) -> Result<&[u8], LogError> {
    let piece_len = u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?;
    let buf_end = self.end()?;
    let inside = self.valid > 0 && scan >= self.start && scan < buf_end;
    if inside {
      let rel = usize::try_from(scan.saturating_sub(self.start)).map_err(|_| LogError::TooLarge)?;
      let avail = self.valid.saturating_sub(rel);
      if buf_end >= len || avail >= HEADER_BYTES {
        return self.buf.get(rel..self.valid).ok_or(LogError::TooLarge);
      }
      let left = len.checked_sub(scan).ok_or(LogError::TooLarge)?;
      let target = usize::try_from(left.min(piece_len)).map_err(|_| LogError::TooLarge)?;
      self.refill_from(file, scan, (avail, rel), target)?;
      return self.buf.get(..self.valid).ok_or(LogError::TooLarge);
    }
    let left = len.checked_sub(scan).ok_or(LogError::TooLarge)?;
    let target = usize::try_from(left.min(piece_len)).map_err(|_| LogError::TooLarge)?;
    self.refill_from(file, scan, (0, 0), target)?;
    self.buf.get(..self.valid).ok_or(LogError::TooLarge)
  }
}

/// Whether framing runs at the recovery cursor (may confirm an unwritten tail) or inside a linear
/// resync scan (never confirms an unwritten tail); both paths spend from the shared recovery-wide
/// [`ResyncBudget`] so repeated `Verify::Broken` storms at the cursor stay linear.
enum FrameContext<'a> {
  /// Top-level verification at the recovery cursor, bounded by the recovery-wide budget.
  Cursor(&'a mut ResyncBudget),
  /// Candidate probing inside linear resync, bounded by the recovery-wide budget.
  Resync(&'a mut ResyncBudget),
}

impl FrameContext<'_> {
  fn budget(&mut self) -> &mut ResyncBudget {
    match self {
      Self::Cursor(budget) | Self::Resync(budget) => budget,
    }
  }
}

/// Outcome of scanning one [`VERIFY_PIECE`] chunk for the next committed record or `SLSF` fence.
enum ChunkProbe {
  /// Found a verified committed record.
  Found(Located),
  /// Found an authenticated `SLSF` sync-proof fence marker.
  SyncFence(SyncFence),
  /// No verified record or fence starts in this chunk.
  Exhausted,
  /// A linear resync read budget (section heads or payload bytes) ran out.
  BudgetExhausted,
}

/// `at + count` when it fits within `len`, or `None` when it runs past `len`.
fn fits_after(at: u64, count: usize, len: u64) -> Result<Option<u64>, LogError> {
  let past = offset_after(at, count)?;
  Ok((past <= len).then_some(past))
}

/// Consumes one section-head or trailer read from `budget`, returning `false` when exhausted.
fn spend_read(budget: &mut ResyncBudget) -> bool {
  if budget.section_heads == 0 {
    return false;
  }
  budget.section_heads = budget.section_heads.saturating_sub(1);
  true
}

/// Consumes `bytes` of payload-read budget from `budget`, returning `false` when insufficient
/// budget remains.
fn spend_bytes(budget: &mut ResyncBudget, bytes: u64) -> bool {
  let Some(left) = budget.payload_bytes.checked_sub(bytes) else {
    budget.payload_bytes = 0;
    return false;
  };
  budget.payload_bytes = left;
  true
}

/// Returns `true` when an open section starting at `bytes_at` with `declared_len`, followed by
/// `remaining_sections` minimum section heads and the commit trailer, cannot finish within `len`.
fn open_record_exceeds_file(
  bytes_at: u64,
  declared_len: u64,
  remaining_sections: u16,
  len: u64,
) -> bool {
  let remaining_heads = u64::try_from(SECTION_HEAD_BYTES)
    .ok()
    .and_then(|width| u64::from(remaining_sections).checked_mul(width));
  let trailer = u64::try_from(TRAILER_BYTES).ok();
  let min_end = bytes_at
    .checked_add(declared_len)
    .and_then(|at| at.checked_add(remaining_heads?))
    .and_then(|at| at.checked_add(trailer?));
  min_end.is_none_or(|need| need > len)
}

/// Classifies a non-closed section head at `(at, bytes_at)` under `(seal, context)`.
fn classify_non_closed_section(
  section: &[u8; SECTION_HEAD_BYTES],
  (at, bytes_at, len): (u64, u64, u64),
  (prior_sections, remaining_sections): (u16, u16),
  seal: &[u8; SEAL_BYTES],
  context: &FrameContext<'_>,
) -> SectionsFrame {
  let open_tail = matches!(context, FrameContext::Cursor(_))
    && decode_open_section_head(section, at, seal).is_some_and(|(_, declared_len)| {
      open_record_exceeds_file(bytes_at, declared_len, remaining_sections, len)
    });
  if open_tail {
    SectionsFrame::UnwrittenTail { prior_sections }
  } else {
    SectionsFrame::Broken
  }
}

/// Frames one section head at `at` within a file of `len` bytes under `(seal, context)`.
/// An all-zero head is always `Broken`; only a genuinely authenticated open-section head at
/// `FrameContext::Cursor` whose declared remaining record exceeds `len` returns `UnwrittenTail`.
fn step_section<F: BlockFile>(
  file: &F,
  (at, len): (u64, u64),
  (prior_sections, remaining_sections): (u16, u16),
  seal: &[u8; SEAL_BYTES],
  context: &mut FrameContext<'_>,
) -> Result<SectionsFrame, LogError> {
  let Some(bytes_at) = fits_after(at, SECTION_HEAD_BYTES, len)? else {
    return Ok(SectionsFrame::Broken);
  };
  if !spend_read(context.budget()) {
    return Ok(SectionsFrame::BudgetExhausted);
  }
  let mut section = [0u8; SECTION_HEAD_BYTES];
  file.read_exact_at(&mut section, at)?;
  if let Some((_, section_len, _)) = decode_section_head(&section, at, seal) {
    let next = bytes_at
      .checked_add(section_len)
      .filter(|past| *past <= len);
    return Ok(next.map_or(SectionsFrame::Broken, SectionsFrame::Complete));
  }
  Ok(classify_non_closed_section(
    &section,
    (at, bytes_at, len),
    (prior_sections, remaining_sections),
    seal,
    context,
  ))
}

/// Walks `sections` section heads from `at` without reading payload bytes, charging each head read
/// to `context`'s budget.
fn frame_sections_budgeted<F: BlockFile>(
  file: &F,
  (mut at, len): (u64, u64),
  sections: u16,
  seal: &[u8; SEAL_BYTES],
  context: &mut FrameContext<'_>,
) -> Result<SectionsFrame, LogError> {
  for prior_sections in 0..sections {
    let remaining_sections = sections.saturating_sub(prior_sections.saturating_add(1));
    match step_section(
      file,
      (at, len),
      (prior_sections, remaining_sections),
      seal,
      context,
    )? {
      SectionsFrame::Complete(next) => at = next,
      other => return Ok(other),
    }
  }
  Ok(SectionsFrame::Complete(at))
}

/// Reads and checks the commit trailer at `at` for a record spanning `[offset, past)`, charging
/// one read to `context`'s budget so zero-section trailer storms remain bounded.
fn frame_trailer<F: BlockFile>(
  file: &F,
  (offset, at, past): (u64, u64, u64),
  (header, chain): (Header, RecordChain),
  context: &mut FrameContext<'_>,
) -> Result<Frame, LogError> {
  if !spend_read(context.budget()) {
    return Ok(Frame::BudgetExhausted);
  }
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, at)?;
  let Some((recorded, record_len)) = decode_trailer(&trailer) else {
    return Ok(Frame::Broken);
  };
  if past.checked_sub(offset) != Some(record_len) {
    return Ok(Frame::Broken);
  }
  Ok(Frame::Committed(Framed {
    header,
    chain,
    recorded,
    past,
  }))
}

/// Frames the sections and commit trailer following an already-decoded header at `offset`.
fn frame_decoded_header<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  (header, chain): (Header, RecordChain),
  seal: &[u8; SEAL_BYTES],
  context: &mut FrameContext<'_>,
) -> Result<Frame, LogError> {
  let Some(start) = fits_after(offset, HEADER_BYTES, len)? else {
    return Ok(Frame::Broken);
  };
  let at = match frame_sections_budgeted(file, (start, len), header.sections, seal, context)? {
    SectionsFrame::Complete(at) => at,
    SectionsFrame::UnwrittenTail { prior_sections } => {
      return Ok(Frame::UnwrittenTail { prior_sections });
    }
    SectionsFrame::Broken => return Ok(Frame::Broken),
    SectionsFrame::BudgetExhausted => return Ok(Frame::BudgetExhausted),
  };
  let Some(past) = fits_after(at, TRAILER_BYTES, len)? else {
    return Ok(Frame::Broken);
  };
  frame_trailer(file, (offset, at, past), (header, chain), context)
}

/// Confirms an `UnwrittenTail` found after `prior_sections` closed sections: verifies each prior
/// section's CRC under `budget` when `prior_sections > 0` so damage in an earlier section falls
/// back to resync while repeated broken open-tail storms stay linearly bounded.
fn verify_unwritten_tail<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  (seal, head_bytes): (&[u8; SEAL_BYTES], &[u8; HEADER_BYTES]),
  prior_sections: u16,
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<Verify, LogError> {
  if prior_sections == 0 {
    return Ok(Verify::UnwrittenTail);
  }
  let mut identity = new_record_hasher(seal, offset, head_bytes);
  let start = offset_after(offset, HEADER_BYTES)?;
  let verified = sections_verified(
    file,
    (start, len),
    prior_sections,
    seal,
    &mut identity,
    budget,
    buffer,
  )?;
  Ok(match verified {
    SectionsVerified::Complete(_) => Verify::UnwrittenTail,
    SectionsVerified::Failed => Verify::Broken,
    SectionsVerified::BudgetExhausted => Verify::BudgetExhausted,
  })
}

/// Verifies every section's CRC and the whole-record keyed BLAKE3 identity for a framed record,
/// charging payload reads to `budget` and returning [`Verify::BudgetExhausted`] (never
/// [`Verify::Damaged`]) when the recovery-wide payload budget runs out.
fn verify_committed<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  (seal, head_bytes): (&[u8; SEAL_BYTES], &[u8; HEADER_BYTES]),
  framed: &Framed,
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<Verify, LogError> {
  let mut identity = new_record_hasher(seal, offset, head_bytes);
  let start = offset_after(offset, HEADER_BYTES)?;
  let verified_end = match sections_verified(
    file,
    (start, len),
    framed.header.sections,
    seal,
    &mut identity,
    budget,
    buffer,
  )? {
    SectionsVerified::Complete(at) => Some(at),
    SectionsVerified::Failed => None,
    SectionsVerified::BudgetExhausted => return Ok(Verify::BudgetExhausted),
  };
  let Some(record_len) = framed.past.checked_sub(offset) else {
    return Ok(Verify::Broken);
  };
  let end_matches =
    verified_end.is_some_and(|at| offset_after(at, TRAILER_BYTES).ok() == Some(framed.past));
  if end_matches && *identity.finalize().as_bytes() == framed.recorded {
    Ok(Verify::Valid(Located {
      offset,
      header: framed.header,
      identity: framed.recorded,
      len: record_len,
      flush_ns: 0,
      durable_end_at_write: framed.chain.durable_end_at_write,
      prev_identity_prefix: framed.chain.prev_identity_prefix,
    }))
  } else {
    Ok(Verify::Damaged {
      next: framed.past,
      chain: framed.chain,
      recorded_prefix: id_prefix(&framed.recorded),
    })
  }
}

/// Frames and verifies a record whose header has already been decoded at `offset`.
fn verify_decoded_header<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  (header, chain, head_bytes): (Header, RecordChain, [u8; HEADER_BYTES]),
  seal: &[u8; SEAL_BYTES],
  mut context: FrameContext<'_>,
  buffer: &mut Vec<u8>,
) -> Result<Verify, LogError> {
  match frame_decoded_header(file, (offset, len), (header, chain), seal, &mut context)? {
    Frame::Broken => Ok(Verify::Broken),
    Frame::BudgetExhausted => Ok(Verify::BudgetExhausted),
    Frame::UnwrittenTail { prior_sections } => match context {
      FrameContext::Cursor(budget) => verify_unwritten_tail(
        file,
        (offset, len),
        (seal, &head_bytes),
        prior_sections,
        budget,
        buffer,
      ),
      FrameContext::Resync(_) => Ok(Verify::Broken),
    },
    Frame::Committed(framed) => verify_committed(
      file,
      (offset, len),
      (seal, &head_bytes),
      &framed,
      context.budget(),
      buffer,
    ),
  }
}

/// Checks whether `prefix` at offset `0` is a valid `SLSE` store preamble matching `seal`.
fn matching_preamble_at_zero(offset: u64, prefix: &[u8], seal: &[u8; SEAL_BYTES]) -> Option<u64> {
  if offset != 0 {
    return None;
  }
  let head = prefix.get(..SEAL_PREAMBLE_BYTES)?;
  (decode_seal_preamble(head) == SealPreamble::Valid(*seal))
    .then(|| offset_after(0, SEAL_PREAMBLE_BYTES).ok())
    .flatten()
}

/// Checks whether `prefix` at `offset` starts with a valid `SLSF` sync-proof fence marker under `seal`.
fn matching_sync_fence(offset: u64, prefix: &[u8], seal: &[u8; SEAL_BYTES]) -> Option<SyncFence> {
  let bytes: [u8; SYNC_FENCE_BYTES] = prefix.get(..SYNC_FENCE_BYTES)?.try_into().ok()?;
  decode_sync_fence(&bytes, offset, seal)
}

/// Checks a tail shorter than [`HEADER_BYTES`] for either an offset-0 `SLSE` store preamble or an
/// authenticated [`SYNC_FENCE_BYTES`]-byte `SLSF` sync-proof fence marker.
fn verify_short_frame<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
) -> Result<Verify, LogError> {
  if offset == 0 && fits_after(0, SEAL_PREAMBLE_BYTES, len)?.is_some() {
    let mut preamble = [0u8; SEAL_PREAMBLE_BYTES];
    file.read_exact_at(&mut preamble, 0)?;
    if let Some(next) = matching_preamble_at_zero(0, &preamble, seal) {
      return Ok(Verify::Preamble { next });
    }
  }
  if fits_after(offset, SYNC_FENCE_BYTES, len)?.is_some() {
    let mut fence = [0u8; SYNC_FENCE_BYTES];
    file.read_exact_at(&mut fence, offset)?;
    if let Some(decoded) = decode_sync_fence(&fence, offset, seal) {
      return Ok(Verify::SyncFence(decoded));
    }
  }
  Ok(Verify::Broken)
}

/// Reads and verifies the record (or `SLSE` preamble / `SLSF` sync fence) at `offset` in a file
/// of `len` bytes against `(offset, seal)`, charging section-head, trailer, and payload
/// verification reads to `budget`.
fn verify_at<F: BlockFile>(
  file: &F,
  (offset, len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
  buffer: &mut Vec<u8>,
) -> Result<Verify, LogError> {
  if fits_after(offset, HEADER_BYTES, len)?.is_none() {
    return verify_short_frame(file, (offset, len), seal);
  }
  let mut head_bytes = [0u8; HEADER_BYTES];
  file.read_exact_at(&mut head_bytes, offset)?;
  let Some((header, chain)) = decode_header_with_chain(&head_bytes, offset, seal) else {
    if let Some(next) = matching_preamble_at_zero(offset, &head_bytes, seal) {
      return Ok(Verify::Preamble { next });
    }
    return Ok(
      matching_sync_fence(offset, &head_bytes, seal).map_or(Verify::Broken, Verify::SyncFence),
    );
  };
  verify_decoded_header(
    file,
    (offset, len),
    (header, chain, head_bytes),
    seal,
    FrameContext::Cursor(budget),
    buffer,
  )
}

/// First offset at or after `from` in `chunk` where [`MAGIC`] begins, if any.
fn find_magic(chunk: &[u8], from: usize) -> Option<usize> {
  let tail = chunk.get(from..)?;
  let relative = tail
    .windows(MAGIC.len())
    .position(|window| window == MAGIC)?;
  from.checked_add(relative)
}

/// First offset at or after `from` in `chunk` where either [`MAGIC`] (`false`) or
/// [`SYNC_FENCE_MAGIC`] (`true`) begins, in strictly ascending offset order.
fn find_magic_or_fence(chunk: &[u8], from: usize) -> Option<(usize, bool)> {
  let tail = chunk.get(from..)?;
  let relative = tail
    .windows(MAGIC.len())
    .position(|window| window == MAGIC || window == SYNC_FENCE_MAGIC)?;
  let at = from.checked_add(relative)?;
  let is_fence = chunk.get(at..at.saturating_add(MAGIC.len())) == Some(SYNC_FENCE_MAGIC.as_slice());
  Some((at, is_fence))
}

/// Checks one in-memory [`MAGIC`] candidate at `chunk[at..at + HEADER_BYTES]`, rejecting false
/// occurrences against `(candidate, seal)` without touching disk and refunding `budget` when the
/// candidate verifies as [`Verify::Valid`].
fn probe_candidate<F: BlockFile>(
  file: &F,
  (candidate, len): (u64, u64),
  head_slice: &[u8],
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
  verify_buf: &mut Vec<u8>,
) -> Result<Option<ChunkProbe>, LogError> {
  let Ok(head_bytes): Result<[u8; HEADER_BYTES], _> = head_slice.try_into() else {
    return Ok(None);
  };
  let Some((header, chain)) = decode_header_with_chain(&head_bytes, candidate, seal) else {
    return Ok(None);
  };
  let saved_budget = *budget;
  match verify_decoded_header(
    file,
    (candidate, len),
    (header, chain, head_bytes),
    seal,
    FrameContext::Resync(budget),
    verify_buf,
  )? {
    Verify::Valid(located) => {
      *budget = saved_budget;
      Ok(Some(ChunkProbe::Found(located)))
    }
    Verify::BudgetExhausted => Ok(Some(ChunkProbe::BudgetExhausted)),
    // Never jump past a `Damaged` or `UnwrittenTail` candidate during resync; advance one byte to
    // preserve linearity and prevent crafted headers from skipping healthy trailing siblings.
    Verify::Preamble { .. }
    | Verify::SyncFence(_)
    | Verify::Damaged { .. }
    | Verify::UnwrittenTail
    | Verify::Broken => Ok(None),
  }
}

/// Checks one in-memory [`SYNC_FENCE_MAGIC`] candidate at `chunk[at..at + SYNC_FENCE_BYTES]`.
fn probe_fence_candidate(
  candidate: u64,
  fence_slice: &[u8],
  seal: &[u8; SEAL_BYTES],
) -> Option<ChunkProbe> {
  let fence_bytes: [u8; SYNC_FENCE_BYTES] = fence_slice.try_into().ok()?;
  decode_sync_fence(&fence_bytes, candidate, seal).map(ChunkProbe::SyncFence)
}

/// Probes every [`MAGIC`] and [`SYNC_FENCE_MAGIC`] candidate inside `chunk` (starting at `scan`)
/// in ascending offset order, rejecting false headers/fences in memory and enforcing `budget` so
/// total work stays linear.
fn probe_chunk<F: BlockFile>(
  file: &F,
  (scan, len): (u64, u64),
  chunk: &[u8],
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
  verify_buf: &mut Vec<u8>,
) -> Result<ChunkProbe, LogError> {
  let mut pos = 0usize;
  while let Some((at, is_fence)) = find_magic_or_fence(chunk, pos) {
    if at.saturating_add(SYNC_FENCE_BYTES) > chunk.len() {
      break;
    }
    let candidate = offset_after(scan, at)?;
    let found = if is_fence {
      chunk
        .get(at..at.saturating_add(SYNC_FENCE_BYTES))
        .and_then(|slice| probe_fence_candidate(candidate, slice, seal))
    } else if let Some(head_slice) = chunk.get(at..at.saturating_add(HEADER_BYTES)) {
      probe_candidate(file, (candidate, len), head_slice, seal, budget, verify_buf)?
    } else {
      None
    };
    if let Some(hit) = found {
      return Ok(hit);
    }
    pos = at.saturating_add(1);
  }
  Ok(ChunkProbe::Exhausted)
}

/// Derived linear budget for section-head reads across a resync scan from `scan_start` to `len`:
/// at most one section-head read per [`SECTION_HEAD_BYTES`] of scanned bytes, plus one.
fn resync_section_budget(scan_start: u64, len: u64) -> Result<u64, LogError> {
  let head_bytes = u64::try_from(SECTION_HEAD_BYTES).map_err(|_| LogError::TooLarge)?;
  Ok(
    len
      .saturating_sub(scan_start)
      .checked_div(head_bytes)
      .unwrap_or(0)
      .saturating_add(1),
  )
}

/// Outcome of scanning linearly from `scan_start` for the next committed record or `SLSF` fence.
enum ResyncOutcome {
  /// Found a verified committed record.
  Found(Located),
  /// Found an authenticated `SLSF` sync-proof fence marker.
  SyncFence(SyncFence),
  /// Reached EOF with no further verified committed record or sync fence.
  Eof,
  /// Stopped early because the recovery-wide linear read budget ran out.
  BudgetExhausted,
}

/// Scans linearly from `scan_start` through the monotonic [`ScanWindow`] (overlapping by
/// [`HEADER_OVERLAP`] bytes in memory so every candidate header or `SLSF` fence lies wholly in
/// memory without re-reading bytes across repeated resyncs) for the next `(offset, seal)`-verified
/// committed record or `SLSF` sync fence, returning [`ResyncOutcome::Eof`] at EOF or
/// [`ResyncOutcome::BudgetExhausted`] when `budget` runs out.
fn resync_from<F: BlockFile>(
  file: &F,
  (scan_start, len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  budget: &mut ResyncBudget,
  (scan_window, verify_buf): (&mut ScanWindow, &mut Vec<u8>),
) -> Result<ResyncOutcome, LogError> {
  let overlap = u64::try_from(HEADER_OVERLAP).map_err(|_| LogError::TooLarge)?;
  let min_hit = u64::try_from(SYNC_FENCE_BYTES).map_err(|_| LogError::TooLarge)?;
  let mut scan = scan_start;
  while scan.checked_add(min_hit).is_some_and(|need| need <= len) {
    let chunk = scan_window.slice_at(file, scan, len)?;
    let read = u64::try_from(chunk.len()).map_err(|_| LogError::TooLarge)?;
    match probe_chunk(file, (scan, len), chunk, seal, budget, verify_buf)? {
      ChunkProbe::Found(located) => return Ok(ResyncOutcome::Found(located)),
      ChunkProbe::SyncFence(fence) => return Ok(ResyncOutcome::SyncFence(fence)),
      ChunkProbe::BudgetExhausted => {
        slates_machine::log_line!(
          "slates-store: changeset log stopped resync from offset {scan_start}: resync read budget exhausted"
        );
        return Ok(ResyncOutcome::BudgetExhausted);
      }
      ChunkProbe::Exhausted => {
        if scan.checked_add(read).is_none_or(|end| end >= len) {
          break;
        }
        let step = read.saturating_sub(overlap).max(1);
        scan = scan.checked_add(step).ok_or(LogError::TooLarge)?;
      }
    }
  }
  Ok(ResyncOutcome::Eof)
}

/// Extracts the [`PREV_ID_BYTES`]-byte chain prefix from a full 32-byte record identity.
pub(crate) fn id_prefix(identity: &[u8; IDENTITY]) -> [u8; PREV_ID_BYTES] {
  get_array::<PREV_ID_BYTES>(identity, 0).unwrap_or([0u8; PREV_ID_BYTES])
}

/// Infers the recovery [`AnchorSeed`] at `from` by reading at most the prior committed record's
/// `SLCC` trailer ending at `from` and its `(prev_start, seal)` header. When the prior record
/// verifies, `min_durable_end` seeds directly from its `durable_end_at_write` (supporting mid-batch
/// anchors even if the record at `from` is `Verify::Broken`); when the pre-anchor trailer or header
/// does not verify, marks [`AnchorDurability::UnverifiedPrior`] so a contiguous mid-batch record at
/// `from` awaits proof from a later record or `SLSF` sync fence.
fn infer_anchor_from_log<F: BlockFile>(
  file: &F,
  from: u64,
  seal: &[u8; SEAL_BYTES],
) -> Result<AnchorSeed, LogError> {
  if from < MIN_RECORD_BYTES {
    return Ok(AnchorSeed {
      min_durable_end: from,
      durability: AnchorDurability::Known,
      expected_prev_id: Some([0u8; PREV_ID_BYTES]),
      last_identity_prefix: [0u8; PREV_ID_BYTES],
    });
  }
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let Some(trailer_at) = from.checked_sub(trailer_bytes) else {
    return Ok(AnchorSeed {
      min_durable_end: from,
      durability: AnchorDurability::UnverifiedPrior,
      expected_prev_id: None,
      last_identity_prefix: [0u8; PREV_ID_BYTES],
    });
  };
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((prev_id, prev_len)) = decode_trailer(&trailer) else {
    return Ok(AnchorSeed {
      min_durable_end: from,
      durability: AnchorDurability::UnverifiedPrior,
      expected_prev_id: None,
      last_identity_prefix: [0u8; PREV_ID_BYTES],
    });
  };
  let Some(prev_start) = from
    .checked_sub(prev_len)
    .filter(|_| prev_len >= MIN_RECORD_BYTES)
  else {
    return Ok(AnchorSeed {
      min_durable_end: from,
      durability: AnchorDurability::UnverifiedPrior,
      expected_prev_id: None,
      last_identity_prefix: [0u8; PREV_ID_BYTES],
    });
  };
  let prefix = id_prefix(&prev_id);
  let mut head = [0u8; HEADER_BYTES];
  file.read_exact_at(&mut head, prev_start)?;
  if let Some((_, chain)) = decode_header_with_chain(&head, prev_start, seal)
    && chain.durable_end_at_write <= prev_start
  {
    return Ok(AnchorSeed {
      min_durable_end: chain.durable_end_at_write,
      durability: AnchorDurability::Known,
      expected_prev_id: Some(prefix),
      last_identity_prefix: prefix,
    });
  }
  Ok(AnchorSeed {
    min_durable_end: from,
    durability: AnchorDurability::UnverifiedPrior,
    expected_prev_id: Some(prefix),
    last_identity_prefix: prefix,
  })
}

/// Pure Rules A and B check on a contiguous record at `cursor`:
/// - `chain.durable_end_at_write <= cursor`;
/// - when `expected_prev_id` is `Some(prev)`, `chain.prev_identity_prefix == prev` (Rule B);
/// - `chain.durable_end_at_write >= progress.min_durable_end` (Rule A), or
///   [`ChainCheck::NeedsMidBatchProof`] at `cursor == progress.from` when pre-anchor bytes before
///   `from` did not verify.
fn check_contiguous_chain(cursor: u64, chain: RecordChain, progress: &RecoverState) -> ChainCheck {
  if chain.durable_end_at_write > cursor {
    return ChainCheck::Reject;
  }
  if progress
    .expected_prev_id
    .is_some_and(|prev| chain.prev_identity_prefix != prev)
  {
    return ChainCheck::Reject;
  }
  if chain.durable_end_at_write >= progress.min_durable_end {
    return ChainCheck::Accept;
  }
  if cursor == progress.from && progress.anchor_durability == AnchorDurability::UnverifiedPrior {
    return ChainCheck::NeedsMidBatchProof;
  }
  ChainCheck::Reject
}

/// Emits a verified accepted record and advances every recovery cursor and chain invariant.
fn accept_valid_record<F: BlockFile>(
  file: &F,
  located: &Located,
  progress: &mut RecoverState,
  each: &mut impl FnMut(&F, &Located),
) {
  progress.min_durable_end = progress.min_durable_end.max(located.durable_end_at_write);
  progress.proven_durable_end = progress
    .proven_durable_end
    .max(located.durable_end_at_write);
  progress.anchor_durability = AnchorDurability::Known;
  let anchor = LogAnchor::from_located(located);
  progress.expected_prev_id = Some(anchor.identity_prefix);
  progress.last_identity_prefix = anchor.identity_prefix;
  each(file, located);
  progress.last_anchor = Some(anchor);
  progress.end = located.end();
  progress.cursor = progress.end;
}

/// Structural metadata of a `Verify::Damaged` record frame at `gap_at`.
#[derive(Clone, Copy)]
struct DamagedFrame {
  next: u64,
  chain: RecordChain,
  recorded_prefix: [u8; PREV_ID_BYTES],
}

/// Start offset and trailing record endpoint of a non-empty [`TentativeSpan`].
#[derive(Clone, Copy)]
struct TentativeBounds {
  first_offset: u64,
  last_end: u64,
  last_prefix: [u8; PREV_ID_BYTES],
}

/// O(1) tentative range tracked across a post-gap Rule C proof scan: the earliest tentative record
/// offset to rewind to once proven, the latest tentative record's `(last_end, last_prefix)` so a
/// trailing `SLSF` fence binds cryptographically to the batch's end, and the highest
/// `durable_end_at_write` seen across tentative candidates (preserving Rule A monotonicity).
#[derive(Clone, Copy, Default)]
struct TentativeSpan {
  bounds: Option<TentativeBounds>,
  max_durable_end: u64,
}

impl TentativeSpan {
  fn record(&mut self, located: &Located) {
    let first_offset = self
      .bounds
      .map_or(located.offset, |bounds| bounds.first_offset);
    self.bounds = Some(TentativeBounds {
      first_offset,
      last_end: located.end(),
      last_prefix: id_prefix(&located.identity),
    });
    self.max_durable_end = self.max_durable_end.max(located.durable_end_at_write);
  }

  fn is_empty(self) -> bool {
    self.bounds.is_none()
  }
}

/// Advances recovery past a damaged committed record frame `[gap_at, damaged.next)` without
/// indexing it, preserving its intact header/trailer [`LogAnchor`] for checkpoint boundary checks.
fn accept_damaged_tail_frame(progress: &mut RecoverState, gap_at: u64, damaged: DamagedFrame) {
  progress.skipped = progress.skipped.saturating_add(1);
  let len = damaged.next.saturating_sub(gap_at);
  slates_machine::log_line!(
    "slates-store: changeset log skipped damaged committed record at offset {gap_at} (len {len})"
  );
  progress.last_anchor = Some(LogAnchor {
    offset: gap_at,
    len,
    durable_end_at_write: damaged.chain.durable_end_at_write,
    identity_prefix: damaged.recorded_prefix,
  });
  progress.last_identity_prefix = damaged.recorded_prefix;
  progress.end = damaged.next;
  progress.cursor = damaged.next;
  progress.expected_prev_id = None;
}

/// Accounts for one proven-durable media-fault gap `[gap_at, resumed_at)` before emitting or
/// rewinding to a post-gap record.
fn record_skipped_gap(
  progress: &mut RecoverState,
  gap_at: u64,
  damaged_next: Option<u64>,
  resumed_at: u64,
) {
  progress.skipped = progress.skipped.saturating_add(1);
  if let Some(next) = damaged_next
    && resumed_at == next
  {
    slates_machine::log_line!(
      "slates-store: changeset log skipped damaged committed record at offset {gap_at} (len {})",
      next.saturating_sub(gap_at)
    );
  } else {
    slates_machine::log_line!(
      "slates-store: changeset log resynchronized past corrupt span {gap_at}..{resumed_at}"
    );
  }
}

/// Immediate outcome of inspecting the frame directly at `next` after a `Verify::Damaged` record.
enum PeekAfterDamaged {
  /// Handled completely; outer recovery loop continues (`true`) or stops (`false`).
  Done(bool),
  /// Continue with the unified forward proof scan from `scan_from` with optional tentative span.
  Scan {
    scan_from: u64,
    tentative: TentativeSpan,
  },
}

/// Classifies a `Verify::Valid` record found immediately at `next` after a damaged record at `gap_at`.
fn classify_peek_valid<F: BlockFile>(
  file: &F,
  (gap_at, next): (u64, u64),
  located: &Located,
  progress: &mut RecoverState,
  each: &mut impl FnMut(&F, &Located),
) -> PeekAfterDamaged {
  if located.durable_end_at_write > located.offset
    || located.durable_end_at_write < progress.min_durable_end
  {
    return PeekAfterDamaged::Scan {
      scan_from: located.end(),
      tentative: TentativeSpan::default(),
    };
  }
  progress.proven_durable_end = progress
    .proven_durable_end
    .max(located.durable_end_at_write);
  let proven = (located.durable_end_at_write == located.offset
    && located.durable_end_at_write > gap_at)
    || (located.end() <= progress.proven_durable_end && progress.proven_durable_end > gap_at);
  if proven {
    record_skipped_gap(progress, gap_at, Some(next), located.offset);
    accept_valid_record(file, located, progress, each);
    return PeekAfterDamaged::Done(true);
  }
  let mut tentative = TentativeSpan::default();
  tentative.record(located);
  PeekAfterDamaged::Scan {
    scan_from: located.end(),
    tentative,
  }
}

/// Classifies a consecutive `Verify::Damaged` record found directly at `next` after `gap_at`.
fn classify_peek_damaged(
  (gap_at, next2): (u64, u64),
  damaged: DamagedFrame,
  chain2: RecordChain,
  progress: &mut RecoverState,
) -> PeekAfterDamaged {
  let valid_chain = chain2.durable_end_at_write <= damaged.next
    && chain2.durable_end_at_write >= progress.min_durable_end
    && chain2.prev_identity_prefix == damaged.recorded_prefix;
  let proven =
    chain2.durable_end_at_write == damaged.next || damaged.next <= progress.proven_durable_end;
  if valid_chain && proven {
    progress.proven_durable_end = progress.proven_durable_end.max(chain2.durable_end_at_write);
    accept_damaged_tail_frame(progress, gap_at, damaged);
    progress.expected_prev_id = Some(damaged.recorded_prefix);
    return PeekAfterDamaged::Done(true);
  }
  PeekAfterDamaged::Scan {
    scan_from: next2,
    tentative: TentativeSpan::default(),
  }
}

/// Inspects the frame directly at `damaged.next` following a `Verify::Damaged` record at `gap_at`:
/// handles direct proven-durable continuation (`Valid`, `SyncFence`, or consecutive `Damaged`),
/// uncommitted `UnwrittenTail`, and unsynced tentative records without double-scanning.
fn peek_after_damaged<F: BlockFile>(
  file: &F,
  (gap_at, len): (u64, u64),
  damaged: DamagedFrame,
  progress: &mut RecoverState,
  verify_buf: &mut Vec<u8>,
  each: &mut impl FnMut(&F, &Located),
) -> Result<PeekAfterDamaged, LogError> {
  let saved_budget = progress.budget;
  match verify_at(
    file,
    (damaged.next, len),
    &progress.seal,
    &mut progress.budget,
    verify_buf,
  )? {
    Verify::Valid(located) => {
      progress.budget = saved_budget;
      Ok(classify_peek_valid(
        file,
        (gap_at, damaged.next),
        &located,
        progress,
        each,
      ))
    }
    Verify::SyncFence(fence) => {
      progress.budget = saved_budget;
      if fence.durable_end == damaged.next
        && fence.durable_end > gap_at
        && fence.durable_end >= progress.min_durable_end
        && fence.prev_identity_prefix == damaged.recorded_prefix
      {
        progress.proven_durable_end = progress.proven_durable_end.max(fence.durable_end);
        accept_damaged_tail_frame(progress, gap_at, damaged);
      }
      Ok(PeekAfterDamaged::Done(false))
    }
    Verify::UnwrittenTail => {
      progress.budget = saved_budget;
      accept_damaged_tail_frame(progress, gap_at, damaged);
      slates_machine::log_line!(
        "slates-store: changeset log stopped at uncommitted open tail offset {} ({} trailing bytes)",
        damaged.next,
        len.saturating_sub(damaged.next)
      );
      Ok(PeekAfterDamaged::Done(false))
    }
    Verify::Damaged {
      next: next2,
      chain: chain2,
      ..
    } => {
      progress.budget = saved_budget;
      Ok(classify_peek_damaged(
        (gap_at, next2),
        damaged,
        chain2,
        progress,
      ))
    }
    Verify::BudgetExhausted => {
      progress.budget_exhausted = true;
      Ok(PeekAfterDamaged::Done(false))
    }
    Verify::Broken | Verify::Preamble { .. } => Ok(PeekAfterDamaged::Scan {
      scan_from: damaged.next.saturating_add(1),
      tentative: TentativeSpan::default(),
    }),
  }
}

/// Evaluates one verified post-gap candidate during [`scan_post_gap_proof`], returning
/// `Some(true)` once proven media rot emits or rewinds cleanly, or `None` to keep scanning.
fn try_accept_scan_candidate<F: BlockFile>(
  file: &F,
  (gap_at, damaged_next): (u64, Option<u64>),
  candidate: &Located,
  tentative: &mut TentativeSpan,
  progress: &mut RecoverState,
  each: &mut impl FnMut(&F, &Located),
) -> Option<bool> {
  let min_durable = progress.min_durable_end.max(tentative.max_durable_end);
  if candidate.durable_end_at_write > candidate.offset
    || candidate.durable_end_at_write < min_durable
  {
    return None;
  }
  progress.proven_durable_end = progress
    .proven_durable_end
    .max(candidate.durable_end_at_write);
  if let Some(bounds) = tentative.bounds
    && bounds.first_offset < progress.proven_durable_end
    && progress.proven_durable_end > gap_at
  {
    record_skipped_gap(progress, gap_at, damaged_next, bounds.first_offset);
    progress.cursor = bounds.first_offset;
    progress.expected_prev_id = None;
    return Some(true);
  }
  let candidate_proven = (candidate.durable_end_at_write == candidate.offset
    && candidate.durable_end_at_write > gap_at)
    || (candidate.end() <= progress.proven_durable_end && progress.proven_durable_end > gap_at);
  if candidate_proven {
    record_skipped_gap(progress, gap_at, damaged_next, candidate.offset);
    accept_valid_record(file, candidate, progress, each);
    return Some(true);
  }
  tentative.record(candidate);
  None
}

/// Outcome of checking whether an intact `SLCC` trailer directly before an `SLSF` fence binds a
/// single header-broken committed record spanning `[gap_at, fence.durable_end)` to `fence`.
enum FenceTrailerBind {
  /// Intact `SLCC` trailer directly before `fence.durable_end` matched `fence.prev_identity_prefix`
  /// and spanned `[gap_at, fence.durable_end)`.
  Bound,
  /// No matching trailer bound `[gap_at, fence.durable_end)` to `fence`.
  Unbound,
  /// Recovery-wide linear read budget ran out before reading the trailer.
  BudgetExhausted,
}

/// Checks whether the [`TRAILER_BYTES`] directly preceding `fence.durable_end` decode as a valid
/// `SLCC` trailer for a single committed record starting at `gap_at` whose identity prefix matches
/// `fence.prev_identity_prefix`.
fn probe_fence_trailer_bind<F: BlockFile>(
  file: &F,
  gap_at: u64,
  fence: SyncFence,
  budget: &mut ResyncBudget,
) -> Result<FenceTrailerBind, LogError> {
  let trailer_bytes = u64::try_from(TRAILER_BYTES).map_err(|_| LogError::TooLarge)?;
  let Some(trailer_at) = fence
    .durable_end
    .checked_sub(trailer_bytes)
    .filter(|at| *at >= gap_at)
  else {
    return Ok(FenceTrailerBind::Unbound);
  };
  if !spend_read(budget) {
    return Ok(FenceTrailerBind::BudgetExhausted);
  }
  let mut trailer = [0u8; TRAILER_BYTES];
  file.read_exact_at(&mut trailer, trailer_at)?;
  let Some((identity, record_len)) = decode_trailer(&trailer) else {
    return Ok(FenceTrailerBind::Unbound);
  };
  let bound = record_len >= MIN_RECORD_BYTES
    && id_prefix(&identity) == fence.prev_identity_prefix
    && fence.durable_end.checked_sub(record_len) == Some(gap_at);
  Ok(if bound {
    FenceTrailerBind::Bound
  } else {
    FenceTrailerBind::Unbound
  })
}

/// Evaluates an `SLSF` sync-proof fence encountered with no verified tentative records after
/// `gap_at`: accepts only when bound directly to `damaged_frame` or to an intact `SLCC` trailer
/// spanning `[gap_at, fence.durable_end)`.
fn try_accept_tail_fence<F: BlockFile>(
  file: &F,
  gap_at: u64,
  damaged_frame: Option<DamagedFrame>,
  fence: SyncFence,
  progress: &mut RecoverState,
) -> Result<Option<bool>, LogError> {
  if let Some(damaged) = damaged_frame {
    if damaged.next != fence.durable_end || fence.prev_identity_prefix != damaged.recorded_prefix {
      return Ok(None);
    }
    progress.proven_durable_end = progress.proven_durable_end.max(fence.durable_end);
    accept_damaged_tail_frame(progress, gap_at, damaged);
    return Ok(Some(false));
  }
  match probe_fence_trailer_bind(file, gap_at, fence, &mut progress.budget)? {
    FenceTrailerBind::Bound => {
      progress.proven_durable_end = progress.proven_durable_end.max(fence.durable_end);
      record_skipped_gap(progress, gap_at, Some(fence.durable_end), fence.durable_end);
      Ok(Some(false))
    }
    FenceTrailerBind::Unbound => Ok(None),
    FenceTrailerBind::BudgetExhausted => {
      progress.budget_exhausted = true;
      Ok(Some(false))
    }
  }
}

/// Checks whether `fence` cryptographically closes `bounds`: directly matching the last tentative
/// record `(last_end, last_prefix)` or bridging a single final header/payload-broken committed
/// record spanning `[bounds.last_end, fence.durable_end)` via its intact `SLCC` trailer.
fn tentative_fence_bound<F: BlockFile>(
  file: &F,
  bounds: TentativeBounds,
  fence: SyncFence,
  budget: &mut ResyncBudget,
) -> Result<FenceTrailerBind, LogError> {
  if bounds.last_end == fence.durable_end && bounds.last_prefix == fence.prev_identity_prefix {
    return Ok(FenceTrailerBind::Bound);
  }
  if bounds.last_end < fence.durable_end {
    return probe_fence_trailer_bind(file, bounds.last_end, fence, budget);
  }
  Ok(FenceTrailerBind::Unbound)
}

/// Evaluates an authenticated `SLSF` sync-proof fence found during [`scan_post_gap_proof`],
/// accepting it only when cryptographically bound to the frame ending at `fence.durable_end`:
/// matching `tentative`'s last record (or bridging a single final damaged/header-broken record
/// between `tentative.last_end` and `fence.durable_end` via its intact `SLCC` trailer), or
/// [`try_accept_tail_fence`] when no tentative records precede it.
///
/// Returns `Ok(Some(true))` to rewind once to `tentative.first_offset`, `Ok(Some(false))` to stop
/// cleanly on a bound damaged tail or exhausted budget, or `Ok(None)` when the fence is unbound so
/// scanning continues past it.
fn try_accept_scan_fence<F: BlockFile>(
  file: &F,
  gap_at: u64,
  damaged_frame: Option<DamagedFrame>,
  fence: SyncFence,
  tentative: TentativeSpan,
  progress: &mut RecoverState,
) -> Result<Option<bool>, LogError> {
  let min_durable = progress.min_durable_end.max(tentative.max_durable_end);
  if fence.durable_end <= gap_at || fence.durable_end < min_durable {
    return Ok(None);
  }
  let Some(bounds) = tentative.bounds else {
    return try_accept_tail_fence(file, gap_at, damaged_frame, fence, progress);
  };
  match tentative_fence_bound(file, bounds, fence, &mut progress.budget)? {
    FenceTrailerBind::Bound => {}
    FenceTrailerBind::Unbound => return Ok(None),
    FenceTrailerBind::BudgetExhausted => {
      progress.budget_exhausted = true;
      return Ok(Some(false));
    }
  }
  progress.proven_durable_end = progress.proven_durable_end.max(fence.durable_end);
  record_skipped_gap(
    progress,
    gap_at,
    damaged_frame.map(|frame| frame.next),
    bounds.first_offset,
  );
  progress.cursor = bounds.first_offset;
  progress.expected_prev_id = None;
  Ok(Some(true))
}

/// Finalizes [`scan_post_gap_proof`] when EOF is reached without accepting a post-gap continuation:
/// preserves a damaged committed tail frame at EOF or within `proven_durable_end`, counts and logs
/// any proven-durable loss `[gap_at, progress.proven_durable_end)`, or logs an unpersisted
/// power-loss gap when unverified tentative records trailed `gap_at`.
fn finish_post_gap_scan(
  gap_at: u64,
  damaged_frame: Option<DamagedFrame>,
  tentative: TentativeSpan,
  progress: &mut RecoverState,
) {
  if let Some(damaged) = damaged_frame
    && (tentative.is_empty() || damaged.next <= progress.proven_durable_end)
  {
    accept_damaged_tail_frame(progress, gap_at, damaged);
    return;
  }
  if progress.proven_durable_end > gap_at {
    progress.skipped = progress.skipped.saturating_add(1);
    slates_machine::log_line!(
      "slates-store: changeset log lost proven-durable span {gap_at}..{}",
      progress.proven_durable_end
    );
  } else if !tentative.is_empty() {
    slates_machine::log_line!(
      "slates-store: changeset log stopped at unpersisted power-loss gap offset {gap_at}"
    );
  }
}

/// Scans forward linearly from `scan_start` under `progress.budget` with O(1) extra memory
/// (`tentative: TentativeSpan`) looking for a verified record or `SLSF` sync fence whose
/// `durable_end` proves `[gap_at, ..)` passed `sync_data` before it was written (Rule C).
fn scan_post_gap_proof<F: BlockFile>(
  file: &F,
  (gap_at, scan_start, len): (u64, u64, u64),
  damaged_frame: Option<DamagedFrame>,
  tentative: &mut TentativeSpan,
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
  each: &mut impl FnMut(&F, &Located),
) -> Result<bool, LogError> {
  let mut scan = scan_start;
  while scan < len {
    match resync_from(
      file,
      (scan, len),
      &progress.seal,
      &mut progress.budget,
      (buffers.0, buffers.1),
    )? {
      ResyncOutcome::BudgetExhausted => {
        progress.budget_exhausted = true;
        return Ok(false);
      }
      ResyncOutcome::Eof => break,
      ResyncOutcome::Found(candidate) => {
        if let Some(keep_going) = try_accept_scan_candidate(
          file,
          (gap_at, damaged_frame.map(|frame| frame.next)),
          &candidate,
          tentative,
          progress,
          each,
        ) {
          return Ok(keep_going);
        }
        scan = candidate.end();
      }
      ResyncOutcome::SyncFence(fence) => {
        if let Some(keep_going) =
          try_accept_scan_fence(file, gap_at, damaged_frame, fence, *tentative, progress)?
        {
          return Ok(keep_going);
        }
        scan = offset_after(fence.durable_end, SYNC_FENCE_BYTES)?;
      }
    }
  }
  finish_post_gap_scan(gap_at, damaged_frame, *tentative, progress);
  Ok(false)
}

/// Evaluates one verified candidate during [`prove_midbatch_continuation`], returning `Some(proven)`
/// once `candidate.durable_end_at_write > from`, or advancing `chain_tip` strictly along a
/// contiguous hash-chained batch suffix.
fn step_midbatch_candidate(
  from: u64,
  batch_durable_end: u64,
  candidate: &Located,
  chain_tip: &mut (u64, [u8; PREV_ID_BYTES]),
) -> Option<u64> {
  if candidate.durable_end_at_write > candidate.offset
    || candidate.durable_end_at_write < batch_durable_end
  {
    return None;
  }
  if candidate.durable_end_at_write > from {
    return Some(candidate.durable_end_at_write);
  }
  if candidate.offset == chain_tip.0 && candidate.prev_identity_prefix == chain_tip.1 {
    *chain_tip = (candidate.end(), id_prefix(&candidate.identity));
  }
  None
}

/// Returns `true` when `fence` cryptographically closes the contiguous hash-chained mid-batch
/// suffix ending at `chain_tip` past `from`.
fn midbatch_fence_proves(
  from: u64,
  batch_durable_end: u64,
  chain_tip: (u64, [u8; PREV_ID_BYTES]),
  fence: SyncFence,
) -> bool {
  fence.durable_end > from
    && fence.durable_end >= batch_durable_end
    && chain_tip == (fence.durable_end, fence.prev_identity_prefix)
}

/// Scans forward past a contiguous mid-batch candidate at `from` whose pre-anchor record before
/// `from` could not be verified (`AnchorDurability::UnverifiedPrior`), returning `Some(proven)`
/// once a later verified record proves `durable_end_at_write > from` or an `SLSF` sync fence is
/// strictly bound to the contiguous hash-chained suffix starting at `from`.
fn prove_midbatch_continuation<F: BlockFile>(
  file: &F,
  (from, first_end, len): (u64, u64, u64),
  batch_durable_end: u64,
  first_prefix: [u8; PREV_ID_BYTES],
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
) -> Result<Option<u64>, LogError> {
  let mut scan = first_end;
  let mut chain_tip = (first_end, first_prefix);
  while scan < len {
    match resync_from(
      file,
      (scan, len),
      &progress.seal,
      &mut progress.budget,
      (buffers.0, buffers.1),
    )? {
      ResyncOutcome::BudgetExhausted => {
        progress.budget_exhausted = true;
        return Ok(None);
      }
      ResyncOutcome::Eof => return Ok(None),
      ResyncOutcome::Found(candidate) => {
        if let Some(proven) =
          step_midbatch_candidate(from, batch_durable_end, &candidate, &mut chain_tip)
        {
          return Ok(Some(proven));
        }
        scan = candidate.end();
      }
      ResyncOutcome::SyncFence(fence) => {
        if midbatch_fence_proves(from, batch_durable_end, chain_tip, fence) {
          return Ok(Some(fence.durable_end));
        }
        scan = offset_after(fence.durable_end, SYNC_FENCE_BYTES)?;
      }
    }
  }
  Ok(None)
}

/// Resolves a [`ChainCheck`] result for a contiguous record at `cursor`, running
/// [`prove_midbatch_continuation`] when pre-anchor bytes before `from` were unverified.
fn resolve_contiguous_chain<F: BlockFile>(
  file: &F,
  (cursor, record_end, len): (u64, u64, u64),
  chain: RecordChain,
  record_prefix: [u8; PREV_ID_BYTES],
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
) -> Result<bool, LogError> {
  match check_contiguous_chain(cursor, chain, progress) {
    ChainCheck::Accept => Ok(true),
    ChainCheck::Reject => Ok(false),
    ChainCheck::NeedsMidBatchProof => {
      let Some(proven) = prove_midbatch_continuation(
        file,
        (cursor, record_end, len),
        chain.durable_end_at_write,
        record_prefix,
        progress,
        buffers,
      )?
      else {
        return Ok(false);
      };
      progress.min_durable_end = chain.durable_end_at_write;
      progress.proven_durable_end = progress.proven_durable_end.max(proven);
      progress.anchor_durability = AnchorDurability::Known;
      Ok(true)
    }
  }
}

/// Handles a `Verify::Damaged` record at `cursor`: validates Rules A and B on its intact header,
/// preserves a damaged committed tail at EOF, peeks at `next`, and otherwise enters the unified
/// Rule C post-gap proof scan.
fn handle_damaged_at_cursor<F: BlockFile>(
  file: &F,
  (cursor, len): (u64, u64),
  damaged: DamagedFrame,
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
  each: &mut impl FnMut(&F, &Located),
) -> Result<bool, LogError> {
  if !resolve_contiguous_chain(
    file,
    (cursor, damaged.next, len),
    damaged.chain,
    damaged.recorded_prefix,
    progress,
    (buffers.0, buffers.1),
  )? {
    slates_machine::log_line!(
      "slates-store: changeset log stopped at stale unchained damaged record offset {cursor}"
    );
    return Ok(false);
  }
  progress.proven_durable_end = progress
    .proven_durable_end
    .max(damaged.chain.durable_end_at_write);
  if damaged.next >= len {
    accept_damaged_tail_frame(progress, cursor, damaged);
    return Ok(false);
  }
  let (scan_from, mut tentative) =
    match peek_after_damaged(file, (cursor, len), damaged, progress, buffers.1, each)? {
      PeekAfterDamaged::Done(keep_going) => return Ok(keep_going),
      PeekAfterDamaged::Scan {
        scan_from,
        tentative,
      } => (scan_from, tentative),
    };
  scan_post_gap_proof(
    file,
    (cursor, scan_from, len),
    Some(damaged),
    &mut tentative,
    progress,
    buffers,
    each,
  )
}

/// Handles a `Verify::Valid` record at `cursor`, stopping cleanly if it fails Rules A/B (and
/// mid-batch proof when pre-anchor bytes before `from` were unverified).
fn handle_valid_at_cursor<F: BlockFile>(
  file: &F,
  (cursor, len): (u64, u64),
  located: &Located,
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
  each: &mut impl FnMut(&F, &Located),
) -> Result<bool, LogError> {
  let chain = RecordChain {
    durable_end_at_write: located.durable_end_at_write,
    prev_identity_prefix: located.prev_identity_prefix,
  };
  if !resolve_contiguous_chain(
    file,
    (cursor, located.end(), len),
    chain,
    id_prefix(&located.identity),
    progress,
    buffers,
  )? {
    slates_machine::log_line!(
      "slates-store: changeset log stopped at stale unchained record offset {cursor}"
    );
    return Ok(false);
  }
  accept_valid_record(file, located, progress, each);
  Ok(true)
}

/// Handles a `Verify::SyncFence` marker at `cursor`: confirms its chain binding and halts
/// recovery cleanly at `cursor` (`end == fence.durable_end`) without scanning past the synced end.
fn handle_sync_fence_at_cursor(cursor: u64, fence: SyncFence, progress: &mut RecoverState) {
  let chain_ok = progress
    .expected_prev_id
    .is_none_or(|prev| fence.prev_identity_prefix == prev);
  if chain_ok && fence.durable_end == cursor {
    progress.proven_durable_end = progress.proven_durable_end.max(fence.durable_end);
  }
}

/// Returns `true` when `offset` starts a valid committed record in `file` under `seal`.
fn is_valid_record_at<F: BlockFile>(
  file: &F,
  (offset, file_len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
  verify_buf: &mut Vec<u8>,
) -> Result<bool, LogError> {
  let mut budget = ResyncBudget::for_span(offset, file_len)?;
  Ok(matches!(
    verify_at(file, (offset, file_len), seal, &mut budget, verify_buf)?,
    Verify::Valid(_)
  ))
}

/// Returns `true` when `offset` starts a valid committed record in `file` under `seal`.
pub(crate) fn has_valid_record_at<F: BlockFile>(
  file: &F,
  (offset, file_len): (u64, u64),
  seal: &[u8; SEAL_BYTES],
) -> Result<bool, LogError> {
  let mut verify_buf = Vec::new();
  is_valid_record_at(file, (offset, file_len), seal, &mut verify_buf)
}

/// Returns `true` when at least one committed record in `[SEAL_PREAMBLE_BYTES, file_len)` of
/// `file` verifies as [`Verify::Valid`] under `seal`: checks `hint_offset` (from `rows`) first
/// when present, and falls back to linear [`resync_from`] (so stores copied to a new directory
/// retain recovery over records written under a prior grant, verified by the 256-bit keyed BLAKE3
/// `seal` digest).
pub(crate) fn verify_seal_matches_log<F: BlockFile>(
  file: &F,
  file_len: u64,
  seal: &[u8; SEAL_BYTES],
  hint_offset: Option<u64>,
) -> Result<bool, LogError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if file_len <= preamble_len {
    return Ok(false);
  }
  let mut verify_buf = Vec::new();
  if let Some(hint) = hint_offset.filter(|off| *off >= preamble_len && *off < file_len)
    && is_valid_record_at(file, (hint, file_len), seal, &mut verify_buf)?
  {
    return Ok(true);
  }
  let mut scan_window = ScanWindow::new();
  let mut budget = ResyncBudget::for_span(preamble_len, file_len)?;
  Ok(matches!(
    resync_from(
      file,
      (preamble_len, file_len),
      seal,
      &mut budget,
      (&mut scan_window, &mut verify_buf),
    )?,
    ResyncOutcome::Found(_)
  ))
}

/// Returns `true` when `bytes` at `progress.end` decode as an intact [`SYNC_FENCE_BYTES`]-byte
/// `SLSF` sync-proof fence bound to `progress.end`, `progress.seal`, and its authenticated chain
/// tip.
fn is_bound_sync_fence(bytes: &[u8; SYNC_FENCE_BYTES], progress: &RecoverState) -> bool {
  let Some(expected_prefix) = progress
    .expected_prev_id
    .or_else(|| progress.last_anchor.map(|anchor| anchor.identity_prefix))
  else {
    return false;
  };
  decode_sync_fence(bytes, progress.end, &progress.seal)
    .is_some_and(|fence| fence.prev_identity_prefix == expected_prefix)
}

/// Inspects up to the first [`SYNC_FENCE_BYTES`] bytes at `progress.end`, returning the offset
/// from which remaining bytes to `len` must all be zero, or `None` when a non-zero leading
/// [`SYNC_FENCE_BYTES`]-byte block is not a bound `SLSF` sync-proof fence.
fn clean_tail_prefix_end<F: BlockFile>(
  file: &F,
  len: u64,
  progress: &RecoverState,
) -> Result<Option<u64>, LogError> {
  let fence_len = u64::try_from(SYNC_FENCE_BYTES).map_err(|_| LogError::TooLarge)?;
  if len.saturating_sub(progress.end) < fence_len {
    return Ok(Some(progress.end));
  }
  let mut head = [0u8; SYNC_FENCE_BYTES];
  file.read_exact_at(&mut head, progress.end)?;
  if is_bound_sync_fence(&head, progress) || head.iter().all(|byte| *byte == 0) {
    return Ok(Some(
      progress
        .end
        .checked_add(fence_len)
        .ok_or(LogError::TooLarge)?,
    ));
  }
  Ok(None)
}

/// Returns `true` when every byte in `[from, end)` is zero, reading in bounded [`VERIFY_PIECE`]
/// chunks and stopping immediately on the first non-zero byte without writing or syncing `file`.
fn is_all_zero_span<F: BlockFile>(
  file: &F,
  (from, end): (u64, u64),
  buffer: &mut Vec<u8>,
) -> Result<bool, LogError> {
  let piece_cap = u64::try_from(VERIFY_PIECE).map_err(|_| LogError::TooLarge)?;
  let mut at = from;
  while at < end {
    let take =
      usize::try_from(end.saturating_sub(at).min(piece_cap)).map_err(|_| LogError::TooLarge)?;
    buffer.resize(take, 0);
    file.read_exact_at(buffer, at)?;
    if buffer.iter().any(|byte| *byte != 0) {
      return Ok(false);
    }
    let step = u64::try_from(take).map_err(|_| LogError::TooLarge)?;
    at = at.checked_add(step).ok_or(LogError::TooLarge)?;
  }
  Ok(true)
}

/// Classifies any bytes remaining in `[progress.end, len)` after recovery finishes: returns
/// [`TailState::Clean`] at EOF (`len <= progress.end`), when `[progress.end, len)` holds an
/// optional intact [`SYNC_FENCE_BYTES`]-byte `SLSF` sync-proof fence bound to `progress.end` and
/// its authenticated chain tip followed by only zero bytes to EOF, or when every byte in
/// `[progress.end, len)` is already zero (for instance, after a prior session's finished
/// [`ChangesetLog::clear_stale_tail`]); returns [`TailState::Stale`] on the first non-zero byte
/// outside a bound `SLSF` at `progress.end`.
fn classify_tail_state<F: BlockFile>(
  file: &F,
  len: u64,
  progress: &RecoverState,
  buffer: &mut Vec<u8>,
) -> Result<TailState, LogError> {
  if len <= progress.end {
    return Ok(TailState::Clean);
  }
  let clean = match clean_tail_prefix_end(file, len, progress)? {
    Some(zero_from) => zero_from == len || is_all_zero_span(file, (zero_from, len), buffer)?,
    None => false,
  };
  Ok(if clean {
    TailState::Clean
  } else {
    TailState::Stale { tail_end: len }
  })
}

/// Runs one step of [`ChangesetLog::recover_sealed`] / [`ChangesetLog::recover_sealed_from_anchor`];
/// returns `false` when recovery stops cleanly.
fn step_recover<F: BlockFile>(
  file: &F,
  len: u64,
  progress: &mut RecoverState,
  buffers: (&mut ScanWindow, &mut Vec<u8>),
  each: &mut impl FnMut(&F, &Located),
) -> Result<bool, LogError> {
  let cursor = progress.cursor;
  let saved_budget = progress.budget;
  match verify_at(
    file,
    (cursor, len),
    &progress.seal,
    &mut progress.budget,
    buffers.1,
  )? {
    Verify::Preamble { next } => {
      progress.budget = saved_budget;
      progress.end = next;
      progress.cursor = next;
      progress.min_durable_end = progress.min_durable_end.max(next);
      progress.proven_durable_end = progress.proven_durable_end.max(next);
      progress.anchor_durability = AnchorDurability::Known;
      progress.expected_prev_id = Some([0u8; PREV_ID_BYTES]);
      progress.last_identity_prefix = [0u8; PREV_ID_BYTES];
      Ok(true)
    }
    Verify::SyncFence(fence) => {
      progress.budget = saved_budget;
      handle_sync_fence_at_cursor(cursor, fence, progress);
      Ok(false)
    }
    Verify::Valid(located) => {
      progress.budget = saved_budget;
      handle_valid_at_cursor(file, (cursor, len), &located, progress, buffers, each)
    }
    Verify::Damaged {
      next,
      chain,
      recorded_prefix,
    } => {
      progress.budget = saved_budget;
      handle_damaged_at_cursor(
        file,
        (cursor, len),
        DamagedFrame {
          next,
          chain,
          recorded_prefix,
        },
        progress,
        buffers,
        each,
      )
    }
    Verify::UnwrittenTail => {
      progress.budget = saved_budget;
      slates_machine::log_line!(
        "slates-store: changeset log stopped at uncommitted open tail offset {cursor} ({} trailing bytes)",
        len.saturating_sub(cursor)
      );
      Ok(false)
    }
    Verify::BudgetExhausted => {
      progress.budget_exhausted = true;
      slates_machine::log_line!(
        "slates-store: changeset log stopped recovery at offset {cursor}: read budget exhausted"
      );
      Ok(false)
    }
    Verify::Broken => {
      let mut tentative = TentativeSpan::default();
      scan_post_gap_proof(
        file,
        (cursor, cursor.saturating_add(1), len),
        None,
        &mut tentative,
        progress,
        buffers,
        each,
      )
    }
  }
}

/// Computes the 128-bit keyed BLAKE3 authentication tag for an `SLSF` sync-proof fence marker at
/// `offset` covering `prefix` (`[0..F_MAC]`).
fn sync_fence_mac(
  seal: &[u8; SEAL_BYTES],
  offset: u64,
  prefix: &[u8],
) -> [u8; SYNC_FENCE_MAC_BYTES] {
  let mut hasher = blake3::Hasher::new_keyed(seal);
  hasher.update(SYNC_FENCE_MAC_DOMAIN);
  hasher.update(&offset.to_le_bytes());
  hasher.update(prefix);
  let hash = hasher.finalize();
  get_array::<SYNC_FENCE_MAC_BYTES>(hash.as_bytes(), 0).unwrap_or([0u8; SYNC_FENCE_MAC_BYTES])
}

/// Encodes the [`SYNC_FENCE_BYTES`]-byte authenticated `SLSF` sync-proof fence marker written at
/// `durable_end` right after `sync_data` returns.
fn encode_sync_fence(
  durable_end: u64,
  prev_identity_prefix: [u8; PREV_ID_BYTES],
  seal: &[u8; SEAL_BYTES],
) -> [u8; SYNC_FENCE_BYTES] {
  let mut out = [0u8; SYNC_FENCE_BYTES];
  put_bytes(&mut out, 0, &SYNC_FENCE_MAGIC);
  put_u16(&mut out, F_FORMAT, FORMAT);
  put_u16(&mut out, F_RESERVED, 0);
  put_u64(&mut out, F_DURABLE_END, durable_end);
  put_bytes(&mut out, F_PREV_ID, &prev_identity_prefix);
  let mac = out
    .get(..F_MAC)
    .map_or([0u8; SYNC_FENCE_MAC_BYTES], |prefix| {
      sync_fence_mac(seal, durable_end, prefix)
    });
  put_bytes(&mut out, F_MAC, &mac);
  let crc = out
    .get(..SYNC_FENCE_COVERED)
    .map_or(0, |covered| keyed_offset_crc(seal, durable_end, covered));
  put_u32(&mut out, SYNC_FENCE_COVERED, crc);
  put_u32(&mut out, F_CRC_COMPLEMENT, !crc);
  out
}

/// Decodes and authenticates a [`SYNC_FENCE_BYTES`]-byte `SLSF` sync-proof fence marker at
/// `offset` under `seal`, verifying magic, `FORMAT`, zero reserved bytes, `durable_end == offset`,
/// `(seal, offset)`-keyed CRC-32C + bitwise complement, and 128-bit keyed BLAKE3 MAC.
fn decode_sync_fence(
  bytes: &[u8; SYNC_FENCE_BYTES],
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> Option<SyncFence> {
  if offset < MIN_RECORD_BYTES
    || get_array::<{ SYNC_FENCE_MAGIC.len() }>(bytes, 0) != Some(SYNC_FENCE_MAGIC)
    || get_u16(bytes, F_FORMAT) != Some(FORMAT)
    || get_u16(bytes, F_RESERVED) != Some(0)
  {
    return None;
  }
  let durable_end = get_u64(bytes, F_DURABLE_END)?;
  if durable_end != offset {
    return None;
  }
  let crc = keyed_offset_crc(seal, offset, bytes.get(..SYNC_FENCE_COVERED)?);
  if get_u32(bytes, SYNC_FENCE_COVERED) != Some(crc)
    || get_u32(bytes, F_CRC_COMPLEMENT) != Some(!crc)
  {
    return None;
  }
  let expected_mac = sync_fence_mac(seal, offset, bytes.get(..F_MAC)?);
  if get_array::<SYNC_FENCE_MAC_BYTES>(bytes, F_MAC) != Some(expected_mac) {
    return None;
  }
  Some(SyncFence {
    durable_end,
    prev_identity_prefix: get_array(bytes, F_PREV_ID)?,
  })
}

/// Encodes the 48-byte `SLSE` store seal preamble carrying [`FORMAT`] and `seal`.
pub fn encode_seal_preamble(seal: &[u8; SEAL_BYTES]) -> [u8; SEAL_PREAMBLE_BYTES] {
  let mut out = [0u8; SEAL_PREAMBLE_BYTES];
  put_bytes(&mut out, 0, &SEAL_MAGIC);
  put_u16(&mut out, P_FORMAT, FORMAT);
  put_bytes(&mut out, P_SEAL, seal);
  let crc = out
    .get(..SEAL_PREAMBLE_COVERED)
    .map_or(0, mantle_crc::crc32c);
  put_u32(&mut out, SEAL_PREAMBLE_COVERED, crc);
  put_u32(&mut out, P_CRC_COMPLEMENT, !crc);
  out
}

/// Validates the 48-byte `SLSE` preamble's length and CRC-32C + bitwise complement first so a
/// single-bit flip in `P_FORMAT` classifies as [`SealPreamble::Damaged`], then checks `P_FORMAT`
/// and reserved zero bytes.
fn verify_seal_preamble(prefix: &[u8]) -> SealPreamble {
  if prefix.len() != SEAL_PREAMBLE_BYTES {
    return SealPreamble::Damaged;
  }
  let Some(covered) = prefix.get(..SEAL_PREAMBLE_COVERED) else {
    return SealPreamble::Damaged;
  };
  let expected = mantle_crc::crc32c(covered);
  let crc_ok = get_u32(prefix, SEAL_PREAMBLE_COVERED) == Some(expected)
    && get_u32(prefix, P_CRC_COMPLEMENT) == Some(!expected);
  if !crc_ok {
    return SealPreamble::Damaged;
  }
  let Some(found) = get_u16(prefix, P_FORMAT) else {
    return SealPreamble::Damaged;
  };
  if found != FORMAT {
    return SealPreamble::UnsupportedFormat(found);
  }
  let Some(reserved) = prefix.get(P_RESERVED..P_SEAL) else {
    return SealPreamble::Damaged;
  };
  if reserved.iter().any(|byte| *byte != 0) {
    return SealPreamble::Damaged;
  }
  get_array::<SEAL_BYTES>(prefix, P_SEAL).map_or(SealPreamble::Damaged, SealPreamble::Valid)
}

/// Decodes the leading bytes (`1..=SEAL_PREAMBLE_BYTES`) of a non-empty store changeset log.
pub fn decode_seal_preamble(prefix: &[u8]) -> SealPreamble {
  let Some(magic) = get_array::<{ SEAL_MAGIC.len() }>(prefix, 0) else {
    return SealPreamble::Damaged;
  };
  if magic == SEAL_MAGIC {
    return verify_seal_preamble(prefix);
  }
  if magic == MAGIC
    && let Some(found) = get_u16(prefix, H_FORMAT)
    && found != FORMAT
  {
    return SealPreamble::UnsupportedFormat(found);
  }
  SealPreamble::Damaged
}

fn put_bytes(out: &mut [u8], at: usize, value: &[u8]) {
  if let Some(slot) = at
    .checked_add(value.len())
    .and_then(|end| out.get_mut(at..end))
  {
    slot.copy_from_slice(value);
  }
}

fn put_u16(out: &mut [u8], at: usize, value: u16) {
  put_bytes(out, at, &value.to_le_bytes());
}

fn put_u32(out: &mut [u8], at: usize, value: u32) {
  put_bytes(out, at, &value.to_le_bytes());
}

fn put_u64(out: &mut [u8], at: usize, value: u64) {
  put_bytes(out, at, &value.to_le_bytes());
}

fn get_array<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
  bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn get_u16(bytes: &[u8], at: usize) -> Option<u16> {
  get_array(bytes, at).map(u16::from_le_bytes)
}

fn get_u32(bytes: &[u8], at: usize) -> Option<u32> {
  get_array(bytes, at).map(u32::from_le_bytes)
}

fn get_u64(bytes: &[u8], at: usize) -> Option<u64> {
  get_array(bytes, at).map(u64::from_le_bytes)
}

/// Computes CRC-32C bound to `(seal, offset)` over `covered` (a record header or open-section head).
fn keyed_offset_crc(seal: &[u8; SEAL_BYTES], offset: u64, covered: &[u8]) -> u32 {
  let crc = mantle_crc::crc32c(seal);
  let crc = mantle_crc::crc32c_extend(crc, &offset.to_le_bytes());
  mantle_crc::crc32c_extend(crc, covered)
}

/// Format: the bytes a record's identity begins with, before its first section's label: the file
/// offset it is bound to, then its header.
fn identity_opening(offset: u64, head_bytes: &[u8; HEADER_BYTES]) -> [u8; U64 + HEADER_BYTES] {
  let mut opening = [0u8; U64 + HEADER_BYTES];
  put_u64(&mut opening, 0, offset);
  put_bytes(&mut opening, U64, head_bytes);
  opening
}

/// Initializes a record's keyed BLAKE3 identity hasher bound to `(seal, offset)` and `head_bytes`.
fn new_record_hasher(
  seal: &[u8; SEAL_BYTES],
  offset: u64,
  head_bytes: &[u8; HEADER_BYTES],
) -> blake3::Hasher {
  let mut identity = blake3::Hasher::new_keyed(seal);
  identity.update(&identity_opening(offset, head_bytes));
  identity
}

fn encode_header(
  header: &Header,
  chain: RecordChain,
  offset: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; HEADER_BYTES],
) {
  put_bytes(out, 0, &MAGIC);
  put_u16(out, H_FORMAT, FORMAT);
  put_bytes(out, H_TOOL, &[header.tool.byte()]);
  put_bytes(out, H_FLAGS, &[0]);
  put_bytes(out, H_REPOSITORY, &header.repository.to_le_bytes());
  put_u64(out, H_SEQUENCE, header.sequence);
  put_u64(out, H_JUDGED, header.judged_over);
  put_u64(out, H_GRANT, header.grant);
  put_u64(out, H_WORK, header.work);
  put_u64(out, H_TIME, header.time_ns);
  put_u16(out, H_SECTIONS, header.sections);
  put_u16(out, H_RESERVED, 0);
  put_u64(out, H_DURABLE_END, chain.durable_end_at_write);
  put_bytes(out, H_PREV_ID, &chain.prev_identity_prefix);
  let crc = out
    .get(..HEADER_COVERED)
    .map_or(0, |covered| keyed_offset_crc(seal, offset, covered));
  put_u32(out, HEADER_COVERED, crc);
}

/// Checks the fixed magic, format, flags, zero reserved bytes, and offset/seal-bound CRC-32C of a
/// `FORMAT = 4` record header.
fn header_frame_authentic(
  bytes: &[u8; HEADER_BYTES],
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> bool {
  let Some(covered) = bytes.get(..HEADER_COVERED) else {
    return false;
  };
  get_array::<{ MAGIC.len() }>(bytes, 0) == Some(MAGIC)
    && get_u16(bytes, H_FORMAT) == Some(FORMAT)
    && bytes.get(H_FLAGS) == Some(&0)
    && bytes
      .get(H_RESERVED..H_DURABLE_END)
      .is_some_and(|reserved| reserved.iter().all(|byte| *byte == 0))
    && get_u32(bytes, HEADER_COVERED) == Some(keyed_offset_crc(seal, offset, covered))
}

fn decode_header_with_chain(
  bytes: &[u8; HEADER_BYTES],
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> Option<(Header, RecordChain)> {
  if !header_frame_authentic(bytes, offset, seal) {
    return None;
  }
  let header = Header {
    tool: Tool::from_byte(*bytes.get(H_TOOL)?)?,
    repository: get_array(bytes, H_REPOSITORY).map(u128::from_le_bytes)?,
    sequence: get_u64(bytes, H_SEQUENCE)?,
    judged_over: get_u64(bytes, H_JUDGED)?,
    grant: get_u64(bytes, H_GRANT)?,
    work: get_u64(bytes, H_WORK)?,
    time_ns: get_u64(bytes, H_TIME)?,
    sections: get_u16(bytes, H_SECTIONS)?,
  };
  let chain = RecordChain {
    durable_end_at_write: get_u64(bytes, H_DURABLE_END)?,
    prev_identity_prefix: get_array(bytes, H_PREV_ID)?,
  };
  Some((header, chain))
}

fn decode_header(
  bytes: &[u8; HEADER_BYTES],
  offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> Option<Header> {
  decode_header_with_chain(bytes, offset, seal).map(|(header, _)| header)
}

/// Encodes a 16-byte authenticated open-section head at `head_offset`, written before the
/// section's payload streams and overwritten by [`encode_section_head`] when the section closes.
fn encode_open_section_head(
  kind: SectionKind,
  declared_len: u64,
  head_offset: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; SECTION_HEAD_BYTES],
) {
  put_bytes(out, 0, &[kind.byte(), SECTION_OPEN_FLAG]);
  put_u16(out, S_TAG, 0);
  put_u64(out, S_LEN, declared_len);
  let crc = out
    .get(..S_CRC)
    .map_or(0, |covered| keyed_offset_crc(seal, head_offset, covered));
  put_u32(out, S_CRC, crc);
}

/// Decodes a 16-byte authenticated open-section head at `head_offset` against `(seal, head_offset)`.
fn decode_open_section_head(
  bytes: &[u8; SECTION_HEAD_BYTES],
  head_offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> Option<(SectionKind, u64)> {
  if *bytes.get(S_FLAGS)? != SECTION_OPEN_FLAG
    || bytes.get(S_TAG..S_LEN)?.iter().any(|byte| *byte != 0)
  {
    return None;
  }
  let kind = SectionKind::from_byte(*bytes.first()?)?;
  let declared_len = get_u64(bytes, S_LEN)?;
  if get_u32(bytes, S_CRC)? != keyed_offset_crc(seal, head_offset, bytes.get(..S_CRC)?) {
    return None;
  }
  Some((kind, declared_len))
}

/// Computes the 16-bit keyed BLAKE3 authentication tag (`S_TAG`) binding a closed section head's
/// `(kind_byte, flags, len, crc)` to `(seal, head_offset)`.
fn section_head_tag(
  seal: &[u8; SEAL_BYTES],
  head_offset: u64,
  (kind_byte, flags, len, crc): (u8, u8, u64, u32),
) -> u16 {
  let mut hasher = blake3::Hasher::new_keyed(seal);
  hasher.update(SECTION_HEAD_TAG_DOMAIN);
  hasher.update(&head_offset.to_le_bytes());
  hasher.update(&[kind_byte, flags]);
  hasher.update(&len.to_le_bytes());
  hasher.update(&crc.to_le_bytes());
  let hash = hasher.finalize();
  get_u16(hash.as_bytes(), 0).unwrap_or(0)
}

fn encode_section_head(
  kind: SectionKind,
  len: u64,
  crc: u32,
  head_offset: u64,
  seal: &[u8; SEAL_BYTES],
  out: &mut [u8; SECTION_HEAD_BYTES],
) {
  let kind_byte = kind.byte();
  let tag = section_head_tag(seal, head_offset, (kind_byte, 0, len, crc));
  put_bytes(out, 0, &[kind_byte, 0]);
  put_u16(out, S_TAG, tag);
  put_u64(out, S_LEN, len);
  put_u32(out, S_CRC, crc);
}

/// Decodes a 16-byte closed section head at `head_offset` under `seal` into `(kind, len, crc)`,
/// rejecting non-zero flags, any invalid Hamming(8,4) `S_KIND` tag, and any 16-bit `S_TAG` MAC
/// mismatch (catching each 4-bit `S_KIND` rewrite or length, flags, offset, and CRC corruption
/// with probability `1 - 2^-16` per head under the media-fault threat model before body bytes
/// are read).
pub(crate) fn decode_section_head(
  bytes: &[u8; SECTION_HEAD_BYTES],
  head_offset: u64,
  seal: &[u8; SEAL_BYTES],
) -> Option<(SectionKind, u64, u32)> {
  let flags = *bytes.get(S_FLAGS)?;
  if flags != 0 {
    return None;
  }
  let kind_byte = *bytes.first()?;
  let kind = SectionKind::from_byte(kind_byte)?;
  let tag = get_u16(bytes, S_TAG)?;
  let len = get_u64(bytes, S_LEN)?;
  let crc = get_u32(bytes, S_CRC)?;
  if tag != section_head_tag(seal, head_offset, (kind_byte, flags, len, crc)) {
    return None;
  }
  Some((kind, len, crc))
}

fn encode_trailer(identity: &[u8; IDENTITY], len: u64, out: &mut [u8; TRAILER_BYTES]) {
  put_bytes(out, 0, identity);
  put_bytes(out, T_COMMIT, &COMMIT);
  put_u64(out, T_LEN, len);
  let crc = out.get(..TRAILER_COVERED).map_or(0, mantle_crc::crc32c);
  put_u32(out, TRAILER_COVERED, crc);
}

fn decode_trailer(bytes: &[u8; TRAILER_BYTES]) -> Option<([u8; IDENTITY], u64)> {
  if get_array::<{ COMMIT.len() }>(bytes, T_COMMIT)? != COMMIT {
    return None;
  }
  if get_u32(bytes, TRAILER_COVERED)? != mantle_crc::crc32c(bytes.get(..TRAILER_COVERED)?) {
    return None;
  }
  Some((get_array(bytes, 0)?, get_u64(bytes, T_LEN)?))
}

#[cfg(test)]
mod tests;
