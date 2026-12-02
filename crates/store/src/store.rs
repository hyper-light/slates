//! The store: one granted directory holding the changeset log and the engine that indexes it (A-767 items 3 and 4).
//!
//! **Files.** Both live in the store's directory under its standing grant and are opened only through
//! `slates_land::store_root` (one plain name relative to the granted directory, a new name made durable with the
//! directory): [`LOG_FILE`], the changeset log ([`crate::log`]), and [`ROWS_FILE`], mantle's engine (`ShardDb`,
//! vendored). The store opens no path itself.
//!
//! **A landing** through [`Store::land`] or [`crate::owner::StoreOwner`] validates any `SectionKind::Texts` sections
//! and existing row invariants in `OpenPayloads` before writing the record's commit trailer, appends the changeset to
//! the log and commits it (one flush), then applies its rows to the engine's memtable: the log is the engine's
//! write-ahead log, so the rows need no flush of their own. A refused landing abandons its uncommitted bytes without
//! advancing the log end; [`Store::begin`] + [`Store::applied`] is the lower-level log-append and index primitive
//! without pre-commit `OpenPayloads` buffering. A landing is acknowledged once its commit is durable.
//!
//! **Recovery.** [`LOG_FILE`] opens with a [`SEAL_PREAMBLE_BYTES`]-byte `SLSE` preamble naming its format version and
//! 32-byte random per-store seal, mirrored as a backup `S` row in [`ROWS_FILE`]. Because the seal is stored in the
//! log's own preamble, it detects media faults, torn or misdirected writes, and cross-store or cross-offset splices
//! (not cryptographic tampering by an adversary with read/write access to the log file). Opening the store inspects
//! [`LOG_FILE`] before touching [`ROWS_FILE`], refusing unsupported formats without mutating any file; when
//! [`ROWS_FILE`] is absent, the engine is recreated and rebuilt with every committed record intact and the log
//! byte-identical from [`LOG_FILE`]'s self-contained preamble and records. Otherwise the engine opens at its
//! checkpoint offset (refusing impossible offsets in `1..SEAL_PREAMBLE_BYTES` or
//! `(SEAL_PREAMBLE_BYTES + 1)..(SEAL_PREAMBLE_BYTES + MIN_RECORD_BYTES)`, mid-record checkpoint offsets whose
//! seal-authenticated record boundary does not verify in [`LOG_FILE`], conflicting boundary `C` rows, data rows at
//! `applied == 0`, non-metadata or malformed metadata rows at `applied == SEAL_PREAMBLE_BYTES`, and any malformed or
//! out-of-bounds `S`/`G`/`C`/`P`/`B`/`T`/`H`/`K`/`I` or unknown row before mutating disk) and replays [`LOG_FILE`]
//! from there (refusing if recovery exhausted its linear read budget), deferring preamble self-repair and checkpoint
//! superblock persistence until after replay and grant recording succeed, so no pre-replay validation mutates
//! [`LOG_FILE`] or an existing [`ROWS_FILE`] (rebuilding an absent [`ROWS_FILE`] creates the index file before replay
//! and tight `sizing.memory` memtable rotation may flush unreferenced extents without advancing the superblock) and
//! the rows never name a changeset the log lacks and lack none it holds.
//!
//! **Rows** (item 3), keyed so a repository's rows are one contiguous range: `C`, then the repository and the
//! changeset's sequence (big-endian, a `u128` and a `u64`, so the order of the bytes is the order of the numbers), whose value
//! is the record's offset and length in the log, its identity, its tool byte and its work; `P`, then a payload
//! section's identity (BLAKE3 of its bytes), whose value is where those bytes are in the log and their length, so a
//! landed content is read by identity as a staged one is ([`Store::piece`]); and `B`, then a multi-piece (`> PIECE_BYTES`)
//! payload section's log offset and block index (each big-endian `u64`), whose value is its 32-byte keyed BLAKE3 block
//! digest bound to `(seal, section_offset, section_len, block_idx)`, computed incrementally during streaming landings
//! and giving O(1)-time and O(1)-RAM per-block verification on every disk read. Further copies have the log offset
//! appended to the `P` key so forgetting any copy preserves reads from the others (A-767 C3). The other tables of
//! item 3 (names, versions, object places, derived values) are each tool's, derived from its sections the same way
//! (C4 to C6).

mod payloads;

use std::borrow::Cow;
use std::fmt;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use hyper_block::block::BlockFile;
use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use mantle_engine::rows::Rows;
use mantle_engine::shard_db::ShardDb;
use mantle_engine::store::{Config, MIN_PAGE};
use mantle_engine::trunk::TrunkConfig;
use slates_land::store_root::{StoreRoot, StoreRootRefusal};

use crate::log::{
  Appending, BoundaryHint, ChangesetLog, HEADER_BYTES, Header, Located, LogError, MIN_RECORD_BYTES,
  SEAL_BYTES, SEAL_PREAMBLE_BYTES, SECTION_HEAD_BYTES, Seal, SealPreamble, Section, SectionKind,
  TRAILER_BYTES, Tool, decode_seal_preamble, encode_seal_preamble, has_valid_record_at,
  sections_in, verified_identity_of_section, verify_record_boundary_at, verify_seal_matches_log,
};
use crate::staging::{Identity, Staging};

/// Format: the changeset log's file name in the store's directory.
pub const LOG_FILE: &str = "changesets";
/// Format: the engine's file name in the store's directory.
pub const ROWS_FILE: &str = "rows";
/// Format: the changeset table's tag, the first byte of its keys.
const CHANGESETS: u8 = b'C';
/// Format: the content table's tag: a payload section's identity to its place in the log.
const CONTENTS: u8 = b'P';
/// Format: the block-digest table's tag: per-[`PIECE_BYTES`] keyed BLAKE3 digests for multi-piece payloads.
const BLOCK_DIGESTS: u8 = b'B';
/// Format: the tag of a standing grant's row (A-767's `G`: the grant the store's directory was opened under, R10).
const GRANTS: u8 = b'G';
/// Format: the tag of the store's per-store changeset log seal row (`S`), holding the 32-byte
/// random per-store seal binding record headers, section heads, and keyed BLAKE3 digests in [`LOG_FILE`].
const SEAL_ROW: u8 = b'S';
/// Format: a grant row's key: the tag and the grant's id.
const GRANT_KEY_BYTES: usize = AFTER_TAG + U64;
/// Format: a grant row's value: when it was first issued, the directory's device and inode.
const GRANT_VALUE_BYTES: usize = U64 + U64 + U64;
/// Format: the BLAKE3 key-derivation context of a standing grant's id, from its directory's device and inode.
const GRANT_ID_CONTEXT: &str = "slates 2026-11-20 store standing grant id";
/// Format: domain separator mixed into per-block keyed BLAKE3 digest rows (`B` rows).
const BLOCK_MAC_DOMAIN: &[u8] = b"slates-store-block-v2\0";
/// Format: a `u64` field's width.
const U64: usize = size_of::<u64>();
/// Format: a repository id's width (`u128`, A-515).
const U128: usize = size_of::<u128>();
/// Format: an identity's width (BLAKE3).
const IDENTITY: usize = blake3::OUT_LEN;
/// Format: a row key's first field, after its one-byte tag.
const AFTER_TAG: usize = 1;
/// Format: a block-digest row key's block index, after the tag and section log offset.
const BK_INDEX: usize = AFTER_TAG + U64;
/// Format: a block-digest row's key: the tag, the section's log offset, and the block index.
const BLOCK_KEY_BYTES: usize = BK_INDEX + U64;
/// Format: a content row's key: the tag and the identity.
pub(crate) const CONTENT_KEY_BYTES: usize = AFTER_TAG + IDENTITY;
/// Format: a content row's value: the bytes' offset in the log, then their length.
const CONTENT_VALUE_BYTES: usize = U64 + U64;
/// Format: the most bytes one [`Store::piece`] reads from the log: the read's unit (a caller walks pieces of any length
/// until what it needs is whole), not a tuning of the reader.
pub const PIECE_BYTES: usize = 1 << 16;
/// Format: a changeset row key's sequence, after the tag and the repository.
const K_SEQUENCE: usize = AFTER_TAG + U128;
/// Format: a changeset row's key: the tag, the repository, the sequence.
const KEY_BYTES: usize = K_SEQUENCE + U64;
/// Format: a changeset row value's length, after the offset.
const V_LEN: usize = U64;
/// Format: a changeset row value's identity, after the length.
const V_IDENTITY: usize = V_LEN + U64;
/// Format: a changeset row value's tool byte, after the identity.
const V_TOOL: usize = V_IDENTITY + IDENTITY;
/// Format: a changeset row value's work, after the tool byte.
const V_WORK: usize = V_TOOL + 1;
/// Format: a changeset row's value.
const VALUE_BYTES: usize = V_WORK + U64;
/// Format: the engine's framing of one entry beyond its key and value (mantle's memtable entry: a type byte and a
/// one-byte length varint for each of a key and a value shorter than 128 bytes, as these rows' are).
const ROW_OVERHEAD: usize = 1 + 1 + 1;
/// Bytes of a changeset row in a memtable, including the engine's entry framing.
const CHANGESET_ENTRY_BYTES: usize = KEY_BYTES + VALUE_BYTES + ROW_OVERHEAD;
/// Format: mantle's minimum trunk fanout and leaf entry count (`mantle_engine/src/trunk/mod.rs`).
const MIN_TRUNK_DEGREE: usize = 2;
/// Fewest engine extents [`Store::open`] requires for a fresh store to complete `ShardDb::create`
/// and its initial grant/seal checkpoint without `LimitExceeded` (`vendor/mantle/engine/src/`):
/// extent 0 (permanent superblock, `store/alloc.rs`), generation-1 allocator map held live until
/// generation 2 commits (`store/mod.rs`), initial flushed branch for `S`/`P`/`B`/`G` rows
/// (`branch/mod.rs`: 1 leaf + 1 filter page <= `extent_pages`), initial trunk image
/// (`trunk/mod.rs`: 1 header + 1 blob page <= `extent_pages`), and generation-2 allocator map
/// written copy-on-write before freeing generation 1's map (`store/mod.rs` `checkpoint`).
///
/// Derived: `1 superblock + 1 gen-1 map + 1 branch + 1 trunk + 1 gen-2 map = 5` extents.
const MIN_STORE_EXTENTS: u64 = 5;
/// Shape: scanning 2 keys distinguishes `{}` and `{SEAL_ROW}` from any set containing another key,
/// bounding [`has_non_seal_rows`] to O(1) time and RAM.
const SEAL_CHECK_SCAN_LIMIT: usize = 2;

/// What the store may hold, from its caller: the memory its shard lends it and the disk its grant allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizing {
  /// Bytes of memory the engine's memtable and cache may hold (the shard's learned share, never a fraction of the
  /// machine).
  pub memory: usize,
  /// Bytes the engine's file may grow to (the grant's allowance).
  pub disk: u64,
  /// Bytes of one engine extent, the unit its file grows and its compactions write in: the device's transfer at full
  /// bandwidth, which the caller's machine profile measures (mantle derives it so, node.md §2.7).
  pub extent_bytes: u64,
  /// The engine trunk's fanout, measured on the running hardware by the caller (mantle engine-structure.md §4:
  /// "the fanout F and the memtable size m are measured on the running hardware").
  pub fanout: usize,
}

/// Why the store refused.
#[derive(Debug)]
pub enum StoreError {
  /// The store's directory or one of its files.
  Root(StoreRootRefusal),
  /// The block layer.
  Disk(hyper_block::DiskError),
  /// The changeset log.
  Log(LogError),
  /// The engine.
  Engine(mantle_engine::error::Error),
  /// A sizing the engine cannot take (no memory, a disk too small for one extent).
  Sizing(&'static str),
  /// A row that does not decode.
  BadRow,
  /// A section named a staged content that is not staged.
  NotStaged,
  /// A sliced landing's step named a landing that is not open: committed, abandoned (its client let it go), or
  /// another's.
  NoLanding,
  /// The owner's queue of landings waiting for an open sliced landing is full (the asker's `OwnerError::Busy`).
  Held,
  /// A text's place holds a revlog chunk and the process installed no chunk decoder (`texts::install_chunk_decoder`):
  /// refused, never read as raw.
  NoChunkDecoder,
  /// A text's place holds a revlog chunk that does not decode, or makes more than its text can be.
  Undecodable,
  /// The store could not be opened when its owner started (goal 93; jupiter's red, 2026-11-21): the owner stays and
  /// answers every request with the open's reason, in its words, rather than ending with no word.
  Unopened(Box<str>),
  /// The operating system random source refused to generate the store's per-store seal.
  SealRng,
}

impl fmt::Display for StoreError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Root(refusal) => write!(f, "{refusal}"),
      Self::Disk(error) => write!(f, "{error}"),
      Self::Log(error) => write!(f, "{error}"),
      Self::Engine(error) => write!(f, "the store's engine: {error}"),
      Self::Sizing(what) => write!(f, "the store's sizing: {what}"),
      Self::BadRow => f.write_str("a store row that does not decode"),
      Self::NotStaged => f.write_str("a section named a content that is not staged"),
      Self::Held => f.write_str("the store's owner holds as many landings as it may wait"),
      Self::NoLanding => f.write_str("no such landing is open (committed, abandoned or another's)"),
      Self::NoChunkDecoder => {
        f.write_str("a text held as a revlog chunk, and no chunk decoder installed")
      }
      Self::Undecodable => {
        f.write_str("a text's revlog chunk that does not decode within its length")
      }
      Self::Unopened(reason) => {
        write!(f, "the version-control store could not be opened: {reason}")
      }
      Self::SealRng => f.write_str("the OS random source refused to generate the store seal"),
    }
  }
}

impl std::error::Error for StoreError {}

impl From<StoreRootRefusal> for StoreError {
  fn from(refusal: StoreRootRefusal) -> Self {
    Self::Root(refusal)
  }
}

impl From<hyper_block::DiskError> for StoreError {
  fn from(error: hyper_block::DiskError) -> Self {
    Self::Disk(error)
  }
}

impl From<LogError> for StoreError {
  fn from(error: LogError) -> Self {
    Self::Log(error)
  }
}

impl From<mantle_engine::error::Error> for StoreError {
  fn from(error: mantle_engine::error::Error) -> Self {
    Self::Engine(error)
  }
}

/// A section's bytes for [`Store::land`]: held by the caller, or a content staged in flight.
#[derive(Clone, Copy, Debug)]
pub enum Contents<'a> {
  /// Bytes the caller holds.
  Bytes(&'a [u8]),
  /// A content staged by identity ([`Staging::stage`]).
  Staged(Identity),
}

/// A landed changeset as its row names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Changeset {
  /// The repository.
  pub repository: u128,
  /// Its sequence.
  pub sequence: u64,
  /// The record's offset in the log.
  pub offset: u64,
  /// The record's length.
  pub len: u64,
  /// Its identity.
  pub identity: [u8; 32],
  /// Its tool.
  pub tool: Tool,
  /// Its work.
  pub work: u64,
}

/// Non-vacuity and O(1)-work counters updated by verified disk payload reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PieceMetrics {
  /// Verified disk payload reads completed (single-piece or multi-piece).
  verifications: u64,
  /// Total payload bytes fed to BLAKE3 during verified disk reads.
  bytes_hashed: u64,
}

/// Pure in-memory healing state maintained on [`Store`]: watch sets for unhealthy `T`/`I` rows
/// and payload identities potentially referenced across distinct `(repository, sequence)` owners.
#[derive(Debug, Default)]
struct StoreIndexState {
  watches: crate::texts::UnhealthyWatches,
  shared_payloads: std::collections::HashSet<Identity>,
}

/// The store, open.
#[derive(Debug)]
pub struct Store {
  root: StoreRoot,
  log: ChangesetLog<DeviceFile>,
  rows: ShardDb<DeviceFile>,
  /// Reused for every row's value.
  value: Vec<u8>,
  /// Engine page size derived from the store device's layout block, used for bounded table scans.
  page_size: usize,
  /// The standing grant its directory is written under, as first recorded.
  grant: GrantRow,
  /// Non-vacuity and bytes-hashed counters for verified disk payload reads (A5).
  piece_metrics: PieceMetrics,
  /// Corrupt changeset rows encountered and skipped during checkpoint indexing or row replacement.
  corrupt_rows_skipped: u64,
  /// The log reads that answered places ([`Store::places_bytes`]): the counter its coalescing is held to.
  place_reads: u64,
  /// The engine reads (a lookup, or a page of a scan) that answered versions by their tool ids
  /// ([`Store::texts_by_tools`]): the counter its scan is held to.
  tool_reads: u64,
  /// The buffers every scan of the rows reads into ([`Store::scan_rows`]), kept across scans.
  scan: ScanScratch,
  /// The open landing's keyed sections hashed (both whole-section BLAKE3 identity and per-block
  /// keyed BLAKE3 `B`-row digests for sections past [`PIECE_BYTES`]) as their pieces stream
  /// through [`Store::landing_part`], so [`Store::commit_landing`] writes every `P` and `B` row
  /// with zero log read-back.
  open_payloads: OpenPayloads,
  /// Pure in-memory unhealthy-row watches and shared-payload tracking (empty for healthy
  /// single-owner stores).
  index_state: StoreIndexState,
}

/// Verified metadata and precomputed per-block keyed digests for one keyed section (`Payload`,
/// `Record`, or `Texts`), produced incrementally during streaming landings or in one pass during
/// replay and checkpoint rebuild.
#[derive(Debug)]
struct KnownKeyedSection {
  offset: u64,
  len: u64,
  identity: Identity,
  /// Per-[`PIECE_BYTES`] keyed BLAKE3 digests when `len > PIECE_BYTES`; empty for single-piece sections.
  block_digests: Vec<Identity>,
}

/// Streaming per-[`PIECE_BYTES`] keyed BLAKE3 digest accumulator for one multi-piece keyed section
/// (`section_len > PIECE_BYTES`), supporting arbitrarily sized piece boundaries with zero
/// [`PIECE_BYTES`] scratch buffers and zero log read-back on commit.
#[derive(Debug)]
struct BlockDigestAccumulator {
  seal: Seal,
  section_offset: u64,
  section_len: u64,
  block_idx: u64,
  block_done: usize,
  hasher: Option<blake3::Hasher>,
  digests: Vec<Identity>,
}

impl BlockDigestAccumulator {
  /// Starts accumulating per-[`PIECE_BYTES`] block digests for a multi-piece keyed section at
  /// `(section_offset, section_len)`.
  fn new(seal: [u8; SEAL_BYTES], section_offset: u64, section_len: u64) -> Self {
    Self {
      seal: Seal(seal),
      section_offset,
      section_len,
      block_idx: 0,
      block_done: 0,
      hasher: None,
      digests: Vec::new(),
    }
  }

  /// Finalizes the completed current [`PIECE_BYTES`] block and advances to the next block index.
  fn flush_block(&mut self) {
    if let Some(done) = self.hasher.take() {
      self.digests.push(*done.finalize().as_bytes());
    }
    self.block_idx = self.block_idx.saturating_add(1);
    self.block_done = 0;
  }

  /// Feeds `bytes` into the current [`PIECE_BYTES`] block hasher, flushing finished blocks across
  /// any number of [`PIECE_BYTES`] boundaries.
  fn update(&mut self, mut bytes: &[u8]) {
    while !bytes.is_empty() {
      let hasher = self.hasher.get_or_insert_with(|| {
        start_block_hasher(
          &self.seal.0,
          self.section_offset,
          self.section_len,
          self.block_idx,
        )
      });
      let room = PIECE_BYTES.saturating_sub(self.block_done);
      let take = bytes.len().min(room);
      let Some((head, tail)) = bytes.split_at_checked(take) else {
        break;
      };
      hasher.update(head);
      self.block_done = self.block_done.saturating_add(take);
      bytes = tail;
      if self.block_done == PIECE_BYTES {
        self.flush_block();
      }
    }
  }

  /// Flushes any trailing partial block and returns every block's keyed digest in order.
  fn finish(mut self) -> Vec<Identity> {
    if let Some(done) = self.hasher.take() {
      self.digests.push(*done.finalize().as_bytes());
    }
    self.digests
  }
}

/// Reserves an exact buffer when opening a `SectionKind::Texts` section so
/// [`commit_open_landing_in`] decodes and validates it before committing an `SLCC` trailer.
fn reserve_texts_buffer(kind: SectionKind, len: u64) -> Result<Option<Vec<u8>>, StoreError> {
  if kind != SectionKind::Texts {
    return Ok(None);
  }
  let cap = usize::try_from(len).map_err(|_| StoreError::Sizing("a texts section past memory"))?;
  let mut buf = Vec::new();
  buf
    .try_reserve_exact(cap)
    .map_err(|_| StoreError::Sizing("a texts section past memory"))?;
  Ok(Some(buf))
}

/// Active keyed section being streamed through [`Store::landing_part`].
#[derive(Debug)]
struct OpenKeyedSection {
  offset: u64,
  len: u64,
  hasher: blake3::Hasher,
  blocks: Option<BlockDigestAccumulator>,
  /// Raw `SectionKind::Texts` bytes accumulated in flight so [`commit_open_landing_in`] validates
  /// and decodes them before committing the `SLCC` trailer.
  texts_bytes: Option<Vec<u8>>,
}

/// The keyed sections of the open landing, hashed incrementally as their pieces are written:
/// the one under way and every completed section's identity and multi-piece block digests in order,
/// plus any raw `SectionKind::Texts` sections captured for pre-commit decoding.
#[derive(Debug, Default)]
struct OpenPayloads {
  /// The keyed section being written.
  active: Option<OpenKeyedSection>,
  /// The completed keyed sections written, in order.
  finished: Vec<KnownKeyedSection>,
  /// Completed `SectionKind::Texts` payloads captured in section order for pre-commit decoding.
  finished_texts: Vec<Vec<u8>>,
}

impl OpenPayloads {
  /// Closes any prior keyed section and starts tracking a new section when `kind.keyed()`.
  fn begin_section(
    &mut self,
    kind: SectionKind,
    offset: u64,
    len: u64,
    seal: [u8; SEAL_BYTES],
    texts_bytes: Option<Vec<u8>>,
  ) {
    self.end_section();
    if !kind.keyed() {
      return;
    }
    let piece_cap = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
    let blocks = (len > piece_cap).then(|| BlockDigestAccumulator::new(seal, offset, len));
    self.active = Some(OpenKeyedSection {
      offset,
      len,
      hasher: blake3::Hasher::new(),
      blocks,
      texts_bytes,
    });
  }

  /// Feeds `bytes` into the active keyed section's whole-section hasher, multi-piece block digest
  /// accumulator, and (for `SectionKind::Texts`) raw pre-commit decode buffer.
  fn push_bytes(&mut self, bytes: &[u8]) {
    if let Some(active) = self.active.as_mut() {
      active.hasher.update(bytes);
      if let Some(blocks) = active.blocks.as_mut() {
        blocks.update(bytes);
      }
      if let Some(texts) = active.texts_bytes.as_mut() {
        texts.extend_from_slice(bytes);
      }
    }
  }

  /// Ends the keyed section under way, if one is, preserving its identity, block digests, and any
  /// captured `Texts` bytes.
  fn end_section(&mut self) {
    if let Some(active) = self.active.take() {
      self.finished.push(KnownKeyedSection {
        offset: active.offset,
        len: active.len,
        identity: *active.hasher.finalize().as_bytes(),
        block_digests: active
          .blocks
          .map_or_else(Vec::new, BlockDigestAccumulator::finish),
      });
      if let Some(texts) = active.texts_bytes {
        self.finished_texts.push(texts);
      }
    }
  }

  /// Finishes any open keyed section and takes every completed section's precomputed digests and
  /// captured `Texts` section payloads.
  fn finish(&mut self) -> (Vec<KnownKeyedSection>, Vec<Vec<u8>>) {
    self.end_section();
    (
      core::mem::take(&mut self.finished),
      core::mem::take(&mut self.finished_texts),
    )
  }
}

/// The buffers a scan of the engine's rows reads into, kept by the store across its scans (goal 93, main's ruling of
/// 2026-11-25: hg's 57k clone's system churn was 3.72 GB, 55.8% of it `reserve` under the engine's `scan_inner`, each
/// scan's rows laid in buffers its caller made afresh and grown from nothing). The engine costs a row no allocation once
/// these have grown. They hold at most the largest page a scan read, which a request's asks bound (a fetch's batch, by
/// its asker's room).
#[derive(Debug, Default)]
struct ScanScratch {
  /// The page's rows.
  rows: Rows,
  /// The key the next page begins at.
  next: Vec<u8>,
}

/// A standing grant as the store recorded it (its `G` row, A-767; R10's record of the human's grant): what a landing's
/// header names as its `grant`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantRow {
  /// The grant's id: its directory's device and inode, hashed.
  pub id: u64,
  /// When it was first issued (monotonic ns of the issuing process): kept as first recorded.
  pub issued_ns: u64,
  /// The directory's device.
  pub device: u64,
  /// The directory's inode.
  pub inode: u64,
}

impl Store {
  /// Opens the store in the granted directory `root`, inspecting [`LOG_FILE`]'s `SLSE` preamble
  /// before creating or mutating [`ROWS_FILE`] so unsupported format versions are refused without
  /// touching any file and a deleted `rows` index rebuilds cleanly from the self-contained log.
  /// Records the standing grant `root` was opened under durably as its `G` row on first open.
  pub fn open(root: StoreRoot, sizing: Sizing) -> Result<Self, StoreError> {
    let OpenedStoreFiles {
      log_file,
      mut rows,
      seal,
      applied,
      replay_from,
      page_size,
      seal_written_to_rows,
      repair_preamble,
      open_health,
      shared_payloads,
    } = open_store_files(&root, sizing)?;
    let (mut corrupt_rows_skipped, index_needs_checkpoint) =
      payloads::stage_checkpoint_index(&mut rows, &log_file, (applied, &seal), page_size)?;
    let mut index_state = initialize_open_index_state(
      &mut rows,
      &log_file,
      (applied, &seal, page_size),
      index_needs_checkpoint,
      (open_health, shared_payloads),
    )?;
    let mut replayed = Ok(());
    let mut value = Vec::new();
    let mut buffer = Vec::new();
    let log = ChangesetLog::recover_sealed(log_file, replay_from, seal, |file, located| {
      if replayed.is_ok() {
        replayed = put_rows_from_log(
          &mut rows,
          file,
          (applied.max(located.end()), &seal, page_size),
          located,
          (&mut value, &mut buffer),
          None,
          (&mut corrupt_rows_skipped, &mut index_state),
        );
      }
    })?;
    replayed?;
    if log.budget_exhausted() {
      return Err(StoreError::Log(LogError::Corrupt(
        "resync read budget exhausted",
      )));
    }
    let mut store = Self {
      root,
      log,
      rows,
      value,
      page_size,
      piece_metrics: PieceMetrics::default(),
      corrupt_rows_skipped,
      place_reads: 0,
      tool_reads: 0,
      scan: ScanScratch::default(),
      open_payloads: OpenPayloads::default(),
      index_state,
      grant: GrantRow {
        id: 0,
        issued_ns: 0,
        device: 0,
        inode: 0,
      },
    };
    let (grant, checkpointed) = store.record_grant()?;
    store.grant = grant;
    if repair_preamble {
      write_seal_preamble(store.log.file(), &seal)?;
      slates_machine::log_line!("slates-store: repaired damaged seal preamble from rows backup");
    }
    if (seal_written_to_rows || index_needs_checkpoint) && !checkpointed {
      store.checkpoint()?;
    }
    Ok(store)
  }

  /// The per-store 32-byte changeset log seal persisted in [`LOG_FILE`]'s `SLSE` preamble and
  /// mirrored in [`ROWS_FILE`]'s `S` row.
  pub fn seal(&self) -> [u8; SEAL_BYTES] {
    self.log.seal()
  }

  /// The standing grant the store's directory is written under, as first recorded (its `G` row).
  pub fn grant(&self) -> &GrantRow {
    &self.grant
  }

  /// Verified disk payload reads completed by [`Store::piece`], [`Store::places_bytes`], and
  /// [`Store::text_at`]'s error fallback (`verify_place_if_on_disk`) so far (non-vacuity counter;
  /// `Store::text_at` reads exact `place.len` spans and checks each reconstructed text's 256-bit
  /// BLAKE3 identity before caching in `TextCache`, falling back to `read_verified_span` on error).
  pub fn payload_verifications(&self) -> u64 {
    self.piece_metrics.verifications
  }

  /// Verified disk payload reads completed so far (non-vacuity counter).
  pub fn piece_verifications(&self) -> u64 {
    self.piece_metrics.verifications
  }

  /// Total payload bytes hashed through BLAKE3 during verified disk reads (O(1)-per-piece work counter).
  pub fn piece_bytes_hashed(&self) -> u64 {
    self.piece_metrics.bytes_hashed
  }

  /// Corrupt changeset rows logged and skipped during checkpoint indexing or changeset replacement.
  pub fn corrupt_rows_skipped(&self) -> u64 {
    self.corrupt_rows_skipped
  }

  /// The log reads that answered places so far ([`Store::places_bytes`]).
  pub fn place_reads(&self) -> u64 {
    self.place_reads
  }

  /// The engine reads that answered versions by their tool ids so far ([`Store::texts_by_tools`]).
  pub fn tool_reads(&self) -> u64 {
    self.tool_reads
  }

  /// Counts one engine read that answered versions by their tool ids.
  pub(crate) fn tool_read(&mut self) {
    self.tool_reads = self.tool_reads.saturating_add(1);
  }

  /// Counts one log read that answered places.
  pub(crate) fn place_read(&mut self) {
    self.place_reads = self.place_reads.saturating_add(1);
  }

  /// Finds the `G` row of the grant the directory was opened under, or puts it and checkpoints the
  /// engine so it is durable before anything lands. Returns `(grant, checkpointed)`.
  fn record_grant(&mut self) -> Result<(GrantRow, bool), StoreError> {
    let grant = self.root.grant();
    let id = grant_id(grant.target.device, grant.target.inode);
    let mut key = [0u8; GRANT_KEY_BYTES];
    put(&mut key, 0, &[GRANTS]);
    put(&mut key, AFTER_TAG, &id.to_be_bytes());
    if self.rows.get(&key, &mut self.value)? {
      if self.value.len() != GRANT_VALUE_BYTES {
        return Err(StoreError::BadRow);
      }
      let word = |at: usize| -> Result<u64, StoreError> {
        let bytes = self
          .value
          .get(at..at.saturating_add(U64))
          .ok_or(StoreError::BadRow)?;
        Ok(u64::from_le_bytes(
          bytes.try_into().map_err(|_| StoreError::BadRow)?,
        ))
      };
      return Ok((
        GrantRow {
          id,
          issued_ns: word(0)?,
          device: word(U64)?,
          inode: word(U64 + U64)?,
        },
        false,
      ));
    }
    let row = GrantRow {
      id,
      issued_ns: grant.issued_ns,
      device: grant.target.device,
      inode: grant.target.inode,
    };
    let mut value = [0u8; GRANT_VALUE_BYTES];
    put(&mut value, 0, &row.issued_ns.to_le_bytes());
    put(&mut value, U64, &row.device.to_le_bytes());
    put(&mut value, U64 + U64, &row.inode.to_le_bytes());
    self.rows.put(&key, &value)?;
    self.checkpoint()?;
    Ok((row, true))
  }

  /// The granted directory.
  pub fn root(&self) -> &StoreRoot {
    &self.root
  }

  /// Begins a landing: the record is appended a section and a piece at a time ([`Appending`]), then committed, then its
  /// rows applied ([`Store::applied`]).
  pub fn begin(&mut self, header: Header) -> Result<Appending<'_, DeviceFile>, StoreError> {
    Ok(self.log.begin(header)?)
  }

  /// Opens a landing whose steps come over many requests (the owner's sliced landing): the record's header written
  /// where the log ends, nothing visible until [`Store::commit_landing`]. Refused while one is open.
  pub fn open_landing(&mut self, header: Header) -> Result<(), StoreError> {
    self.log.open_record(header)?;
    self.open_payloads = OpenPayloads::default();
    Ok(())
  }

  /// Begins the open landing's next section, `len` bytes of `kind`: keyed sections accumulate
  /// both whole-section identity and multi-piece per-block keyed digests as their pieces stream,
  /// and `SectionKind::Texts` sections buffer bytes for pre-commit decoding.
  pub fn landing_section(&mut self, kind: SectionKind, len: u64) -> Result<(), StoreError> {
    let texts_buf = reserve_texts_buffer(kind, len)?;
    self.log.open_section(kind, len)?;
    let offset = self.log.open_section_offset().ok_or(StoreError::BadRow)?;
    self
      .open_payloads
      .begin_section(kind, offset, len, self.log.seal(), texts_buf);
    Ok(())
  }

  /// Writes the next `bytes` of the open landing's section.
  pub fn landing_part(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    self.log.open_piece(bytes)?;
    self.open_payloads.push_bytes(bytes);
    Ok(())
  }

  /// Commits the open landing (one flush) and applies its rows ([`Store::applied`]), writing every
  /// keyed section's `P` row and multi-piece `B` rows from the digests accumulated during
  /// [`Store::landing_part`] with zero log read-back.
  pub fn commit_landing(&mut self) -> Result<Located, StoreError> {
    commit_open_landing_in(
      &mut self.log,
      &mut self.rows,
      &mut self.open_payloads,
      self.page_size,
      &mut self.value,
      (&mut self.corrupt_rows_skipped, &mut self.index_state),
    )
  }

  /// Lets the open landing go: the log's end stays where it was, and the next record is written over its bytes.
  pub fn abandon_landing(&mut self) {
    self.log.abandon_open();
    self.open_payloads = OpenPayloads::default();
  }

  /// Applies a committed record's rows: the step after [`Appending::commit`], which made the record durable. Its sections
  /// are read back from the log, as a recovery's replay reads them, so a changeset landed a slice at a time gets every row
  /// `land` puts (`C`, `P`/`B` for each keyed section, `T`/`H`/`I`/`K` from its `Texts`; w-perf's finding).
  pub fn applied(&mut self, located: &Located) -> Result<(), StoreError> {
    let mut buffer = Vec::new();
    let seal = self.log.seal();
    let committed_end = self.log.end();
    put_rows_from_log(
      &mut self.rows,
      self.log.file(),
      (committed_end, &seal, self.page_size),
      located,
      (&mut self.value, &mut buffer),
      None,
      (&mut self.corrupt_rows_skipped, &mut self.index_state),
    )
  }

  /// Lands a changeset whose sections are `sections`, each bytes the caller holds or a content staged in `staging`
  /// (written from the staged bytes, never copied first): appended, committed (one flush), then its rows applied, a
  /// `P` row (and per-block keyed digest `B` rows when `> PIECE_BYTES`) for each keyed section. The header's section
  /// count is the list's.
  pub fn land(
    &mut self,
    mut header: Header,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<Located, StoreError> {
    header.sections = u16::try_from(sections.len())
      .map_err(|_| StoreError::Sizing("more sections than a record holds"))?;
    self.open_landing(header)?;
    let landed = self.land_open(sections, staging);
    if landed.is_err() {
      self.abandon_landing();
    }
    landed
  }

  /// [`Store::land`]'s sections written into the open landing a piece at a time, then committed: the sliced landing's
  /// own steps, so a whole landing is a landing in pieces given every piece at once (CLAUDE.md §2 item 7: one landing
  /// path), never a second way to the log.
  fn land_open(
    &mut self,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<Located, StoreError> {
    for (kind, contents) in sections {
      let bytes = resolve_contents(contents, staging)?;
      self.landing_section(
        *kind,
        u64::try_from(bytes.len()).map_err(|_| StoreError::Sizing("a section past u64"))?,
      )?;
      for piece in bytes.chunks(PIECE_BYTES) {
        self.landing_part(piece)?;
      }
    }
    self.commit_landing()
  }

  /// Returns up to [`PIECE_BYTES`] of the content `identity` (expected length `len`) starting at
  /// `offset`, or `None` when neither `staging` nor the log holds it or `offset >= len`.
  ///
  /// While `identity` is staged in flight, the remaining slice from `offset` is borrowed from
  /// `staging` without copying. For a landed payload in the log, every call authenticates every
  /// touched [`PIECE_BYTES`] disk block in O(1) time and O(1) RAM—against `identity` directly when
  /// `len <= PIECE_BYTES` and against the section's durable keyed BLAKE3 `B` rows when
  /// `len > PIECE_BYTES`—returning [`LogError::Corrupt`] on any mismatch or missing digest.
  pub fn piece<'a>(
    &mut self,
    staging: &'a Staging,
    identity: &Identity,
    len: u64,
    offset: u64,
  ) -> Result<Option<Cow<'a, [u8]>>, StoreError> {
    if let Some(bytes) = staging.get(identity) {
      let start = usize::try_from(offset).map_err(|_| StoreError::BadRow)?;
      return Ok(
        bytes
          .get(start..)
          .filter(|rest| !rest.is_empty())
          .map(Cow::Borrowed),
      );
    }
    let Some((at, landed_len)) = self.content_place(identity)? else {
      return Ok(None);
    };
    if landed_len != len || offset >= landed_len {
      return Ok(None);
    }
    let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
    let take = landed_len
      .checked_sub(offset)
      .ok_or(StoreError::BadRow)?
      .min(piece_cap);
    let bytes = self.read_verified_span(identity, (at, landed_len), (offset, take))?;
    Ok(Some(Cow::Owned(bytes)))
  }

  /// Reads `[span_start, span_start + span_len)` from a landed payload at `(at, landed_len)`,
  /// authenticating every touched [`PIECE_BYTES`] block against `identity` (for single-piece
  /// payloads) or durable keyed `B` rows (for multi-piece payloads) in one log read.
  pub(crate) fn read_verified_span(
    &mut self,
    identity: &Identity,
    place: (u64, u64),
    span: (u64, u64),
  ) -> Result<Vec<u8>, StoreError> {
    read_verified_span_with(
      &self.log,
      &mut self.rows,
      &mut self.piece_metrics,
      identity,
      place,
      span,
    )
  }

  /// Where the landed content `identity` lies in the log: its offset and length; none where no `P` row names it.
  pub(crate) fn content_place(
    &mut self,
    identity: &Identity,
  ) -> Result<Option<(u64, u64)>, StoreError> {
    if !self.rows.get(&content_key(identity), &mut self.value)? {
      return Ok(None);
    }
    decode_content(&self.value)
      .map(Some)
      .ok_or(StoreError::BadRow)
  }

  /// The engine's rows, for the derived tables beside the store's own (`crate::texts`).
  pub(crate) fn rows_mut(&mut self) -> &mut ShardDb<DeviceFile> {
    &mut self.rows
  }

  /// The changeset log, for reading committed records' sections.
  pub fn log(&self) -> &ChangesetLog<DeviceFile> {
    &self.log
  }

  /// The sections of the landed changeset `row`, in order (its header read from the log).
  pub fn sections(&self, row: &Changeset) -> Result<Vec<crate::log::Section>, StoreError> {
    let seal = self.log.seal();
    sections_of(self.log.file(), self.log.end(), &seal, row)
  }

  /// At most [`PIECE_BYTES`] of the log from `offset` (a section's bytes, by the place [`Store::sections`] gave), as
  /// far as `len` reaches.
  pub fn read(&self, offset: u64, len: u64) -> Result<Vec<u8>, StoreError> {
    let take =
      usize::try_from(len.min(u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?))
        .map_err(|_| StoreError::BadRow)?;
    let mut bytes = vec![0u8; take];
    self.log.read_at(&mut bytes, offset)?;
    Ok(bytes)
  }

  /// Reads an entire [`Section`] piece by piece via [`Store::read`] and verifies its accumulated
  /// CRC-32C against `section.crc`, refusing [`LogError::Corrupt`] on any byte mismatch.
  pub fn read_section(&self, section: &Section) -> Result<Vec<u8>, StoreError> {
    let len =
      usize::try_from(section.len).map_err(|_| StoreError::Sizing("a section past memory"))?;
    let mut bytes = Vec::new();
    bytes
      .try_reserve_exact(len)
      .map_err(|_| StoreError::Sizing("a section past memory"))?;
    let mut crc = section.crc_verifier();
    while bytes.len() < len {
      let done = u64::try_from(bytes.len()).map_err(|_| StoreError::BadRow)?;
      let at = section.offset.checked_add(done).ok_or(StoreError::BadRow)?;
      let left = section.len.checked_sub(done).ok_or(StoreError::BadRow)?;
      let piece = self.read(at, left)?;
      if piece.is_empty() || u64::try_from(piece.len()).ok().is_none_or(|got| got > left) {
        return Err(StoreError::Log(LogError::Corrupt("a section's bytes")));
      }
      crc.update(&piece);
      bytes.extend_from_slice(&piece);
    }
    if bytes.len() != len {
      return Err(StoreError::Log(LogError::Corrupt("a section's bytes")));
    }
    crc.finish()?;
    Ok(bytes)
  }

  /// The repository's landed changesets from sequence `from` on, at most `limit`, in order.
  pub fn changesets(
    &mut self,
    repository: u128,
    from: u64,
    limit: usize,
  ) -> Result<Vec<Changeset>, StoreError> {
    let start = changeset_key(repository, from);
    let end = match repository.checked_add(1) {
      Some(next) => changeset_key(next, 0).to_vec(),
      None => vec![CHANGESETS.saturating_add(1)],
    };
    let (decoded, _) = self.scan_rows((&start, Some(&end), limit), |rows, _| {
      rows
        .iter()
        .map(|(key, value)| decode_changeset(key, value))
        .collect::<Result<Vec<Changeset>, StoreError>>()
    })?;
    decoded
  }

  /// One page of the engine's rows from `from` (before `end`, at most `limit` rows), read into the store's own buffers
  /// ([`ScanScratch`]) and given to `read` with the key the next page begins at: what `read` made of it, and whether
  /// rows are left past it.
  ///
  /// # Errors
  /// The engine's refusals.
  pub(crate) fn scan_rows<R>(
    &mut self,
    (from, end, limit): (&[u8], Option<&[u8]>, usize),
    read: impl FnOnce(&Rows, &[u8]) -> R,
  ) -> Result<(R, bool), StoreError> {
    let mut scan = core::mem::take(&mut self.scan);
    scan.rows.clear();
    let scanned = self
      .rows
      .scan(from, end, limit, &mut scan.rows, &mut scan.next);
    let read = scanned.map(|more| (read(&scan.rows, &scan.next), more));
    scan.rows.clear();
    self.scan = scan;
    Ok(read?)
  }

  /// Forgets a changeset no register named (A-767 C1, the abandoned push ruling of 2026-11-22).
  /// It removes the changeset row and its payload places, moving the lookup to a surviving copy when needed.
  /// Each text or version this changeset supplied moves to another keeper through `texts::forget_rows`.
  /// The checkpoint at the log's end makes these changes durable. The cleaner can reclaim the abandoned
  /// record's log space. Returns the number of rows changed, or zero if the changeset was already absent.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a row or section that does not decode; the log's and the engine's refusals.
  pub fn forget(&mut self, repository: u128, sequence: u64) -> Result<u64, StoreError> {
    let mut buffer = Vec::new();
    forget_changeset(
      &mut self.rows,
      &self.log,
      (repository, sequence),
      self.page_size,
      (&mut self.value, &mut buffer, &mut self.index_state),
    )
  }

  /// Checkpoints the engine at the log's end, so a recovery replays only what lands after.
  pub fn checkpoint(&mut self) -> Result<(), StoreError> {
    self.rows.checkpoint(self.log.end())?;
    Ok(())
  }
}

/// Result of inspecting the leading bytes of an existing [`BlockFile`] log without mutating it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogHead {
  /// The log file is empty (0 bytes).
  Empty,
  /// The log file begins with a valid `FORMAT` `SLSE` preamble carrying this redacted 32-byte seal.
  Sealed(Seal),
  /// The log file is non-empty and its preamble is damaged or unrecognized (not a foreign format).
  DamagedPreamble,
}

/// Prepared store files and recovery start offset ready for log replay.
struct OpenedStoreFiles<F: BlockFile> {
  log_file: F,
  rows: ShardDb<F>,
  seal: [u8; SEAL_BYTES],
  applied: u64,
  replay_from: u64,
  page_size: usize,
  seal_written_to_rows: bool,
  /// Whether [`Store::open`] must rewrite the damaged `SLSE` preamble from `seal` once replay succeeds.
  repair_preamble: bool,
  /// Unhealthy `T` row identities and dead-`P` `I` repositories discovered in-memory during
  /// checkpoint validation (empty on healthy stores, avoiding any extra disk reads on open).
  open_health: crate::texts::OpenHealthSummary,
  /// Payload identities referenced by a `T`/`I` row outside their primary `P` owner (or holding
  /// alternate `P` copies), seeded during the same single checkpoint scan.
  shared_payloads: std::collections::HashSet<Identity>,
}

/// Inspects the leading bytes of `file` without modifying it. Refuses recognized foreign formats
/// (`SLCS` v1 or `SLSE` != [`crate::log::FORMAT`]) with [`LogError::UnsupportedFormat`].
fn inspect_log_file<F: BlockFile>(file: &F) -> Result<LogHead, StoreError> {
  let len = file.len()?;
  if len == 0 {
    return Ok(LogHead::Empty);
  }
  let cap = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let take = usize::try_from(len.min(cap)).map_err(|_| LogError::TooLarge)?;
  let mut prefix = [0u8; SEAL_PREAMBLE_BYTES];
  let head = prefix.get_mut(..take).ok_or(LogError::TooLarge)?;
  file.read_exact_at(head, 0)?;
  match decode_seal_preamble(head) {
    SealPreamble::Valid(seal) => Ok(LogHead::Sealed(Seal(seal))),
    SealPreamble::UnsupportedFormat(found) => {
      Err(StoreError::Log(LogError::UnsupportedFormat(found)))
    }
    SealPreamble::Damaged => Ok(LogHead::DamagedPreamble),
  }
}

/// Reads the backup per-store 32-byte log seal (`S` row) from `rows`, if present.
fn read_seal_row<F: BlockFile>(
  rows: &mut ShardDb<F>,
) -> Result<Option<[u8; SEAL_BYTES]>, StoreError> {
  let mut value = Vec::new();
  if !rows.get(&[SEAL_ROW], &mut value)? {
    return Ok(None);
  }
  value
    .as_slice()
    .try_into()
    .map(Some)
    .map_err(|_| StoreError::BadRow)
}

/// Generates a fresh 32-byte per-store log seal from OS randomness via AWS-LC.
fn generate_seal() -> Result<[u8; SEAL_BYTES], StoreError> {
  let mut seal = [0u8; SEAL_BYTES];
  SystemRandom::new()
    .fill(&mut seal)
    .map_err(|_| StoreError::SealRng)?;
  Ok(seal)
}

/// Writes the 48-byte `SLSE` preamble at offset 0 of `file` and flushes it durably.
fn write_seal_preamble<F: BlockFile>(file: &F, seal: &[u8; SEAL_BYTES]) -> Result<(), StoreError> {
  let preamble = encode_seal_preamble(seal);
  file.write_all_at(&preamble, 0)?;
  file.sync_data()?;
  Ok(())
}

/// Returns `true` when `rows` holds at least one entry in any table (`B`, `C`, `G`, `H`, `I`,
/// `K`, `P`, `S`, `T`), distinguishing a freshly created empty `rows` index from an unsealed or
/// tampered `rows` file carrying pre-existing rows at `applied == 0`.
fn has_any_rows<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<bool, StoreError> {
  let mut found = Rows::new();
  rows.scan(b"", None, 1, &mut found, &mut Vec::new())?;
  Ok(found.get(0).is_some())
}

/// Returns `true` when `rows` holds any entry other than the single 1-byte [`SEAL_ROW`] key:
/// scans at most [`SEAL_CHECK_SCAN_LIMIT`] keys (O(1) time and RAM) so any ghost data row (`C`,
/// `P`, `B`, `T`, `K`, `H`, `I`, `G`, markers, or unknown families) alongside `S` at
/// `applied == 0` is detected immediately.
fn has_non_seal_rows<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<bool, StoreError> {
  let mut found = Rows::new();
  rows.scan(
    b"",
    None,
    SEAL_CHECK_SCAN_LIMIT,
    &mut found,
    &mut Vec::new(),
  )?;
  Ok(match found.len() {
    0 => false,
    1 => found.get(0).is_none_or(|(key, _)| key != &[SEAL_ROW][..]),
    _ => true,
  })
}

/// Refuses `rows` at `applied == 0` when it carries any non-seal row (including `S+ghost` data
/// rows in `C`, `P`, `B`, `T`, `K`, `H`, `I`, or any unknown family) without mutating disk.
fn reject_unexpected_applied_zero_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  applied: u64,
) -> Result<(), StoreError> {
  if applied == 0 && has_non_seal_rows(rows)? {
    return Err(StoreError::Log(LogError::Corrupt(
      "a store with data rows at applied zero",
    )));
  }
  Ok(())
}

/// Refuses impossible checkpoint offsets that cannot end any preamble or committed record:
/// `1..SEAL_PREAMBLE_BYTES` (`1..=47`, inside the `SLSE` seal preamble) and
/// `(SEAL_PREAMBLE_BYTES + 1)..(SEAL_PREAMBLE_BYTES + MIN_RECORD_BYTES)` (`49..=167`, inside the
/// first possible committed record), before any file or row mutation.
fn reject_invalid_checkpoint_applied(applied: u64, preamble_len: u64) -> Result<(), StoreError> {
  if applied > 0 && applied < preamble_len {
    return Err(StoreError::Log(LogError::Corrupt(
      "a checkpoint offset inside the store seal preamble",
    )));
  }
  let first_record_end = preamble_len
    .checked_add(MIN_RECORD_BYTES)
    .ok_or(LogError::TooLarge)?;
  if applied > preamble_len && applied < first_record_end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a checkpoint offset inside the first record",
    )));
  }
  Ok(())
}

/// Returns `true` for row `(key, value)` pairs legitimately written by an empty store checkpointed
/// at `SEAL_PREAMBLE_BYTES`: the 32-byte backup seal (`S`), empty bare `P`/`B` checkpoint markers,
/// and well-formed standing grant rows (`G || id` with [`GRANT_VALUE_BYTES`]-byte value).
fn is_empty_store_meta_row(key: &[u8], value: &[u8]) -> bool {
  if key == [SEAL_ROW] {
    return value.len() == SEAL_BYTES;
  }
  if key == [CONTENTS] || key == [BLOCK_DIGESTS] {
    return value.is_empty();
  }
  key.first() == Some(&GRANTS) && key.len() == GRANT_KEY_BYTES && value.len() == GRANT_VALUE_BYTES
}

/// Refuses any data, unknown, or malformed metadata row in `rows` when
/// `applied == SEAL_PREAMBLE_BYTES` (before any record could exist in the log) without mutating
/// disk.
fn reject_data_rows_at_preamble<F: BlockFile>(
  rows: &mut ShardDb<F>,
  page_size: usize,
) -> Result<(), StoreError> {
  let per_page = page_size
    .checked_div(CHANGESET_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut start = Vec::new();
  let mut next = Vec::new();
  let mut page = Rows::new();
  loop {
    page.clear();
    let more = rows.scan(&start, None, per_page, &mut page, &mut next)?;
    if page
      .iter()
      .any(|(key, value)| !is_empty_store_meta_row(key, value))
    {
      return Err(StoreError::Log(LogError::Corrupt(
        "a store with data rows at the seal preamble offset",
      )));
    }
    if !more {
      return Ok(());
    }
    std::mem::swap(&mut start, &mut next);
  }
}

/// Tracks whether a unique `C` row ends at the exact checkpoint offset `applied`.
#[derive(Clone, Copy, Default)]
enum BoundaryMatch {
  #[default]
  None,
  Unique((u64, u64, [u8; IDENTITY])),
  Conflict,
}

impl BoundaryMatch {
  fn record(&mut self, row: &Changeset) {
    *self = match *self {
      Self::None => Self::Unique((row.offset, row.len, row.identity)),
      Self::Unique(_) | Self::Conflict => Self::Conflict,
    };
  }

  fn resolve(self) -> Result<Option<(u64, u64, [u8; IDENTITY])>, StoreError> {
    match self {
      Self::None => Ok(None),
      Self::Unique(row) => Ok(Some(row)),
      Self::Conflict => Err(StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary",
      ))),
    }
  }
}

/// Tracks the unique `C` row with the largest `end < applied` in O(1) space and refuses
/// duplicate-end ties at that largest `end < applied`, strictly independent of
/// `(repository, sequence)` scan order.
#[derive(Clone, Copy, Default)]
enum PriorRowMatch {
  #[default]
  None,
  Unique((u64, u64)),
  Conflict(u64),
}

impl PriorRowMatch {
  fn record(&mut self, offset: u64, end: u64) {
    *self = match *self {
      Self::None => Self::Unique((offset, end)),
      Self::Unique((_, prev)) | Self::Conflict(prev) if end > prev => Self::Unique((offset, end)),
      Self::Unique((_, prev)) | Self::Conflict(prev) if end == prev => Self::Conflict(prev),
      Self::Unique(held) => Self::Unique(held),
      Self::Conflict(prev) => Self::Conflict(prev),
    };
  }

  fn resolve(self) -> Result<Option<(u64, u64)>, StoreError> {
    match self {
      Self::None => Ok(None),
      Self::Unique(row) => Ok(Some(row)),
      Self::Conflict(_) => Err(StoreError::BadRow),
    }
  }
}

/// Checkpoint boundary hints accumulated across all `C` rows of a populated checkpoint: the unique
/// `C` row ending at `applied` (or conflict if two rows do) and `(offset, end)` of the unique `C`
/// row with the largest end offset strictly before `applied` (or conflict if two rows tie at that
/// largest `end < applied`, strictly independent of `(repository, sequence)` scan order).
#[derive(Clone, Copy, Default)]
struct CheckpointBoundary {
  boundary: BoundaryMatch,
  max_prior: PriorRowMatch,
}

/// Valid log-offset bounds for `C`, `P`, and `B` rows at checkpoint `applied`.
#[derive(Clone, Copy)]
struct PayloadBounds {
  preamble_len: u64,
  applied: u64,
  min_payload_offset: u64,
  max_payload_end: u64,
}

impl PayloadBounds {
  fn for_checkpoint(preamble_len: u64, applied: u64) -> Result<Self, StoreError> {
    let min_payload_offset = preamble_len
      .checked_add(u64::try_from(HEADER_BYTES).map_err(|_| StoreError::BadRow)?)
      .and_then(|at| at.checked_add(u64::try_from(SECTION_HEAD_BYTES).ok()?))
      .ok_or(StoreError::BadRow)?;
    let max_payload_end = applied
      .checked_sub(u64::try_from(TRAILER_BYTES).map_err(|_| StoreError::BadRow)?)
      .ok_or(StoreError::BadRow)?;
    Ok(Self {
      preamble_len,
      applied,
      min_payload_offset,
      max_payload_end,
    })
  }
}

/// Reference-ownership state for one payload across `I` and `T` rows during checkpoint open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadRefOwner {
  Single(u128, u64),
  Shared,
}

/// Streaming in-memory tracker classifying payload identities that may be referenced by a `T` or
/// `I` row outside the changeset holding their primary `P` row (zero extra disk reads during
/// `validate_populated_checkpoint_rows` because table tags sort `C < I < P < T`).
#[derive(Default)]
struct OpenSharingTracker {
  changeset_ranges: Vec<(u64, u64, u128, u64)>,
  ranges_sorted: bool,
  payload_owners: std::collections::HashMap<Identity, Option<(u128, u64)>>,
  payload_refs: std::collections::HashMap<Identity, PayloadRefOwner>,
}

impl OpenSharingTracker {
  fn record_changeset(&mut self, offset: u64, end: u64, repo: u128, seq: u64) {
    self.changeset_ranges.push((offset, end, repo, seq));
  }

  fn record_ref(&mut self, payload: Identity, repo: u128, seq: u64) {
    self
      .payload_refs
      .entry(payload)
      .and_modify(|owner| {
        if *owner != PayloadRefOwner::Single(repo, seq) {
          *owner = PayloadRefOwner::Shared;
        }
      })
      .or_insert(PayloadRefOwner::Single(repo, seq));
  }

  fn owner_at(&mut self, offset: u64) -> Option<(u128, u64)> {
    if !self.ranges_sorted {
      self.changeset_ranges.sort_unstable_by_key(|range| range.0);
      self.ranges_sorted = true;
    }
    let idx = self
      .changeset_ranges
      .partition_point(|range| range.0 <= offset);
    let prev = idx.checked_sub(1)?;
    let &(start, end, repo, seq) = self.changeset_ranges.get(prev)?;
    (start <= offset && offset < end).then_some((repo, seq))
  }

  fn record_primary_payload(&mut self, identity: Identity, offset: u64) {
    let owner = self.owner_at(offset);
    self.payload_owners.insert(identity, owner);
  }

  fn finish(self) -> std::collections::HashSet<Identity> {
    let mut shared = std::collections::HashSet::new();
    for (payload_id, ref_owner) in self.payload_refs {
      let is_shared = match ref_owner {
        PayloadRefOwner::Shared => true,
        PayloadRefOwner::Single(repo, seq) => {
          self.payload_owners.get(&payload_id) != Some(&Some((repo, seq)))
        }
      };
      if is_shared {
        shared.insert(payload_id);
      }
    }
    shared
  }
}

/// Validates one `C` row against `[bounds.preamble_len, bounds.applied]`, records its log byte
/// range for `OpenSharingTracker`, and updates `checkpoint` with any boundary match at
/// `bounds.applied` or `(row.offset, end)` strictly before it.
fn validate_changeset_row(
  key: &[u8],
  entry: &[u8],
  bounds: PayloadBounds,
  checkpoint: &mut CheckpointBoundary,
  sharing: &mut OpenSharingTracker,
) -> Result<(), StoreError> {
  let row = decode_changeset(key, entry)?;
  let Some(end) = row.offset.checked_add(row.len) else {
    return Err(StoreError::Log(LogError::Corrupt(
      "a changeset row outside the checkpointed log range",
    )));
  };
  if row.offset < bounds.preamble_len || row.len < MIN_RECORD_BYTES || end > bounds.applied {
    return Err(StoreError::Log(LogError::Corrupt(
      "a changeset row outside the checkpointed log range",
    )));
  }
  sharing.record_changeset(row.offset, end, row.repository, row.sequence);
  if end == bounds.applied {
    checkpoint.boundary.record(&row);
  } else {
    checkpoint.max_prior.record(row.offset, end);
  }
  Ok(())
}

/// Validated checkpoint scan result: record boundary hints, in-memory unhealthy `T`/`I` summary,
/// and shared payload identities detected in one pre-mutation scan.
#[derive(Default)]
struct ValidatedCheckpoint {
  boundary: BoundaryHint,
  open_health: crate::texts::OpenHealthSummary,
  shared_payloads: std::collections::HashSet<Identity>,
}

/// Classified valid `P` (`CONTENTS`) row returned by [`validate_payload_row`].
enum ValidatedPayloadRow {
  Marker,
  Primary {
    identity: Identity,
    offset: u64,
    len: u64,
  },
  Alternate,
}

/// Validates one `P` (`CONTENTS`) row: empty bare marker, primary `(offset, len)` inside
/// `[bounds.min_payload_offset, bounds.max_payload_end]`, or empty alternate key with `alt_offset`
/// in `[bounds.min_payload_offset, bounds.max_payload_end]`.
fn validate_payload_row(
  key: &[u8],
  entry: &[u8],
  bounds: PayloadBounds,
) -> Result<ValidatedPayloadRow, StoreError> {
  match key.len() {
    1 if entry.is_empty() => Ok(ValidatedPayloadRow::Marker),
    CONTENT_KEY_BYTES => {
      let identity = field::<IDENTITY>(key, AFTER_TAG).ok_or(StoreError::BadRow)?;
      let (offset, len) = decode_content(entry).ok_or(StoreError::BadRow)?;
      let in_bounds = offset >= bounds.min_payload_offset
        && offset
          .checked_add(len)
          .is_some_and(|end| end <= bounds.max_payload_end);
      if in_bounds {
        Ok(ValidatedPayloadRow::Primary {
          identity,
          offset,
          len,
        })
      } else {
        Err(StoreError::BadRow)
      }
    }
    payloads::PLACE_KEY_BYTES
      if entry.is_empty()
        && field(key, CONTENT_KEY_BYTES)
          .map(u64::from_be_bytes)
          .is_some_and(|off| off >= bounds.min_payload_offset && off <= bounds.max_payload_end) =>
    {
      Ok(ValidatedPayloadRow::Alternate)
    }
    _ => Err(StoreError::BadRow),
  }
}

/// Validates one `B` (`BLOCK_DIGESTS`) row: empty bare marker or `BLOCK_KEY_BYTES` key with
/// `IDENTITY` value whose owning section exceeds [`PIECE_BYTES`] (`off + PIECE_BYTES <
/// bounds.max_payload_end`) and whose block start lies strictly inside `[bounds.min_payload_offset,
/// bounds.max_payload_end)`.
fn validate_block_row(key: &[u8], entry: &[u8], bounds: PayloadBounds) -> Result<(), StoreError> {
  if key.len() == 1 {
    return if entry.is_empty() {
      Ok(())
    } else {
      Err(StoreError::BadRow)
    };
  }
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let section_offset = field(key, AFTER_TAG).map(u64::from_be_bytes);
  let block_idx = field(key, BK_INDEX).map(u64::from_be_bytes);
  let in_bounds = section_offset
    .zip(block_idx)
    .and_then(|(off, idx)| {
      let multi_piece = off >= bounds.min_payload_offset
        && off
          .checked_add(piece_cap)
          .is_some_and(|first_end| first_end < bounds.max_payload_end);
      multi_piece
        .then(|| idx.checked_mul(piece_cap)?.checked_add(off))
        .flatten()
    })
    .is_some_and(|start| start < bounds.max_payload_end);
  if key.len() == BLOCK_KEY_BYTES && entry.len() == IDENTITY && in_bounds {
    Ok(())
  } else {
    Err(StoreError::BadRow)
  }
}

/// In-memory accumulators threaded through [`validate_populated_checkpoint_rows`].
#[derive(Default)]
struct OpenCheckpointTrackers {
  checkpoint: CheckpointBoundary,
  payload_lens: std::collections::HashMap<Identity, u64>,
  open_texts: crate::texts::OpenTextHealthTracker,
  sharing: OpenSharingTracker,
}

/// Validates one row from a populated checkpoint (`applied >= preamble_len + MIN_RECORD_BYTES`)
/// across all nine store tables (`S`, `G`, `C`, `P`, `B`, `T`, `H`, `K`, `I`), refusing any
/// malformed, out-of-bounds, or unknown row while collecting primary `P` lengths, in-memory
/// `T`/`I` health, and `shared_payloads` in the same sequential pass.
fn validate_populated_row(
  key: &[u8],
  entry: &[u8],
  bounds: PayloadBounds,
  trackers: &mut OpenCheckpointTrackers,
) -> Result<(), StoreError> {
  match key.first().copied() {
    Some(SEAL_ROW) if key.len() == 1 && entry.len() == SEAL_BYTES => Ok(()),
    Some(GRANTS) if key.len() == GRANT_KEY_BYTES && entry.len() == GRANT_VALUE_BYTES => Ok(()),
    Some(CHANGESETS) => validate_changeset_row(
      key,
      entry,
      bounds,
      &mut trackers.checkpoint,
      &mut trackers.sharing,
    ),
    Some(CONTENTS) => {
      match validate_payload_row(key, entry, bounds)? {
        ValidatedPayloadRow::Marker | ValidatedPayloadRow::Alternate => {}
        ValidatedPayloadRow::Primary {
          identity,
          offset,
          len,
        } => {
          trackers.payload_lens.insert(identity, len);
          trackers.open_texts.observe_payload(identity, len);
          trackers.sharing.record_primary_payload(identity, offset);
        }
      }
      Ok(())
    }
    Some(BLOCK_DIGESTS) => validate_block_row(key, entry, bounds),
    Some(_) => match crate::texts::validate_row_and_track(
      key,
      entry,
      &trackers.payload_lens,
      &mut trackers.open_texts,
    )? {
      crate::texts::ValidatedTextRow::Validated => Ok(()),
      crate::texts::ValidatedTextRow::PayloadRef {
        payload,
        repository,
        sequence,
      } => {
        trackers.sharing.record_ref(payload, repository, sequence);
        Ok(())
      }
      crate::texts::ValidatedTextRow::OtherTable => Err(StoreError::BadRow),
    },
    None => Err(StoreError::BadRow),
  }
}

/// Validates every row in `rows` for a populated checkpoint (`applied >= preamble_len +
/// MIN_RECORD_BYTES`) in one bounded sequential scan, refusing conflicting `C` rows ending at
/// `applied` and returning [`ValidatedCheckpoint`] (`BoundaryHint`, unhealthy `T`/`I` summary, and
/// `shared_payloads`).
fn validate_populated_checkpoint_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  bounds: PayloadBounds,
  page_size: usize,
) -> Result<ValidatedCheckpoint, StoreError> {
  let per_page = page_size
    .checked_div(CHANGESET_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut start = Vec::new();
  let mut next = Vec::new();
  let mut page = Rows::new();
  let mut trackers = OpenCheckpointTrackers::default();
  loop {
    page.clear();
    let more = rows.scan(&start, None, per_page, &mut page, &mut next)?;
    for (key, entry) in page.iter() {
      validate_populated_row(key, entry, bounds, &mut trackers)?;
    }
    if !more {
      return Ok(ValidatedCheckpoint {
        boundary: BoundaryHint {
          row: trackers.checkpoint.boundary.resolve()?,
          max_prior_row: trackers.checkpoint.max_prior.resolve()?,
        },
        open_health: trackers.open_texts.finish(),
        shared_payloads: trackers.sharing.finish(),
      });
    }
    std::mem::swap(&mut start, &mut next);
  }
}

/// Initializes [`StoreIndexState`] after [`payloads::stage_checkpoint_index`] and before log
/// replay: on normal checkpoints (`!index_needs_checkpoint`) reuses the pre-replay scan summary
/// (zero extra disk reads on healthy stores); whenever `stage_checkpoint_index` rebuilt `P`/`B`
/// for a populated checkpoint (`applied > SEAL_PREAMBLE_BYTES`), rescans the post-rebuild tables
/// to recompute `open_health` and `shared_payloads` and runs [`heal_and_refresh_repo`] on every
/// post-rebuild unhealthy repository.
fn initialize_open_index_state<F: BlockFile>(
  rows: &mut ShardDb<F>,
  log_file: &F,
  (applied, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  index_needs_checkpoint: bool,
  (open_health, shared_payloads): (
    crate::texts::OpenHealthSummary,
    std::collections::HashSet<Identity>,
  ),
) -> Result<StoreIndexState, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if index_needs_checkpoint && applied > preamble_len {
    let bounds = PayloadBounds::for_checkpoint(preamble_len, applied)?;
    let rebuilt = validate_populated_checkpoint_rows(rows, bounds, page_size)?;
    let mut index_state = StoreIndexState {
      watches: crate::texts::UnhealthyWatches::default(),
      shared_payloads: rebuilt.shared_payloads,
    };
    let mut scopes = std::collections::BTreeMap::<u128, crate::texts::RepoHealScope>::new();
    for &repo in rebuilt.open_health.unhealthy_texts.keys() {
      scopes.entry(repo).or_default().texts = true;
    }
    for repo in rebuilt.open_health.repos_with_dead_tools {
      scopes.entry(repo).or_default().tools = true;
    }
    if !scopes.is_empty() {
      let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
        texts_of_changeset_in(rows, log_file, (applied, seal), repo, keeper)
      };
      for (repo, scope) in scopes {
        heal_and_refresh_repo(
          rows,
          repo,
          page_size,
          scope,
          &mut entries_of,
          &mut index_state,
        )?;
      }
    }
    return Ok(index_state);
  }
  let watches = if open_health.is_empty() {
    crate::texts::UnhealthyWatches::default()
  } else {
    let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
      texts_of_changeset_in(rows, log_file, (applied, seal), repo, keeper)
    };
    crate::texts::seed_unhealthy_watches(rows, open_health, page_size, &mut entries_of)?
  };
  Ok(StoreIndexState {
    watches,
    shared_payloads,
  })
}

/// Validates `rows` for a non-zero checkpoint offset (`applied == preamble_len` or
/// `applied >= preamble_len + MIN_RECORD_BYTES`) before any file or row mutation: refuses any
/// non-metadata or malformed metadata row at `applied == preamble_len`, and for populated
/// checkpoints validates every `S`, `G`, `C`, `P`, `B`, `T`, `H`, `K`, and `I` row (refusing
/// unknown, conflicting-boundary, or out-of-bounds rows) while returning [`ValidatedCheckpoint`].
fn validate_nonzero_checkpoint_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  applied: u64,
  preamble_len: u64,
  page_size: usize,
) -> Result<ValidatedCheckpoint, StoreError> {
  if applied == preamble_len {
    reject_data_rows_at_preamble(rows, page_size)?;
    return Ok(ValidatedCheckpoint::default());
  }
  let bounds = PayloadBounds::for_checkpoint(preamble_len, applied)?;
  validate_populated_checkpoint_rows(rows, bounds, page_size)
}

/// Validates `rows` against its checkpoint offset `applied` before any file or row mutation:
/// refuses non-seal rows at `applied == 0`, any non-metadata or malformed metadata row at
/// `applied == preamble_len`, and any malformed, unknown, conflicting-boundary, or out-of-bounds
/// row across all tables for `applied >= preamble_len + MIN_RECORD_BYTES`.
fn validate_checkpoint_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  applied: u64,
  preamble_len: u64,
  page_size: usize,
) -> Result<ValidatedCheckpoint, StoreError> {
  if applied == 0 {
    reject_unexpected_applied_zero_rows(rows, applied)?;
    return Ok(ValidatedCheckpoint::default());
  }
  validate_nonzero_checkpoint_rows(rows, applied, preamble_len, page_size)
}

/// Returns `true` when a damaged preamble log of `file_len` bytes paired with `rows` at `applied`
/// represents an uninitialized store interrupted mid-first-open preamble write: `file_len <=
/// preamble_len`, `applied == 0`, and zero rows of any kind (`S`, `G`, `C`, `P`, `B`, `T`, `K`,
/// `H`, `I`) in `rows`.
fn is_torn_first_open_preamble<F: BlockFile>(
  file_len: u64,
  preamble_len: u64,
  rows: &mut ShardDb<F>,
  applied: u64,
) -> Result<bool, StoreError> {
  if file_len > preamble_len || applied != 0 {
    return Ok(false);
  }
  Ok(!has_any_rows(rows)?)
}

/// Pairs an already-sealed `log_file` with `rows`, refusing impossible checkpoint offsets
/// (`1..SEAL_PREAMBLE_BYTES`, `(SEAL_PREAMBLE_BYTES + 1)..(SEAL_PREAMBLE_BYTES + MIN_RECORD_BYTES)`),
/// a truncated log, a mismatched `SEAL_ROW`, data rows at `applied == 0` or `applied == 48`,
/// out-of-bounds `C` rows, or a seal-less `rows` with `applied > 0` or pre-existing rows without
/// mutating either file, and mirroring `seal` into a fresh empty `rows` when rebuilding.
fn prepare_sealed_log<F: BlockFile>(
  log_file: F,
  seal: [u8; SEAL_BYTES],
  (mut rows, applied, page_size): (ShardDb<F>, u64, usize),
) -> Result<OpenedStoreFiles<F>, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  reject_invalid_checkpoint_applied(applied, preamble_len)?;
  let replay_from = applied.max(preamble_len);
  if log_file.len()? < replay_from {
    return Err(StoreError::Log(LogError::Corrupt(
      "a missing or truncated changeset log",
    )));
  }
  let (seal_written_to_rows, open_health, shared_payloads) = match read_seal_row(&mut rows)? {
    Some(existing) if existing != seal => {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    Some(_) => {
      let validated = validate_checkpoint_rows(&mut rows, applied, preamble_len, page_size)?;
      if applied > preamble_len {
        verify_record_boundary_at(&log_file, applied, &seal, validated.boundary)?;
      }
      (false, validated.open_health, validated.shared_payloads)
    }
    None if applied > 0 || has_any_rows(&mut rows)? => {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    None => {
      rows.put(&[SEAL_ROW], &seal)?;
      (
        true,
        crate::texts::OpenHealthSummary::default(),
        std::collections::HashSet::new(),
      )
    }
  };
  Ok(OpenedStoreFiles {
    log_file,
    rows,
    seal,
    applied,
    replay_from,
    page_size,
    seal_written_to_rows,
    repair_preamble: false,
    open_health,
    shared_payloads,
  })
}

/// Returns `true` when `rows` holds at least one `CHANGESETS` (`C`) row.
fn has_changeset_rows<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<bool, StoreError> {
  let start = [CHANGESETS];
  let end = [CHANGESETS.saturating_add(1)];
  let mut found = Rows::new();
  rows.scan(&start, Some(&end), 1, &mut found, &mut Vec::new())?;
  Ok(found.get(0).is_some())
}

/// Updates `newest` with the largest changeset row offset in `[preamble_len, file_len)` present in
/// one scanned `page`, skipping any malformed `C` row instead of aborting preamble repair.
fn max_row_offset_in_page(page: &Rows, preamble_len: u64, file_len: u64, newest: &mut Option<u64>) {
  for (key, entry) in page.iter() {
    let Ok(row) = decode_changeset(key, entry) else {
      continue;
    };
    if (preamble_len..file_len).contains(&row.offset) {
      *newest = Some(newest.map_or(row.offset, |prev| prev.max(row.offset)));
    }
  }
}

/// Finds the largest changeset row offset in `[preamble_len, file_len)` stored in `rows` to use as
/// an O(1) verification hint when record 0 at `preamble_len` is itself damaged.
fn newest_changeset_offset<F: BlockFile>(
  rows: &mut ShardDb<F>,
  preamble_len: u64,
  file_len: u64,
  page_size: usize,
) -> Result<Option<u64>, StoreError> {
  let per_page = page_size
    .checked_div(CHANGESET_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1);
  let mut start = vec![CHANGESETS];
  let mut next = Vec::new();
  let mut page = Rows::new();
  let end = [CHANGESETS.saturating_add(1)];
  let mut newest: Option<u64> = None;
  loop {
    page.clear();
    let more = rows.scan(&start, Some(&end), per_page, &mut page, &mut next)?;
    max_row_offset_in_page(&page, preamble_len, file_len, &mut newest);
    if !more {
      return Ok(newest);
    }
    std::mem::swap(&mut start, &mut next);
  }
}

/// Verifies that `log_file` genuinely belongs to `rows`'s backup `seal` before repairing a damaged
/// `SLSE` preamble: an empty-store checkpoint (`applied == SEAL_PREAMBLE_BYTES` with zero `C` rows)
/// requires either an empty-payload log (`file_len == SEAL_PREAMBLE_BYTES`) or at least one intact
/// committed record under `seal` (trailing uncommitted bytes past `SEAL_PREAMBLE_BYTES` with no
/// committed record refuse self-repair fail-closed); non-empty logs check record 0 at
/// `preamble_len` first (zero `C`-row scan on the common path) before falling back to a resilient
/// `C`-row hint and linear resync verified by the 256-bit keyed BLAKE3 `seal` digest.
fn verify_damaged_preamble_match<F: BlockFile>(
  log_file: &F,
  rows: &mut ShardDb<F>,
  (file_len, preamble_len, applied, page_size): (u64, u64, u64, usize),
  seal: &[u8; SEAL_BYTES],
) -> Result<(), StoreError> {
  if file_len == preamble_len {
    if applied != preamble_len || has_changeset_rows(rows)? {
      return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
    }
    return Ok(());
  }
  if has_valid_record_at(log_file, (preamble_len, file_len), seal)? {
    return Ok(());
  }
  let hint = newest_changeset_offset(rows, preamble_len, file_len, page_size)?;
  if !verify_seal_matches_log(log_file, file_len, seal, hint)? {
    return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
  }
  Ok(())
}

/// Verifies that `rows` holds a backup `SEAL_ROW` matching `log_file`, valid checkpoint rows, and
/// an exact committed record boundary at `applied` (when `applied > preamble_len`), then returns
/// the opened store files with `repair_preamble = true` so [`Store::open`] rewrites the damaged
/// `SLSE` preamble only after replay succeeds.
fn verify_and_repair_damaged_preamble<F: BlockFile>(
  log_file: F,
  (mut rows, applied, page_size): (ShardDb<F>, u64, usize),
  (file_len, preamble_len, replay_from): (u64, u64, u64),
) -> Result<OpenedStoreFiles<F>, StoreError> {
  let Some(seal) = read_seal_row(&mut rows)? else {
    return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
  };
  reject_unexpected_applied_zero_rows(&mut rows, applied)?;
  verify_damaged_preamble_match(
    &log_file,
    &mut rows,
    (file_len, preamble_len, applied, page_size),
    &seal,
  )?;
  let (open_health, shared_payloads) = if applied > 0 {
    let validated = validate_nonzero_checkpoint_rows(&mut rows, applied, preamble_len, page_size)?;
    if applied > preamble_len {
      verify_record_boundary_at(&log_file, applied, &seal, validated.boundary)?;
    }
    (validated.open_health, validated.shared_payloads)
  } else {
    (
      crate::texts::OpenHealthSummary::default(),
      std::collections::HashSet::new(),
    )
  };
  Ok(OpenedStoreFiles {
    log_file,
    rows,
    seal,
    applied,
    replay_from,
    page_size,
    seal_written_to_rows: false,
    repair_preamble: true,
    open_health,
    shared_payloads,
  })
}

/// Recovers a log whose leading `SLSE` preamble is damaged: reinitializes an uninitialized torn
/// first-open preamble (`file_len <= SEAL_PREAMBLE_BYTES`, `applied == 0`, zero rows in `rows`),
/// or repairs an existing store's preamble only when `rows` holds the backup `SEAL_ROW`, `applied`
/// and every `C` row satisfy checkpoint bounds, `log_file` reaches `applied.max(SEAL_PREAMBLE_BYTES)`,
/// and the log verifies under that backup seal.
fn prepare_damaged_preamble_log<F: BlockFile>(
  log_file: F,
  existing_rows: Option<(ShardDb<F>, u64, usize)>,
) -> Result<OpenedStoreFiles<F>, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let Some((mut rows, applied, page_size)) = existing_rows else {
    return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
  };
  let file_len = log_file.len()?;
  if is_torn_first_open_preamble(file_len, preamble_len, &mut rows, applied)? {
    slates_machine::log_line!(
      "slates-store: reinitializing torn first-open seal preamble ({file_len} bytes)"
    );
    return prepare_empty_log(log_file, (rows, applied, page_size));
  }
  reject_invalid_checkpoint_applied(applied, preamble_len)?;
  let replay_from = applied.max(preamble_len);
  if file_len < replay_from {
    return Err(StoreError::Log(LogError::Corrupt(
      "a missing or truncated changeset log",
    )));
  }
  verify_and_repair_damaged_preamble(
    log_file,
    (rows, applied, page_size),
    (file_len, preamble_len, replay_from),
  )
}

/// Initializes an empty `log_file` with a durable `SLSE` preamble, reusing `SEAL_ROW` from `rows`
/// if present or generating fresh OS randomness (refusing `S+ghost` data rows or a seal-less `rows`
/// with pre-existing rows without mutating either file).
fn prepare_empty_log<F: BlockFile>(
  log_file: F,
  (mut rows, applied, page_size): (ShardDb<F>, u64, usize),
) -> Result<OpenedStoreFiles<F>, StoreError> {
  if applied > 0 {
    return Err(StoreError::Log(LogError::Corrupt(
      "a missing or truncated changeset log",
    )));
  }
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let (seal, seal_written_to_rows) = match read_seal_row(&mut rows)? {
    Some(existing) => {
      reject_unexpected_applied_zero_rows(&mut rows, applied)?;
      (existing, false)
    }
    None if has_any_rows(&mut rows)? => {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    None => {
      let fresh = generate_seal()?;
      rows.put(&[SEAL_ROW], &fresh)?;
      (fresh, true)
    }
  };
  write_seal_preamble(&log_file, &seal)?;
  Ok(OpenedStoreFiles {
    log_file,
    rows,
    seal,
    applied,
    replay_from: preamble_len,
    page_size,
    seal_written_to_rows,
    repair_preamble: false,
    open_health: crate::texts::OpenHealthSummary::default(),
    shared_payloads: std::collections::HashSet::new(),
  })
}

/// Opens an existing store file `name` without creating it.
fn open_existing(root: &StoreRoot, name: &str) -> Result<DeviceFile, StoreError> {
  Ok(DeviceFile::adopt(
    root.open_file(name)?,
    &root.path_of(name),
    CachingRequest::Buffered,
    Alignment::BYTE,
  )?)
}

/// Opens (creating on first use) the store file `name` as a buffered device file.
fn adopt(root: &StoreRoot, name: &str) -> Result<DeviceFile, StoreError> {
  let file = if root.exists(name)? {
    root.open_file(name)?
  } else {
    root.create(name)?
  };
  Ok(DeviceFile::adopt(
    file,
    &root.path_of(name),
    CachingRequest::Buffered,
    Alignment::BYTE,
  )?)
}

/// Rejects invalid `Sizing` parameters against `min_page` (at least [`MIN_PAGE`]) before creating
/// any store file on disk.
fn validate_sizing_bounds(sizing: Sizing, min_page: usize) -> Result<(), StoreError> {
  engine_sizing_for_page(min_page.max(MIN_PAGE), sizing).map(|_| ())
}

/// Opens an existing non-empty [`ROWS_FILE`] without mutating it, returning `None` when the file
/// is 0 bytes (uninitialized).
fn open_rows_existing(
  root: &StoreRoot,
  sizing: Sizing,
) -> Result<Option<(ShardDb<DeviceFile>, u64, usize)>, StoreError> {
  let rows_file = open_existing(root, ROWS_FILE)?;
  if rows_file.len()? == 0 {
    return Ok(None);
  }
  let (config, mem_limit, trunk) = engine_sizing(&rows_file, sizing)?;
  let page_size = config.page_size;
  let (rows, applied) = ShardDb::open(rows_file, config, mem_limit, trunk)?;
  Ok(Some((rows, applied, page_size)))
}

/// Creates (or initializes an existing 0-byte) [`ROWS_FILE`] and empty [`ShardDb`] (`applied == 0`).
fn create_rows_fresh(
  root: &StoreRoot,
  sizing: Sizing,
) -> Result<(ShardDb<DeviceFile>, u64, usize), StoreError> {
  let rows_file = adopt(root, ROWS_FILE)?;
  let (config, mem_limit, trunk) = engine_sizing(&rows_file, sizing)?;
  let page_size = config.page_size;
  let rows = ShardDb::create(rows_file, config, mem_limit, trunk)?;
  Ok((rows, 0, page_size))
}

/// Opens an existing non-empty [`ROWS_FILE`], or creates/initializes a fresh one when absent or
/// 0 bytes, validating sizing bounds against `known_page` (or [`MIN_PAGE`]) before creating any
/// file.
fn open_or_create_rows(
  root: &StoreRoot,
  rows_existed: bool,
  known_page: Option<usize>,
  sizing: Sizing,
) -> Result<(ShardDb<DeviceFile>, u64, usize), StoreError> {
  validate_sizing_bounds(sizing, known_page.unwrap_or(MIN_PAGE))?;
  if rows_existed && let Some(opened) = open_rows_existing(root, sizing)? {
    return Ok(opened);
  }
  create_rows_fresh(root, sizing)
}

/// Initializes a store whose [`LOG_FILE`] is absent or empty, checking `rows` before creating the
/// log file and writing a durable `SLSE` preamble at offset 0.
fn open_empty_store_log(
  root: &StoreRoot,
  existing_log: Option<DeviceFile>,
  rows_existed: bool,
  sizing: Sizing,
) -> Result<OpenedStoreFiles<DeviceFile>, StoreError> {
  let known_page = existing_log.as_ref().map(|file| file.layout_block().get());
  let mut rows_state = open_or_create_rows(root, rows_existed, known_page, sizing)?;
  if rows_state.1 > 0 {
    return Err(StoreError::Log(LogError::Corrupt(
      "a missing or truncated changeset log",
    )));
  }
  if read_seal_row(&mut rows_state.0)?.is_some() {
    reject_unexpected_applied_zero_rows(&mut rows_state.0, rows_state.1)?;
  } else if has_any_rows(&mut rows_state.0)? {
    return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
  }
  let log_file = match existing_log {
    Some(file) => file,
    None => adopt(root, LOG_FILE)?,
  };
  prepare_empty_log(log_file, rows_state)
}

/// Handles a [`LogHead::DamagedPreamble`] store log: reinitializes a torn first-open preamble
/// when an empty 0-byte `ROWS_FILE` exists beside a `<= SEAL_PREAMBLE_BYTES` log, otherwise
/// delegates to [`prepare_damaged_preamble_log`].
fn open_damaged_preamble_store_log(
  root: &StoreRoot,
  log_file: DeviceFile,
  rows_existed: bool,
  sizing: Sizing,
) -> Result<OpenedStoreFiles<DeviceFile>, StoreError> {
  let existing = if rows_existed {
    open_rows_existing(root, sizing)?
  } else {
    None
  };
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let file_len = log_file.len()?;
  if rows_existed && existing.is_none() && file_len <= preamble_len {
    validate_sizing_bounds(sizing, log_file.layout_block().get())?;
    slates_machine::log_line!(
      "slates-store: reinitializing torn first-open seal preamble ({file_len} bytes)"
    );
    return open_empty_store_log(root, Some(log_file), rows_existed, sizing);
  }
  prepare_damaged_preamble_log(log_file, existing)
}

/// Inspects [`LOG_FILE`] before touching [`ROWS_FILE`], refusing unsupported formats or corrupt
/// preambles without mutating any file, and prepares both files with a durable seal.
fn open_store_files(
  root: &StoreRoot,
  sizing: Sizing,
) -> Result<OpenedStoreFiles<DeviceFile>, StoreError> {
  let rows_existed = root.exists(ROWS_FILE)?;
  if !root.exists(LOG_FILE)? {
    return open_empty_store_log(root, None, rows_existed, sizing);
  }
  let log_file = open_existing(root, LOG_FILE)?;
  match inspect_log_file(&log_file)? {
    LogHead::Empty => open_empty_store_log(root, Some(log_file), rows_existed, sizing),
    LogHead::Sealed(Seal(seal)) => {
      let known_page = Some(log_file.layout_block().get());
      let rows_state = open_or_create_rows(root, rows_existed, known_page, sizing)?;
      prepare_sealed_log(log_file, seal, rows_state)
    }
    LogHead::DamagedPreamble => {
      open_damaged_preamble_store_log(root, log_file, rows_existed, sizing)
    }
  }
}

/// Pure sizing derivation for `page_size`: checks extent pages (`>= 2`), disk allowance
/// (`>= MIN_STORE_EXTENTS`), memory (`>= 2` leaf entries), and trunk fanout (`>= 2`).
fn engine_sizing_for_page(
  page_size: usize,
  sizing: Sizing,
) -> Result<(Config, usize, TrunkConfig), StoreError> {
  let page = u64::try_from(page_size).map_err(|_| StoreError::Sizing("a page past u64"))?;
  let extent_pages = sizing
    .extent_bytes
    .checked_div(page)
    .and_then(|pages| u32::try_from(pages).ok())
    .filter(|pages| *pages > 1)
    .ok_or(StoreError::Sizing("an extent under two pages"))?;
  let extent_bytes = page
    .checked_mul(u64::from(extent_pages))
    .ok_or(StoreError::Sizing("an extent past u64"))?;
  let max_extents = sizing
    .disk
    .checked_div(extent_bytes)
    .filter(|extents| *extents >= MIN_STORE_EXTENTS)
    .ok_or(StoreError::Sizing(
      "a disk allowance under five extents (superblocks, initial and next allocator maps, initial branch, and initial trunk)",
    ))?;
  let min_entries =
    u64::try_from(MIN_TRUNK_DEGREE).map_err(|_| StoreError::Sizing("no memory for a row"))?;
  let leaf_entries = sizing
    .memory
    .checked_div(CHANGESET_ENTRY_BYTES)
    .and_then(|entries| u64::try_from(entries).ok())
    .filter(|entries| *entries >= min_entries)
    .ok_or(StoreError::Sizing("no memory for a row"))?;
  if sizing.fanout < MIN_TRUNK_DEGREE {
    return Err(StoreError::Sizing("a trunk fanout under two"));
  }
  Ok((
    Config {
      page_size,
      extent_pages,
      max_extents,
    },
    memtable_bytes(sizing.memory),
    TrunkConfig {
      fanout: sizing.fanout,
      leaf_entries,
    },
  ))
}

/// The engine's shape from the caller's sizing: its page the file's layout block, its extents bounded by the disk
/// allowed, its leaves by the memory lent over a row's bytes.
fn engine_sizing(
  file: &DeviceFile,
  sizing: Sizing,
) -> Result<(Config, usize, TrunkConfig), StoreError> {
  engine_sizing_for_page(file.layout_block().get(), sizing)
}

/// A standing grant's id (its `G` row's key, and what each landing's header names as its `grant`): its directory's
/// device and inode, hashed (so a directory replaced at the same path is another
/// grant's).
pub fn grant_id(device: u64, inode: u64) -> u64 {
  let mut hasher = blake3::Hasher::new_derive_key(GRANT_ID_CONTEXT);
  hasher.update(&device.to_le_bytes());
  hasher.update(&inode.to_le_bytes());
  let hash = hasher.finalize();
  let mut id = [0u8; U64];
  id.copy_from_slice(hash.as_bytes().get(..U64).unwrap_or(&[0u8; U64]));
  u64::from_le_bytes(id)
}

/// The memtable's bytes from the memory lent, `memory`: at most what its arena's 32-bit offsets address (mantle's
/// `BTreeMem::new` refuses a larger arena, "a memtable past 4 GiB"). Until 2026-11-20 the whole loan was the memtable,
/// so a shard's reserve of tens of GiB (a Mac Studio's) refused every landing (A-645 (a)'s run found it).
fn memtable_bytes(memory: usize) -> usize {
  memory.min(usize::try_from(u32::MAX).unwrap_or(usize::MAX))
}

/// The changeset row at `key`, decoded; none where no changeset landed there.
fn changeset_row<F: BlockFile>(
  rows: &mut ShardDb<F>,
  key: &[u8],
) -> Result<Option<Changeset>, StoreError> {
  let mut value = Vec::new();
  if !rows.get(key, &mut value)? {
    return Ok(None);
  }
  decode_changeset(key, &value).map(Some)
}

/// Forgets one payload section during [`Store::forget`] or changeset replacement: uses the O(1)
/// identity lookup when the section's CRC-32C matches on disk, and falls back to
/// [`payloads::forget_by_offset`] when damaged so its `P` and `B` rows never leak, recording any
/// primary `P` [`Identity`] deleted with no surviving healthy alternate in `deleted_payloads`.
/// Returns `(rows_changed, saw_corrupt)`.
fn forget_payload_section<F: BlockFile>(
  rows: &mut ShardDb<F>,
  (file, end, seal): (&F, u64, &[u8; SEAL_BYTES]),
  section: &Section,
  page_size: usize,
  (value, buffer): (&mut Vec<u8>, &mut Vec<u8>),
  deleted_payloads: &mut Vec<Identity>,
) -> Result<(u64, bool), StoreError> {
  match verified_identity_of_section(file, section, buffer) {
    Ok(identity) => Ok((
      payloads::forget_in_log_tracking(
        rows,
        (file, end, seal),
        &identity,
        section.offset,
        value,
        deleted_payloads,
      )?,
      false,
    )),
    Err(LogError::Corrupt(what)) => {
      slates_machine::log_line!(
        "slates-store: forget cleaned damaged payload at offset={} len={} by offset ({what})",
        section.offset,
        section.len
      );
      Ok((
        payloads::forget_by_offset(
          rows,
          (file, end, seal),
          section.offset,
          page_size,
          deleted_payloads,
        )?,
        true,
      ))
    }
    Err(error) => Err(error.into()),
  }
}

/// Decodes and concatenates every `SectionKind::Texts` section of a record in order into one flat
/// ordinal list.
fn read_record_texts<F: BlockFile>(
  file: &F,
  sections: &[Section],
  buffer: &mut Vec<u8>,
) -> Result<Vec<crate::texts::TextEntry>, StoreError> {
  let mut entries = Vec::new();
  for section in sections {
    if section.kind == SectionKind::Texts {
      let mut next = section_texts(file, section, buffer)?;
      entries.append(&mut next);
    }
  }
  Ok(entries)
}

/// Outcome of retiring one record's keyed and text-index rows.
struct ForgetRecordOutcome {
  rows_changed: u64,
  retired_texts: bool,
  saw_corrupt: bool,
  needs_survivor_heal: bool,
  watch_updates: Vec<(u128, crate::texts::WatchUpdate)>,
  dead_tool_payloads: std::collections::BTreeMap<u128, std::collections::HashSet<Identity>>,
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Converts a single repository's [`crate::texts::WatchUpdate`] into a compact update list (zero
/// heap allocation on `WatchUpdate::NoChange`).
fn single_watch_update(
  repository: u128,
  update: crate::texts::WatchUpdate,
) -> Vec<(u128, crate::texts::WatchUpdate)> {
  if update == crate::texts::WatchUpdate::NoChange {
    Vec::new()
  } else {
    vec![(repository, update)]
  }
}

/// Converts a single repository's dead-`P` `I` watch payloads into a per-repo map (empty when none).
fn single_dead_tool_payloads(
  repository: u128,
  payloads: std::collections::HashSet<Identity>,
) -> std::collections::BTreeMap<u128, std::collections::HashSet<Identity>> {
  let mut out = std::collections::BTreeMap::new();
  if !payloads.is_empty() {
    out.insert(repository, payloads);
  }
  out
}

/// Forgets every `Texts` section of a record in one flat ordinal pass during [`Store::forget`] or
/// changeset replacement: uses the fast [`crate::texts::forget_rows`] path when every `Texts`
/// section verifies on disk, and falls back to bounded repository-scoped cleanup via
/// [`crate::texts::forget_rows_by_sequence`] when any `Texts` section is damaged.
fn forget_record_texts<F: BlockFile>(
  rows: &mut ShardDb<F>,
  (file, end, seal): (&F, u64, &[u8; SEAL_BYTES]),
  (repository, sequence): (u128, u64),
  (sections, page_size, healing): (&[Section], usize, crate::texts::SurvivorHealing),
  buffer: &mut Vec<u8>,
) -> Result<ForgetRecordOutcome, StoreError> {
  if !sections
    .iter()
    .any(|section| section.kind == SectionKind::Texts)
  {
    return Ok(ForgetRecordOutcome {
      rows_changed: 0,
      retired_texts: false,
      saw_corrupt: false,
      needs_survivor_heal: false,
      watch_updates: Vec::new(),
      dead_tool_payloads: std::collections::BTreeMap::new(),
      promoted_payloads: std::collections::HashSet::new(),
    });
  }
  let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
    texts_of_changeset_in(rows, file, (end, seal), repo, keeper)
  };
  match read_record_texts(file, sections, buffer) {
    Ok(entries) => {
      let outcome = crate::texts::forget_rows(
        rows,
        (repository, sequence),
        &entries,
        healing,
        &mut entries_of,
      )?;
      Ok(ForgetRecordOutcome {
        rows_changed: outcome.rows_changed,
        retired_texts: !entries.is_empty(),
        saw_corrupt: false,
        needs_survivor_heal: outcome.needs_survivor_heal,
        watch_updates: single_watch_update(repository, outcome.watch_update),
        dead_tool_payloads: single_dead_tool_payloads(repository, outcome.dead_tool_payloads),
        promoted_payloads: outcome.promoted_payloads,
      })
    }
    Err(StoreError::Log(LogError::Corrupt(what))) => {
      slates_machine::log_line!(
        "slates-store: forget cleaned damaged texts section repo={repository} seq={sequence} ({what})"
      );
      let outcome = crate::texts::forget_rows_by_sequence(
        rows,
        (repository, sequence),
        (page_size, healing),
        &mut entries_of,
      )?;
      Ok(ForgetRecordOutcome {
        rows_changed: outcome.rows_changed,
        retired_texts: true,
        saw_corrupt: true,
        needs_survivor_heal: outcome.needs_survivor_heal,
        watch_updates: single_watch_update(repository, outcome.watch_update),
        dead_tool_payloads: single_dead_tool_payloads(repository, outcome.dead_tool_payloads),
        promoted_payloads: outcome.promoted_payloads,
      })
    }
    Err(error) => Err(error),
  }
}

/// Fallback cleanup when a forgotten or replaced changeset's record header or section heads fail
/// verification on disk: removes all `P`/`B` rows in `[row.offset, range_end)` and all
/// `K`/`H`/`T`/`I` rows of `(row.repository, row.sequence)`, verifying any promoted alternates and
/// keepers against the true committed log `end` and recording deleted primary payloads into
/// `deleted_payloads`.
fn forget_corrupt_record<F: BlockFile>(
  rows: &mut ShardDb<F>,
  (file, end, seal): (&F, u64, &[u8; SEAL_BYTES]),
  row: &Changeset,
  (range_end, page_size, healing): (u64, usize, crate::texts::SurvivorHealing),
  deleted_payloads: &mut Vec<Identity>,
) -> Result<ForgetRecordOutcome, StoreError> {
  let range = (row.offset, range_end);
  let payload_rows =
    payloads::forget_by_offset_range(rows, (file, end, seal), range, page_size, deleted_payloads)?;
  let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
    texts_of_changeset_in(rows, file, (end, seal), repo, keeper)
  };
  let text_outcome = crate::texts::forget_rows_by_sequence(
    rows,
    (row.repository, row.sequence),
    (page_size, healing),
    &mut entries_of,
  )?;
  Ok(ForgetRecordOutcome {
    rows_changed: payload_rows.saturating_add(text_outcome.rows_changed),
    retired_texts: true,
    saw_corrupt: true,
    needs_survivor_heal: text_outcome.needs_survivor_heal,
    watch_updates: single_watch_update(row.repository, text_outcome.watch_update),
    dead_tool_payloads: single_dead_tool_payloads(row.repository, text_outcome.dead_tool_payloads),
    promoted_payloads: text_outcome.promoted_payloads,
  })
}

/// Forgets every keyed (`Payload`, `Record`, `Texts`) and text-index (`Texts`) section of a record
/// whose section heads decoded cleanly, recording any primary `P` deleted with no surviving
/// healthy alternate into `deleted_payloads`.
fn forget_record_sections<F: BlockFile>(
  rows: &mut ShardDb<F>,
  log_ctx: (&F, u64, &[u8; SEAL_BYTES]),
  (repository, sequence): (u128, u64),
  (sections, page_size, healing): (&[Section], usize, crate::texts::SurvivorHealing),
  (value, buffer, deleted_payloads): (&mut Vec<u8>, &mut Vec<u8>, &mut Vec<Identity>),
) -> Result<ForgetRecordOutcome, StoreError> {
  let mut forgotten = 0_u64;
  let mut saw_corrupt = false;
  for section in sections {
    if section.kind.keyed() {
      let (changed, corrupt) = forget_payload_section(
        rows,
        log_ctx,
        section,
        page_size,
        (value, buffer),
        deleted_payloads,
      )?;
      forgotten = forgotten.saturating_add(changed);
      saw_corrupt |= corrupt;
    }
  }
  let text_outcome = forget_record_texts(
    rows,
    log_ctx,
    (repository, sequence),
    (sections, page_size, healing),
    buffer,
  )?;
  Ok(ForgetRecordOutcome {
    rows_changed: forgotten.saturating_add(text_outcome.rows_changed),
    retired_texts: text_outcome.retired_texts,
    saw_corrupt: saw_corrupt || text_outcome.saw_corrupt,
    needs_survivor_heal: text_outcome.needs_survivor_heal,
    watch_updates: text_outcome.watch_updates,
    dead_tool_payloads: text_outcome.dead_tool_payloads,
    promoted_payloads: text_outcome.promoted_payloads,
  })
}

/// Selects deleted primary payload identities eligible for `heal_deleted_payloads`: all deleted
/// payloads when `shared_payloads` is `None` or the forgotten record hit corruption, otherwise
/// only identities tracked in `shared_payloads`.
fn deleted_payloads_to_heal(
  deleted_payloads: &[Identity],
  shared_payloads: Option<&std::collections::HashSet<Identity>>,
  saw_corrupt: bool,
) -> Vec<Identity> {
  match shared_payloads {
    Some(shared) if !saw_corrupt => deleted_payloads
      .iter()
      .copied()
      .filter(|id| shared.contains(id))
      .collect(),
    _ => deleted_payloads.to_vec(),
  }
}

/// Releases every indexed keyed (`P`, `B`) and text (`K`, `H`, `T`, `I`) row belonging to `row`,
/// falling back cleanly to offset-range (capped at `range_cap`) and sequence scans whenever the
/// record, keyed section, or `Texts` section fails verification on disk, while verifying all
/// promoted alternates and surviving keepers against the true committed log `end`. Runs
/// `heal_deleted_payloads` immediately when `healing == SurvivorHealing::Immediate` for any
/// deleted payload permitted by `shared_payloads` (`None` or corrupt record heals all deleted
/// payloads); on `SurvivorHealing::Deferred` leaves `deleted_payloads` for the caller after
/// `put_entries`.
fn forget_record_rows_with_cap<F: BlockFile>(
  rows: &mut ShardDb<F>,
  (file, end, seal): (&F, u64, &[u8; SEAL_BYTES]),
  row: &Changeset,
  (range_cap, page_size, healing): (u64, usize, crate::texts::SurvivorHealing),
  shared_payloads: Option<&std::collections::HashSet<Identity>>,
  (value, buffer, deleted_payloads): (&mut Vec<u8>, &mut Vec<u8>, &mut Vec<Identity>),
) -> Result<ForgetRecordOutcome, StoreError> {
  let mut outcome = match sections_of(file, end, seal, row) {
    Ok(sections) => forget_record_sections(
      rows,
      (file, end, seal),
      (row.repository, row.sequence),
      (&sections, page_size, healing),
      (value, buffer, deleted_payloads),
    )?,
    Err(StoreError::Log(LogError::Corrupt(what))) => {
      slates_machine::log_line!(
        "slates-store: forget cleaned damaged changeset record repo={} seq={} offset={} ({what})",
        row.repository,
        row.sequence,
        row.offset
      );
      let range_end = row.offset.saturating_add(row.len).min(range_cap);
      forget_corrupt_record(
        rows,
        (file, end, seal),
        row,
        (range_end, page_size, healing),
        deleted_payloads,
      )?
    }
    Err(error) => return Err(error),
  };
  if healing == crate::texts::SurvivorHealing::Immediate && !deleted_payloads.is_empty() {
    let to_heal = deleted_payloads_to_heal(deleted_payloads, shared_payloads, outcome.saw_corrupt);
    if !to_heal.is_empty() {
      let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
        texts_of_changeset_in(rows, file, (end, seal), repo, keeper)
      };
      let healed = crate::texts::heal_deleted_payloads(rows, &to_heal, page_size, &mut entries_of)?;
      outcome.watch_updates.extend(healed.text_updates);
      for (repo, payloads) in healed.dead_tool_payloads {
        outcome
          .dead_tool_payloads
          .entry(repo)
          .or_default()
          .extend(payloads);
      }
      outcome.promoted_payloads.extend(healed.promoted_payloads);
    }
  }
  Ok(outcome)
}

/// Applies watch updates, dead-`P` `I` watches, and promoted payloads from a [`ForgetRecordOutcome`]
/// onto `index_state`, returning `true` when `repository`'s `T` watch was already replaced in full.
fn apply_forget_index_updates(
  repository: u128,
  outcome: &mut ForgetRecordOutcome,
  index_state: &mut StoreIndexState,
) -> bool {
  let mut replaced_repo_texts = false;
  for (repo, update) in core::mem::take(&mut outcome.watch_updates) {
    if repo == repository && matches!(update, crate::texts::WatchUpdate::ReplaceTexts { .. }) {
      replaced_repo_texts = true;
    }
    index_state.watches.apply(repo, update);
  }
  for (repo, payloads) in core::mem::take(&mut outcome.dead_tool_payloads) {
    index_state.watches.merge_repo_tools(repo, payloads);
  }
  index_state
    .shared_payloads
    .extend(core::mem::take(&mut outcome.promoted_payloads));
  replaced_repo_texts
}

/// Refreshes remaining active watches on `repository` after `rows.delete(&key)` removes a
/// forgotten changeset that carried `Texts` (pruning retired non-canonical alternate keepers while
/// keeping payload-only forgets in watched repositories O(1)).
fn refresh_repo_watches_after_forget<F: BlockFile>(
  rows: &mut ShardDb<F>,
  log: &ChangesetLog<F>,
  seal: &[u8; SEAL_BYTES],
  (repository, page_size): (u128, usize),
  (retired_texts, replaced_repo_texts): (bool, bool),
  watches: &mut crate::texts::UnhealthyWatches,
) -> Result<(), StoreError> {
  if !retired_texts {
    return Ok(());
  }
  let Some(mut scope) = watches.refresh_scope(repository) else {
    return Ok(());
  };
  if replaced_repo_texts {
    scope.texts = false;
  }
  if !scope.any() {
    return Ok(());
  }
  let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
    texts_of_changeset_in(rows, log.file(), (log.end(), seal), repo, keeper)
  };
  refresh_repo_watches_in(rows, repository, page_size, scope, &mut entries_of, watches)
}

/// Generic implementation of [`Store::forget`] over any [`BlockFile`]: cleans every indexed row
/// (`P`, `B`, `K`, `H`, `T`, `I`, `C`), updates `index_state` (refreshing active watches on
/// `repository` after deleting `C` when the forgotten changeset carried `Texts` so retiring a
/// non-canonical alternate keeper prunes stale bases/payloads while payload-only forgets stay
/// O(1)), and checkpoints `rows` at `log.end()`, falling back cleanly to offset-range and
/// sequence scans whenever the record, payload, or `Texts` section is corrupt.
fn forget_changeset<F: BlockFile>(
  rows: &mut ShardDb<F>,
  log: &ChangesetLog<F>,
  (repository, sequence): (u128, u64),
  page_size: usize,
  (value, buffer, index_state): (&mut Vec<u8>, &mut Vec<u8>, &mut StoreIndexState),
) -> Result<u64, StoreError> {
  let key = changeset_key(repository, sequence);
  let Some(row) = changeset_row(rows, &key)? else {
    return Ok(0);
  };
  let seal = log.seal();
  let mut deleted_payloads = Vec::new();
  let mut outcome = forget_record_rows_with_cap(
    rows,
    (log.file(), log.end(), &seal),
    &row,
    (
      u64::MAX,
      page_size,
      crate::texts::SurvivorHealing::Immediate,
    ),
    Some(&index_state.shared_payloads),
    (value, buffer, &mut deleted_payloads),
  )?;
  let replaced_repo_texts = apply_forget_index_updates(repository, &mut outcome, index_state);
  rows.delete(&key)?;
  refresh_repo_watches_after_forget(
    rows,
    log,
    &seal,
    (repository, page_size),
    (outcome.retired_texts, replaced_repo_texts),
    &mut index_state.watches,
  )?;
  for id in deleted_payloads {
    if !index_state.watches.is_payload_watched(&id) {
      index_state.shared_payloads.remove(&id);
    }
  }
  rows.checkpoint(log.end())?;
  Ok(outcome.rows_changed.saturating_add(1))
}

/// The `Texts` entries of a committed record's section `section`, read whole from `file` into
/// `buffer` and verified against `section.crc`.
fn section_texts<F: BlockFile>(
  file: &F,
  section: &crate::log::Section,
  buffer: &mut Vec<u8>,
) -> Result<Vec<crate::texts::TextEntry>, StoreError> {
  let len =
    usize::try_from(section.len).map_err(|_| StoreError::Sizing("a texts section past memory"))?;
  buffer.clear();
  buffer
    .try_reserve_exact(len)
    .map_err(|_| StoreError::Sizing("a texts section past memory"))?;
  buffer.resize(len, 0);
  file
    .read_exact_at(buffer, section.offset)
    .map_err(LogError::from)?;
  section.verify_bytes(buffer)?;
  crate::texts::decode(buffer).map_err(|_| StoreError::BadRow)
}

/// All `Texts` entries of repository `repository`'s changeset `sequence`, concatenated across
/// every `SectionKind::Texts` section in record order within the committed prefix `[0, end)` (none
/// where it landed none, or no such changeset is held).
fn texts_of_changeset_in<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  (end, seal): (u64, &[u8; SEAL_BYTES]),
  repository: u128,
  sequence: u64,
) -> Result<Vec<crate::texts::TextEntry>, StoreError> {
  let Some(row) = changeset_row(rows, &changeset_key(repository, sequence))? else {
    return Ok(Vec::new());
  };
  let mut buffer = Vec::new();
  let sections = sections_of(file, end, seal, &row)?;
  read_record_texts(file, &sections, &mut buffer)
}

/// The sections named by a changeset row within a committed prefix of the log.
fn sections_of<F: BlockFile>(
  file: &F,
  end: u64,
  seal: &[u8; SEAL_BYTES],
  row: &Changeset,
) -> Result<Vec<crate::log::Section>, StoreError> {
  let record_end = row
    .offset
    .checked_add(row.len)
    .ok_or(LogError::Corrupt("a record's length"))?;
  if record_end > end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a record past the committed records",
    )));
  }
  let header = crate::log::header_in(file, row.offset, end, seal)?;
  if header.repository != row.repository
    || header.sequence != row.sequence
    || header.tool != row.tool
    || header.work != row.work
  {
    return Err(StoreError::Log(LogError::Corrupt("a changeset's header")));
  }
  let located = Located {
    offset: row.offset,
    header,
    identity: row.identity,
    len: row.len,
    flush_ns: 0,
  };
  Ok(sections_in(file, &located, seal)?)
}

/// The changeset row's key.
fn changeset_key(repository: u128, sequence: u64) -> [u8; KEY_BYTES] {
  let mut key = [0u8; KEY_BYTES];
  put(&mut key, 0, &[CHANGESETS]);
  put(&mut key, AFTER_TAG, &repository.to_be_bytes());
  put(&mut key, K_SEQUENCE, &sequence.to_be_bytes());
  key
}

/// Resolves one section's raw bytes from either caller bytes or `staging`.
fn resolve_contents<'a>(
  contents: &Contents<'a>,
  staging: &'a Staging,
) -> Result<&'a [u8], StoreError> {
  match contents {
    Contents::Bytes(bytes) => Ok(*bytes),
    Contents::Staged(identity) => staging.get(identity).ok_or(StoreError::NotStaged),
  }
}

/// Key of block `block_idx` of the multi-piece payload section at `section_offset` in the log.
fn block_key(section_offset: u64, block_idx: u64) -> [u8; BLOCK_KEY_BYTES] {
  let mut key = [0u8; BLOCK_KEY_BYTES];
  put(&mut key, 0, &[BLOCK_DIGESTS]);
  put(&mut key, AFTER_TAG, &section_offset.to_be_bytes());
  put(&mut key, BK_INDEX, &block_idx.to_be_bytes());
  key
}

/// Starts the keyed BLAKE3 hasher for block `block_idx` of the payload section at
/// `(section_offset, section_len)`. Shared by streaming landing accumulation and disk reads.
fn start_block_hasher(
  seal: &[u8; SEAL_BYTES],
  section_offset: u64,
  section_len: u64,
  block_idx: u64,
) -> blake3::Hasher {
  let mut hasher = blake3::Hasher::new_keyed(seal);
  hasher.update(BLOCK_MAC_DOMAIN);
  hasher.update(&section_offset.to_le_bytes());
  hasher.update(&section_len.to_le_bytes());
  hasher.update(&block_idx.to_le_bytes());
  hasher
}

/// Computes the 32-byte keyed BLAKE3 block digest for block `block_idx` of the payload section at
/// `(section_offset, section_len)`.
fn keyed_block_tag(
  seal: &[u8; SEAL_BYTES],
  section_offset: u64,
  section_len: u64,
  block_idx: u64,
  block_bytes: &[u8],
) -> Identity {
  let mut hasher = start_block_hasher(seal, section_offset, section_len, block_idx);
  hasher.update(block_bytes);
  *hasher.finalize().as_bytes()
}

/// Deletes every per-block keyed digest `B` row belonging to a multi-piece keyed section at
/// `(section_offset, section_len)`. No-op when `section_len <= PIECE_BYTES`.
fn delete_block_digests<F: BlockFile>(
  rows: &mut ShardDb<F>,
  section_offset: u64,
  section_len: u64,
) -> Result<(), StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  if section_len <= piece_cap {
    return Ok(());
  }
  let blocks = section_len.div_ceil(piece_cap);
  for block_idx in 0..blocks {
    rows.delete(&block_key(section_offset, block_idx))?;
  }
  Ok(())
}

/// Builds a [`KnownKeyedSection`] from an already-read and CRC-verified slice `bytes` (e.g. a
/// `Texts` section during replay) without re-reading disk.
fn known_keyed_from_bytes(
  seal: &[u8; SEAL_BYTES],
  section_offset: u64,
  section_len: u64,
  bytes: &[u8],
) -> Result<KnownKeyedSection, StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let identity: Identity = *blake3::hash(bytes).as_bytes();
  let mut block_digests = Vec::new();
  if section_len > piece_cap {
    for (idx, chunk) in bytes.chunks(PIECE_BYTES).enumerate() {
      let block_idx = u64::try_from(idx).map_err(|_| StoreError::BadRow)?;
      block_digests.push(keyed_block_tag(
        seal,
        section_offset,
        section_len,
        block_idx,
        chunk,
      ));
    }
  }
  Ok(KnownKeyedSection {
    offset: section_offset,
    len: section_len,
    identity,
    block_digests,
  })
}

/// Streams a keyed `section` from `file` in [`PIECE_BYTES`] blocks (peak read buffer = one
/// [`PIECE_BYTES`] slice), verifying `section.crc` and computing its whole-section BLAKE3 identity
/// plus per-block keyed digests (`> PIECE_BYTES`) in a single pass with zero mutations to `rows`.
fn verify_keyed_section_and_block_digests<F: BlockFile>(
  file: &F,
  seal: &[u8; SEAL_BYTES],
  section: &Section,
  buffer: &mut Vec<u8>,
) -> Result<KnownKeyedSection, StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let multi_piece = section.len > piece_cap;
  buffer.resize(PIECE_BYTES, 0);
  let mut crc = section.crc_verifier();
  let mut hasher = blake3::Hasher::new();
  let mut block_digests = Vec::new();
  let mut done = 0u64;
  let mut block_idx = 0u64;
  while done < section.len {
    let left = section.len.checked_sub(done).ok_or(StoreError::BadRow)?;
    let step = usize::try_from(left.min(piece_cap)).map_err(|_| StoreError::BadRow)?;
    let slice = buffer.get_mut(..step).ok_or(StoreError::BadRow)?;
    let at = section.offset.checked_add(done).ok_or(StoreError::BadRow)?;
    file.read_exact_at(slice, at).map_err(LogError::from)?;
    crc.update(slice);
    hasher.update(slice);
    if multi_piece {
      block_digests.push(keyed_block_tag(
        seal,
        section.offset,
        section.len,
        block_idx,
        slice,
      ));
    }
    done = done
      .checked_add(u64::try_from(step).map_err(|_| StoreError::BadRow)?)
      .ok_or(StoreError::BadRow)?;
    block_idx = block_idx.checked_add(1).ok_or(StoreError::BadRow)?;
  }
  crc.finish()?;
  Ok(KnownKeyedSection {
    offset: section.offset,
    len: section.len,
    identity: *hasher.finalize().as_bytes(),
    block_digests,
  })
}

/// Persists precomputed `B` rows (when `known.block_digests` is non-empty) and the `P` row for a
/// verified [`KnownKeyedSection`] without touching `file`.
fn write_known_keyed_section<F: BlockFile>(
  rows: &mut ShardDb<F>,
  known: &KnownKeyedSection,
  value: &mut Vec<u8>,
) -> Result<(), StoreError> {
  for (idx, tag) in known.block_digests.iter().enumerate() {
    let block_idx = u64::try_from(idx).map_err(|_| StoreError::BadRow)?;
    rows.put(&block_key(known.offset, block_idx), tag)?;
  }
  payloads::keep(rows, &known.identity, known.offset, known.len, value)
}

/// Verifies a zero-length span request (checking the empty-bytes BLAKE3 identity when the whole
/// payload is empty).
fn verify_empty_span(identity: &Identity, landed_len: u64) -> Result<Vec<u8>, StoreError> {
  if landed_len == 0 && *blake3::hash(&[]).as_bytes() != *identity {
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  Ok(Vec::new())
}

/// Reads a single-piece (`<= PIECE_BYTES`) payload in one log read, verifies its whole-payload
/// BLAKE3 against `identity`, and returns `[span_start..span_end)`.
fn read_verified_single_piece<F: BlockFile>(
  log: &ChangesetLog<F>,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  (at, landed_len): (u64, u64),
  (span_start, span_end): (u64, u64),
) -> Result<Vec<u8>, StoreError> {
  let total = usize::try_from(landed_len).map_err(|_| StoreError::BadRow)?;
  let mut bytes = vec![0u8; total];
  log.read_at(&mut bytes, at)?;
  metrics.bytes_hashed = metrics.bytes_hashed.saturating_add(landed_len);
  if *blake3::hash(&bytes).as_bytes() != *identity {
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  metrics.verifications = metrics.verifications.saturating_add(1);
  if span_start == 0 && span_end == landed_len {
    return Ok(bytes);
  }
  let from = usize::try_from(span_start).map_err(|_| StoreError::BadRow)?;
  let to = usize::try_from(span_end).map_err(|_| StoreError::BadRow)?;
  bytes
    .get(from..to)
    .map(<[u8]>::to_vec)
    .ok_or(StoreError::BadRow)
}

/// Authenticates every [`PIECE_BYTES`] block in `aligned` (starting at `first_block`) against its
/// durable keyed BLAKE3 `B` row in `rows`.
fn verify_aligned_blocks<F: BlockFile>(
  rows: &mut ShardDb<F>,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  first_block: u64,
  aligned: &[u8],
) -> Result<(), StoreError> {
  let mut expected = Vec::with_capacity(IDENTITY);
  for (rel_idx, block_bytes) in aligned.chunks(PIECE_BYTES).enumerate() {
    let rel_u64 = u64::try_from(rel_idx).map_err(|_| StoreError::BadRow)?;
    let block_idx = first_block.checked_add(rel_u64).ok_or(StoreError::BadRow)?;
    expected.clear();
    if !rows.get(&block_key(at, block_idx), &mut expected)? || expected.len() != IDENTITY {
      return Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest",
      )));
    }
    let hashed = u64::try_from(block_bytes.len()).map_err(|_| StoreError::BadRow)?;
    metrics.bytes_hashed = metrics.bytes_hashed.saturating_add(hashed);
    let tag = keyed_block_tag(seal, at, landed_len, block_idx, block_bytes);
    if tag.as_slice() != expected.as_slice() {
      return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
    }
  }
  Ok(())
}

/// Reads the block-aligned span covering `[span_start, span_end)` of a multi-piece payload in one
/// [`ChangesetLog::read_at`] call, verifies every touched block against its `B` row, and returns
/// the exact requested slice.
fn read_verified_multi_piece<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  metrics: &mut PieceMetrics,
  (at, landed_len): (u64, u64),
  (span_start, span_end): (u64, u64),
) -> Result<Vec<u8>, StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let last_byte = span_end.checked_sub(1).ok_or(StoreError::BadRow)?;
  let first_block = span_start
    .checked_div(piece_cap)
    .ok_or(StoreError::BadRow)?;
  let last_block = last_byte.checked_div(piece_cap).ok_or(StoreError::BadRow)?;
  let aligned_start = first_block
    .checked_mul(piece_cap)
    .ok_or(StoreError::BadRow)?;
  let aligned_end = last_block
    .checked_add(1)
    .and_then(|next| next.checked_mul(piece_cap))
    .map_or(landed_len, |end| end.min(landed_len));
  let aligned_len = usize::try_from(
    aligned_end
      .checked_sub(aligned_start)
      .ok_or(StoreError::BadRow)?,
  )
  .map_err(|_| StoreError::BadRow)?;
  let mut aligned = Vec::new();
  aligned
    .try_reserve_exact(aligned_len)
    .map_err(|_| StoreError::Sizing("a payload span past memory"))?;
  aligned.resize(aligned_len, 0);
  log.read_at(
    &mut aligned,
    at.checked_add(aligned_start).ok_or(StoreError::BadRow)?,
  )?;
  let seal = log.seal();
  verify_aligned_blocks(
    rows,
    metrics,
    &seal,
    (at, landed_len),
    first_block,
    &aligned,
  )?;
  metrics.verifications = metrics.verifications.saturating_add(1);
  if span_start == aligned_start && span_end == aligned_end {
    return Ok(aligned);
  }
  let from = usize::try_from(
    span_start
      .checked_sub(aligned_start)
      .ok_or(StoreError::BadRow)?,
  )
  .map_err(|_| StoreError::BadRow)?;
  let to = usize::try_from(
    span_end
      .checked_sub(aligned_start)
      .ok_or(StoreError::BadRow)?,
  )
  .map_err(|_| StoreError::BadRow)?;
  aligned
    .get(from..to)
    .map(<[u8]>::to_vec)
    .ok_or(StoreError::BadRow)
}

/// Shared verified span reader for [`Store::piece`], [`Store::places_bytes`], and
/// [`Store::text_at`]'s error fallback (`verify_place_if_on_disk`; on the happy path `read_place`
/// reads exact `place.len` spans and verifies each reconstructed text's 256-bit BLAKE3 identity
/// before caching in `TextCache`): checks the committed log boundary, verifies every touched
/// [`PIECE_BYTES`] block against `identity` (`<= PIECE_BYTES`) or `B` rows (`> PIECE_BYTES`) in
/// one log read, and updates `metrics`.
fn read_verified_span_with<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  (at, landed_len): (u64, u64),
  (span_start, span_len): (u64, u64),
) -> Result<Vec<u8>, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
  if at < preamble_len {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble",
    )));
  }
  let payload_end = at.checked_add(landed_len).ok_or(StoreError::BadRow)?;
  if payload_end > log.end() {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read past the committed records",
    )));
  }
  let span_end = span_start.checked_add(span_len).ok_or(StoreError::BadRow)?;
  if span_end > landed_len {
    return Err(StoreError::BadRow);
  }
  if span_len == 0 {
    return verify_empty_span(identity, landed_len);
  }
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  if landed_len <= piece_cap {
    return read_verified_single_piece(
      log,
      metrics,
      identity,
      (at, landed_len),
      (span_start, span_end),
    );
  }
  read_verified_multi_piece(log, rows, metrics, (at, landed_len), (span_start, span_end))
}

/// Validated index entries extracted from one committed record before any mutation of `rows`.
struct PreparedRecordRows {
  keyed: Vec<KnownKeyedSection>,
  texts: Vec<crate::texts::TextEntry>,
}

/// Existing `C` row disposition at `(located.header.repository, located.header.sequence)` before
/// applying `located`.
enum ChangesetSlot {
  /// No `C` row exists at this `(repository, sequence)`.
  Absent,
  /// Existing `C` row has `offset <= located.offset` (same-offset idempotent reapply or
  /// replacement).
  Existing(Changeset),
  /// A later landing already owns this sequence (`previous.offset > located.offset`), so applying
  /// `located` is a no-op.
  Superseded,
}

/// Reads and classifies any existing `C` row for `located` once so `put_rows_from_log` and
/// `put_changeset_in` never perform a redundant second `C` lookup.
fn existing_changeset_slot<F: BlockFile>(
  rows: &mut ShardDb<F>,
  located: &Located,
  value: &mut Vec<u8>,
) -> Result<ChangesetSlot, StoreError> {
  let key = changeset_key(located.header.repository, located.header.sequence);
  if !rows.get(&key, value)? {
    return Ok(ChangesetSlot::Absent);
  }
  let previous = decode_changeset(&key, value)?;
  if previous.offset > located.offset {
    Ok(ChangesetSlot::Superseded)
  } else {
    Ok(ChangesetSlot::Existing(previous))
  }
}

/// Validates that `entries` can be indexed with `u32` ordinals before mutating any row.
fn validate_text_entries_len(entries: &[crate::texts::TextEntry]) -> Result<(), StoreError> {
  if entries
    .len()
    .checked_sub(1)
    .is_some_and(|last| u32::try_from(last).is_err())
  {
    return Err(StoreError::BadRow);
  }
  Ok(())
}

/// Validates and extracts index entries for one `section` from `file` without mutating `rows`.
fn prepare_section_from_log<F: BlockFile>(
  file: &F,
  seal: &[u8; SEAL_BYTES],
  section: &Section,
  buffer: &mut Vec<u8>,
  prepared: &mut PreparedRecordRows,
) -> Result<(), StoreError> {
  if section.kind == SectionKind::Texts {
    let mut entries = section_texts(file, section, buffer)?;
    prepared.keyed.push(known_keyed_from_bytes(
      seal,
      section.offset,
      section.len,
      buffer,
    )?);
    prepared.texts.append(&mut entries);
    return Ok(());
  }
  if section.kind.keyed() {
    prepared.keyed.push(verify_keyed_section_and_block_digests(
      file, seal, section, buffer,
    )?);
    return Ok(());
  }
  verified_identity_of_section(file, section, buffer)?;
  Ok(())
}

/// Reads and verifies `located`'s header, section heads, keyed section CRCs/digests, and `Texts`
/// decoding from `file` BEFORE mutating any row in `rows`.
fn prepare_record_rows_from_log<F: BlockFile>(
  file: &F,
  (committed_end, seal): (u64, &[u8; SEAL_BYTES]),
  located: &Located,
  buffer: &mut Vec<u8>,
) -> Result<PreparedRecordRows, StoreError> {
  let record_end = located
    .offset
    .checked_add(located.len)
    .ok_or(LogError::Corrupt("a record's length"))?;
  if record_end > committed_end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a record past the committed records",
    )));
  }
  let disk_header = crate::log::header_in(file, located.offset, committed_end, seal)?;
  if disk_header != located.header {
    return Err(StoreError::Log(LogError::Corrupt("a header")));
  }
  crate::log::verify_trailer_in(file, committed_end, located)?;
  let sections = sections_in(file, located, seal)?;
  let mut prepared = PreparedRecordRows {
    keyed: Vec::new(),
    texts: Vec::new(),
  };
  for section in &sections {
    prepare_section_from_log(file, seal, section, buffer, &mut prepared)?;
  }
  validate_text_entries_len(&prepared.texts)?;
  Ok(prepared)
}

/// Checks that one precomputed [`KnownKeyedSection`] from [`OpenPayloads`] matches its committed
/// `section` descriptor and expected multi-piece block count.
fn validate_known_keyed_section(
  section: &Section,
  known: &KnownKeyedSection,
) -> Result<(), StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let expected_blocks = if section.len > piece_cap {
    usize::try_from(section.len.div_ceil(piece_cap)).map_err(|_| StoreError::BadRow)?
  } else {
    0
  };
  if known.offset != section.offset
    || known.len != section.len
    || known.block_digests.len() != expected_blocks
  {
    return Err(StoreError::BadRow);
  }
  Ok(())
}

/// Decodes and concatenates every raw `SectionKind::Texts` payload buffered during a live landing
/// into one flat ordinal sequence BEFORE committing the record's `SLCC` trailer to `LOG_FILE`.
fn decode_open_texts(raw_texts: &[Vec<u8>]) -> Result<Vec<crate::texts::TextEntry>, StoreError> {
  let mut combined = Vec::new();
  for bytes in raw_texts {
    let mut entries = crate::texts::decode(bytes).map_err(|_| StoreError::BadRow)?;
    combined.append(&mut entries);
  }
  validate_text_entries_len(&combined)?;
  Ok(combined)
}

/// Checks that every existing `P` row matching a keyed section in `keyed` decodes cleanly and has
/// the same length before mutating `C` or retiring a replaced changeset, returning the set of
/// identities that ALREADY existed in `P`.
fn validate_existing_payload_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  keyed: &[KnownKeyedSection],
  value: &mut Vec<u8>,
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  let mut existing = std::collections::HashSet::new();
  for item in keyed {
    if rows.get(&content_key(&item.identity), value)? {
      let (_, current_len) = decode_content(value).ok_or(StoreError::BadRow)?;
      if current_len != item.len {
        return Err(StoreError::BadRow);
      }
      existing.insert(item.identity);
    }
  }
  Ok(existing)
}

/// Validates existing `C` and `P` rows touched by an open landing BEFORE committing its `SLCC`
/// trailer to `LOG_FILE` so a malformed row refuses without leaving a wedged committed record.
fn validate_pre_commit_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  header: &Header,
  known_keyed: &[KnownKeyedSection],
  value: &mut Vec<u8>,
) -> Result<(), StoreError> {
  let key = changeset_key(header.repository, header.sequence);
  if rows.get(&key, value)? {
    let _ = decode_changeset(&key, value)?;
  }
  let _ = validate_existing_payload_rows(rows, known_keyed, value)?;
  Ok(())
}

/// Prepares index entries for a live [`Store::commit_landing`] from precomputed `sections`,
/// `known_keyed`, and already-decoded flat `texts` (performing zero log read-back and zero
/// duplicate `Texts` decoding).
fn prepare_record_rows_known(
  sections: &[Section],
  known_keyed: Vec<KnownKeyedSection>,
  (texts_sections, texts): (usize, Vec<crate::texts::TextEntry>),
) -> Result<PreparedRecordRows, StoreError> {
  let mut known_iter = known_keyed.into_iter();
  let mut keyed = Vec::new();
  let mut seen_texts = 0usize;
  for section in sections {
    if section.kind.keyed() {
      let item = known_iter.next().ok_or(StoreError::BadRow)?;
      validate_known_keyed_section(section, &item)?;
      keyed.push(item);
    }
    if section.kind == SectionKind::Texts {
      seen_texts = seen_texts.saturating_add(1);
    }
  }
  if known_iter.next().is_some() || seen_texts != texts_sections {
    return Err(StoreError::BadRow);
  }
  Ok(PreparedRecordRows { keyed, texts })
}

/// Precomputed keyed digests and pre-decoded flat `Texts` entries (plus section count) supplied by
/// a live [`Store::commit_landing`] so row indexing performs zero log read-back.
type KnownLanding<'a> = (
  &'a [Section],
  Vec<KnownKeyedSection>,
  (usize, Vec<crate::texts::TextEntry>),
);

/// Post-`put_entries` healing triggers collected during [`apply_prepared_record_rows`].
struct PostPutHealing<'a> {
  shared_deleted: &'a [Identity],
  current_heal: crate::texts::RepoHealScope,
  current_refresh: crate::texts::RepoHealScope,
  other_watched_repos: std::collections::BTreeMap<u128, crate::texts::RepoHealScope>,
  put_watch: crate::texts::RepoWatch,
}

/// Applies `outcome` from `heal_unhealthy_repo` or `refresh_repo_watches` onto `watches`.
fn apply_repo_heal_watches(
  repository: u128,
  outcome: crate::texts::RepoHealOutcome,
  watches: &mut crate::texts::UnhealthyWatches,
) -> std::collections::HashSet<Identity> {
  if let Some((texts, payloads)) = outcome.texts {
    watches.replace_repo_texts(repository, texts, payloads);
  }
  if let Some(tool_payloads) = outcome.tool_payloads {
    watches.replace_repo_tools(repository, tool_payloads);
  }
  outcome.promoted_payloads
}

/// Runs `heal_unhealthy_repo` for `repository` over `scope` and updates `index_state`.
fn heal_and_refresh_repo<F: BlockFile>(
  rows: &mut ShardDb<F>,
  repository: u128,
  page_size: usize,
  scope: crate::texts::RepoHealScope,
  entries_of: &mut crate::texts::EntriesOf<'_, F>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  let outcome = crate::texts::heal_unhealthy_repo(rows, repository, page_size, scope, entries_of)?;
  let promoted = apply_repo_heal_watches(repository, outcome, &mut index_state.watches);
  index_state.shared_payloads.extend(promoted);
  Ok(())
}

/// Runs read-only `refresh_repo_watches` for `repository` over `scope` and updates `watches`.
fn refresh_repo_watches_in<F: BlockFile>(
  rows: &mut ShardDb<F>,
  repository: u128,
  page_size: usize,
  scope: crate::texts::RepoHealScope,
  entries_of: &mut crate::texts::EntriesOf<'_, F>,
  watches: &mut crate::texts::UnhealthyWatches,
) -> Result<(), StoreError> {
  let outcome = crate::texts::refresh_repo_watches(rows, repository, page_size, scope, entries_of)?;
  let _ = apply_repo_heal_watches(repository, outcome, watches);
  Ok(())
}

/// Runs post-`put_entries` shared-payload deletion healing and targeted per-repository `T`/`I`
/// healing (skipping `heal_deleted_payloads` completely on single-owner replacements where
/// `shared_deleted` is empty, and running `heal_and_refresh_repo` at most once per distinct
/// disrupted or watched repository on shared-payload disruptions or watch hits), updating
/// `index_state` in place and pruning unwatched deleted payloads from `shared_payloads`.
fn finish_post_put_healing<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  repository: u128,
  healing: PostPutHealing<'_>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  if healing.shared_deleted.is_empty()
    && !healing.current_heal.any()
    && !healing.current_refresh.any()
    && healing.other_watched_repos.is_empty()
  {
    index_state
      .watches
      .merge_repo(repository, healing.put_watch);
    return Ok(());
  }
  let mut entries_of = |rows: &mut ShardDb<F>, repo: u128, keeper: u64| {
    texts_of_changeset_in(rows, file, (committed_end, seal), repo, keeper)
  };
  if !healing.shared_deleted.is_empty() {
    let healed = crate::texts::heal_deleted_payloads(
      rows,
      healing.shared_deleted,
      page_size,
      &mut entries_of,
    )?;
    for (repo, update) in healed.text_updates {
      index_state.watches.apply(repo, update);
    }
    for (repo, payloads) in healed.dead_tool_payloads {
      index_state.watches.merge_repo_tools(repo, payloads);
    }
    index_state.shared_payloads.extend(healed.promoted_payloads);
  }
  if healing.current_heal.any() {
    heal_and_refresh_repo(
      rows,
      repository,
      page_size,
      healing.current_heal,
      &mut entries_of,
      index_state,
    )?;
  }
  index_state
    .watches
    .merge_repo_unreplaced(repository, healing.put_watch, healing.current_heal);
  if healing.current_refresh.any() {
    refresh_repo_watches_in(
      rows,
      repository,
      page_size,
      healing.current_refresh,
      &mut entries_of,
      &mut index_state.watches,
    )?;
  }
  for (other_repo, scope) in healing.other_watched_repos {
    heal_and_refresh_repo(
      rows,
      other_repo,
      page_size,
      scope,
      &mut entries_of,
      index_state,
    )?;
  }
  for id in healing.shared_deleted {
    if !index_state.watches.is_payload_watched(id) {
      index_state.shared_payloads.remove(id);
    }
  }
  Ok(())
}

/// Returns `true` when primary `P[identity]` currently points inside `range`.
fn primary_payload_in_range<F: BlockFile>(
  rows: &mut ShardDb<F>,
  identity: &Identity,
  range: std::ops::Range<u64>,
  value: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  if !rows.get(&content_key(identity), value)? {
    return Ok(false);
  }
  let (current_offset, _) = decode_content(value).ok_or(StoreError::BadRow)?;
  Ok(range.contains(&current_offset))
}

/// Returns the subset of `keyed` whose primary `P` row is owned by `located` itself after
/// `put_changeset_in`: freshly created payloads (`!already_existing.contains(id)`) need zero
/// lookups, while pre-existing payloads perform one `P` point check so same-sequence retries stay
/// unshared and cross-changeset ownership (including promoted alternates) is detected accurately.
fn self_owned_landing_payloads<F: BlockFile>(
  rows: &mut ShardDb<F>,
  located: &Located,
  keyed: &[KnownKeyedSection],
  already_existing: &std::collections::HashSet<Identity>,
  value: &mut Vec<u8>,
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  let located_range = located.offset..located.offset.saturating_add(located.len);
  let mut self_owned = std::collections::HashSet::with_capacity(keyed.len());
  for item in keyed {
    if !already_existing.contains(&item.identity)
      || primary_payload_in_range(rows, &item.identity, located_range.clone(), value)?
    {
      self_owned.insert(item.identity);
    }
  }
  Ok(self_owned)
}

/// Records arriving watched payloads and any payload referenced by `prepared.texts` whose primary
/// `P` row is not owned by `located` itself into `index_state.shared_payloads`.
fn record_landing_shared_payloads<F: BlockFile>(
  rows: &mut ShardDb<F>,
  located: &Located,
  prepared: &PreparedRecordRows,
  already_existing: &std::collections::HashSet<Identity>,
  value: &mut Vec<u8>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  for item in &prepared.keyed {
    if index_state.watches.is_payload_watched(&item.identity) {
      index_state.shared_payloads.insert(item.identity);
    }
  }
  if prepared.texts.is_empty() {
    return Ok(());
  }
  let self_owned =
    self_owned_landing_payloads(rows, located, &prepared.keyed, already_existing, value)?;
  for entry in &prepared.texts {
    if !self_owned.contains(&entry.place.payload) {
      index_state.shared_payloads.insert(entry.place.payload);
    }
  }
  Ok(())
}

/// Computes `(current_heal, current_refresh)` for `located.header.repository` after `put_entries`:
/// runs `heal_unhealthy_repo` on `tools` whenever a watched tool payload landed OR `put_entries`
/// healed a dead-`P` `I` row (pruning stale `tool_payloads` on fresh lands, same-changeset
/// dead-then-live heals, and replacements alike), and runs read-only `refresh_repo_watches` ONLY
/// when a replacement actually retired a `Texts` section on an already-watched repository.
fn post_put_repo_scopes(
  outcome: &PutChangesetOutcome,
  put_outcome: &crate::texts::PutEntriesOutcome,
  text_watch_hit: bool,
  repo_payload_scope: crate::texts::RepoHealScope,
  had_watch: crate::texts::RepoHealScope,
) -> (crate::texts::RepoHealScope, crate::texts::RepoHealScope) {
  let current_heal = crate::texts::RepoHealScope {
    texts: outcome.needs_survivor_heal
      || put_outcome.overwrote_deleted_payload_t
      || text_watch_hit
      || repo_payload_scope.texts,
    tools: repo_payload_scope.tools || put_outcome.healed_dead_tool,
  };
  let retired_may_prune_watch = outcome.replaced && outcome.retired_texts;
  let current_refresh = crate::texts::RepoHealScope {
    texts: retired_may_prune_watch && had_watch.texts && !current_heal.texts,
    tools: retired_may_prune_watch && had_watch.tools && !current_heal.tools,
  };
  (current_heal, current_refresh)
}

/// Applies validated `prepared` rows: publishes `located`'s freshly committed `B`/`P` rows before
/// retiring any replaced `previous` changeset (deferring repository survivor healing and shared
/// deleted-payload healing across the transient gap), updates `C`, records shared payload
/// references, indexes `Texts`, and then runs unified post-`put_entries` healing once `located`'s
/// texts and payloads are live.
fn apply_prepared_record_rows<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  log_ctx: (u64, &[u8; SEAL_BYTES], usize),
  (located, previous): (&Located, Option<&Changeset>),
  (prepared, already_existing_payloads): (PreparedRecordRows, std::collections::HashSet<Identity>),
  (value, corrupt_rows_skipped, index_state): (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  for item in &prepared.keyed {
    write_known_keyed_section(rows, item, value)?;
  }
  let mut payload_hits = index_state
    .watches
    .payload_hits(prepared.keyed.iter().map(|item| item.identity));
  let mut deleted_payloads = Vec::new();
  let outcome = put_changeset_in(
    rows,
    file,
    log_ctx,
    (located, previous),
    crate::texts::SurvivorHealing::Deferred,
    (value, &mut deleted_payloads),
    corrupt_rows_skipped,
  )?;
  if !outcome.applied {
    return Ok(());
  }
  index_state
    .shared_payloads
    .extend(outcome.promoted_payloads.iter().copied());
  record_landing_shared_payloads(
    rows,
    located,
    &prepared,
    &already_existing_payloads,
    value,
    index_state,
  )?;
  let shared_deleted = deleted_payloads_to_heal(
    &deleted_payloads,
    Some(&index_state.shared_payloads),
    outcome.saw_corrupt,
  );
  let repo = located.header.repository;
  let text_watch_hit = index_state.watches.any_text_watched(repo, &prepared.texts);
  let mut put_outcome = if !prepared.texts.is_empty() {
    crate::texts::put_entries(rows, &located.header, prepared.texts, &shared_deleted)?
  } else {
    crate::texts::PutEntriesOutcome::default()
  };
  let repo_payload_scope = payload_hits.remove(&repo).unwrap_or_default();
  let had_watch = index_state.watches.refresh_scope(repo).unwrap_or_default();
  let (current_heal, current_refresh) = post_put_repo_scopes(
    &outcome,
    &put_outcome,
    text_watch_hit,
    repo_payload_scope,
    had_watch,
  );
  put_outcome
    .watch
    .merge_tool_payloads(outcome.dead_tool_payloads);
  finish_post_put_healing(
    rows,
    file,
    log_ctx,
    repo,
    PostPutHealing {
      shared_deleted: &shared_deleted,
      current_heal,
      current_refresh,
      other_watched_repos: payload_hits,
      put_watch: put_outcome.watch,
    },
    index_state,
  )
}

/// Puts every row of the committed record `located`: validates every section (header, section
/// heads, CRCs, keyed digests, `Texts` decoding, and existing matching `P` rows) BEFORE forgetting
/// any replaced `previous` changeset or overwriting `C`, then writes the `C` row, `B` and `P` rows
/// for every keyed section (`Payload`, `Record`, `Texts`), and `K`/`H`/`I`/`T` rows for its
/// `Texts`. Live landings pass `Some((sections, known_keyed, (texts_sections, decoded_texts)))`
/// from [`OpenPayloads`] so keyed and `Texts` sections apply with zero log read-back; replay and
/// [`Store::applied`] pass `None`.
fn put_rows_from_log<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  (value, buffer): (&mut Vec<u8>, &mut Vec<u8>),
  known: Option<KnownLanding<'_>>,
  (corrupt_rows_skipped, index_state): (&mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  let previous = match existing_changeset_slot(rows, located, value)? {
    ChangesetSlot::Superseded => return Ok(()),
    ChangesetSlot::Absent => None,
    ChangesetSlot::Existing(row) => Some(row),
  };
  let prepared = match known {
    Some((sections, known_keyed, decoded_texts)) => {
      prepare_record_rows_known(sections, known_keyed, decoded_texts)?
    }
    None => prepare_record_rows_from_log(file, (committed_end, seal), located, buffer)?,
  };
  let already_existing = validate_existing_payload_rows(rows, &prepared.keyed, value)?;
  apply_prepared_record_rows(
    rows,
    file,
    (committed_end, seal, page_size),
    (located, previous.as_ref()),
    (prepared, already_existing),
    (value, corrupt_rows_skipped, index_state),
  )
}

/// Generic implementation of [`Store::commit_landing`] over any [`BlockFile`]: checks open-record
/// completeness, decodes and validates every `SectionKind::Texts` section and touched existing
/// rows BEFORE writing the `SLCC` trailer (abandoning uncommitted bytes on refusal so `log.end()`
/// never advances past a refused landing), commits the open record with its closed section
/// descriptors, and applies its rows with zero log read-back.
fn commit_open_landing_in<F: BlockFile>(
  log: &mut ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  open_payloads: &mut OpenPayloads,
  page_size: usize,
  value: &mut Vec<u8>,
  (corrupt_rows_skipped, index_state): (&mut u64, &mut StoreIndexState),
) -> Result<Located, StoreError> {
  let header = match log.check_open_ready() {
    Ok(header) => header,
    Err(error) => {
      log.abandon_open();
      *open_payloads = OpenPayloads::default();
      return Err(error.into());
    }
  };
  let (known_keyed, raw_texts) = open_payloads.finish();
  let texts_sections = raw_texts.len();
  let decoded_texts = match decode_open_texts(&raw_texts).and_then(|decoded| {
    validate_pre_commit_rows(rows, &header, &known_keyed, value).map(|()| decoded)
  }) {
    Ok(decoded) => decoded,
    Err(error) => {
      log.abandon_open();
      return Err(error);
    }
  };
  let (located, sections) = log.commit_open_with_sections()?;
  let mut buffer = Vec::new();
  let seal = log.seal();
  let committed_end = log.end();
  put_rows_from_log(
    rows,
    log.file(),
    (committed_end, &seal, page_size),
    &located,
    (value, &mut buffer),
    Some((&sections, known_keyed, (texts_sections, decoded_texts))),
    (corrupt_rows_skipped, index_state),
  )?;
  Ok(located)
}

/// Outcome of updating a `C` row (and retiring any replaced prior record).
#[derive(Default)]
struct PutChangesetOutcome {
  applied: bool,
  replaced: bool,
  retired_texts: bool,
  saw_corrupt: bool,
  needs_survivor_heal: bool,
  dead_tool_payloads: std::collections::HashSet<Identity>,
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Summary of retiring a replaced changeset's rows inside [`forget_replaced_changeset`].
struct ReplacedChangesetOutcome {
  retired_texts: bool,
  saw_corrupt: bool,
  needs_survivor_heal: bool,
  dead_tool_payloads: std::collections::HashSet<Identity>,
  promoted_payloads: std::collections::HashSet<Identity>,
}

/// Test-compatible wrapper for [`put_changeset_counted`] used by `payloads::tests`.
#[cfg(test)]
fn put_changeset<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  committed_end: u64,
  located: &Located,
  value: &mut Vec<u8>,
) -> Result<bool, StoreError> {
  let mut skipped = 0u64;
  put_changeset_counted(
    rows,
    file,
    (committed_end, &crate::log::UNSEALED, MIN_PAGE),
    located,
    value,
    &mut skipped,
  )
}

/// Standalone test wrapper for [`put_changeset_in`] running immediate survivor and deleted-payload
/// healing (used by unit tests calling `put_changeset_counted` directly without `put_entries`).
#[cfg(test)]
fn put_changeset_counted<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  log_ctx: (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  value: &mut Vec<u8>,
  corrupt_rows_skipped: &mut u64,
) -> Result<bool, StoreError> {
  let previous = match existing_changeset_slot(rows, located, value)? {
    ChangesetSlot::Superseded => return Ok(false),
    ChangesetSlot::Absent => None,
    ChangesetSlot::Existing(row) => Some(row),
  };
  let mut deleted_payloads = Vec::new();
  put_changeset_in(
    rows,
    file,
    log_ctx,
    (located, previous.as_ref()),
    crate::texts::SurvivorHealing::Immediate,
    (value, &mut deleted_payloads),
    corrupt_rows_skipped,
  )
  .map(|outcome| outcome.applied)
}

/// Releases all keyed (`P`, `B`) and text (`K`, `H`, `T`, `I`) rows owned by a replaced changeset
/// `previous`, verifying surviving alternates and keepers against the true committed log end
/// `committed_end` while capping `previous`'s own corrupt-record range at `range_cap`, counting
/// any corruption encountered during cleanup, and returning [`ReplacedChangesetOutcome`].
fn forget_replaced_changeset<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  (previous, range_cap, healing): (&Changeset, u64, crate::texts::SurvivorHealing),
  (value, deleted_payloads): (&mut Vec<u8>, &mut Vec<Identity>),
  corrupt_rows_skipped: &mut u64,
) -> Result<ReplacedChangesetOutcome, StoreError> {
  let mut buffer = Vec::new();
  let mut outcome = forget_record_rows_with_cap(
    rows,
    (file, committed_end, seal),
    previous,
    (range_cap, page_size, healing),
    None,
    (value, &mut buffer, deleted_payloads),
  )?;
  if outcome.saw_corrupt {
    *corrupt_rows_skipped = corrupt_rows_skipped.saturating_add(1);
  }
  let dead_tool_payloads = outcome
    .dead_tool_payloads
    .remove(&previous.repository)
    .unwrap_or_default();
  Ok(ReplacedChangesetOutcome {
    retired_texts: outcome.retired_texts,
    saw_corrupt: outcome.saw_corrupt,
    needs_survivor_heal: outcome.needs_survivor_heal,
    dead_tool_payloads,
    promoted_payloads: outcome.promoted_payloads,
  })
}

/// Names this record at its sequence and releases the keyed (`P`, `B`) and text (`K`, `H`, `T`,
/// `I`) rows of any record it replaces, verifying surviving alternates and keepers against the true
/// committed log end `committed_end` (never truncating to `located.offset`) and logging, counting,
/// and cleaning by offset range and sequence any replaced row whose prior log entry no longer
/// verifies. Returns `applied == false` when a later landing already owns the sequence, so
/// retrying the older apply writes no rows.
fn put_changeset_in<F: BlockFile>(
  rows: &mut ShardDb<F>,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  (located, previous): (&Located, Option<&Changeset>),
  healing: crate::texts::SurvivorHealing,
  (value, deleted_payloads): (&mut Vec<u8>, &mut Vec<Identity>),
  corrupt_rows_skipped: &mut u64,
) -> Result<PutChangesetOutcome, StoreError> {
  let header = &located.header;
  let key = changeset_key(header.repository, header.sequence);
  let mut replaced = false;
  let mut retired_texts = false;
  let mut saw_corrupt = false;
  let mut needs_survivor_heal = false;
  let mut dead_tool_payloads = std::collections::HashSet::new();
  let mut promoted_payloads = std::collections::HashSet::new();
  if let Some(previous) = previous {
    match previous.offset.cmp(&located.offset) {
      std::cmp::Ordering::Greater => {
        return Ok(PutChangesetOutcome::default());
      }
      std::cmp::Ordering::Equal => {
        return Ok(PutChangesetOutcome {
          applied: true,
          ..PutChangesetOutcome::default()
        });
      }
      std::cmp::Ordering::Less => {
        // A retried creation can reuse a sequence. Only the newly named record can keep rows there.
        replaced = true;
        let retired = forget_replaced_changeset(
          rows,
          file,
          (committed_end, seal, page_size),
          (previous, located.offset, healing),
          (value, deleted_payloads),
          corrupt_rows_skipped,
        )?;
        retired_texts = retired.retired_texts;
        saw_corrupt = retired.saw_corrupt;
        needs_survivor_heal = retired.needs_survivor_heal;
        dead_tool_payloads = retired.dead_tool_payloads;
        promoted_payloads = retired.promoted_payloads;
      }
    }
  }
  value.clear();
  value.resize(VALUE_BYTES, 0);
  put(value, 0, &located.offset.to_le_bytes());
  put(value, V_LEN, &located.len.to_le_bytes());
  put(value, V_IDENTITY, &located.identity);
  put(value, V_TOOL, &[header.tool.byte()]);
  put(value, V_WORK, &header.work.to_le_bytes());
  rows.put(&key, value)?;
  Ok(PutChangesetOutcome {
    applied: true,
    replaced,
    retired_texts,
    saw_corrupt,
    needs_survivor_heal,
    dead_tool_payloads,
    promoted_payloads,
  })
}

/// The content row's key of `identity`.
pub(crate) fn content_key(identity: &Identity) -> [u8; CONTENT_KEY_BYTES] {
  let mut key = [0u8; CONTENT_KEY_BYTES];
  put(&mut key, 0, &[CONTENTS]);
  put(&mut key, AFTER_TAG, identity);
  key
}

/// A content row's value: the offset and length.
pub(crate) fn decode_content(value: &[u8]) -> Option<(u64, u64)> {
  if value.len() != CONTENT_VALUE_BYTES {
    return None;
  }
  Some((u64_at(value, 0)?, u64_at(value, U64)?))
}

/// Writes `bytes` into `out` at `at` (a layout's field; a field past `out` is a layout fault no row reaches).
fn put(out: &mut [u8], at: usize, bytes: &[u8]) {
  if let Some(slot) = at
    .checked_add(bytes.len())
    .and_then(|end| out.get_mut(at..end))
  {
    slot.copy_from_slice(bytes);
  }
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
  bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
  field(bytes, at).map(u64::from_le_bytes)
}

fn decode_changeset(key: &[u8], value: &[u8]) -> Result<Changeset, StoreError> {
  if key.len() != KEY_BYTES || key.first() != Some(&CHANGESETS) || value.len() != VALUE_BYTES {
    return Err(StoreError::BadRow);
  }
  let tool_byte = *value.get(V_TOOL).ok_or(StoreError::BadRow)?;
  let tool = Tool::from_byte(tool_byte).ok_or(StoreError::BadRow)?;
  let be = |at: usize| {
    field(key, at)
      .map(u64::from_be_bytes)
      .ok_or(StoreError::BadRow)
  };
  let le = |at: usize| u64_at(value, at).ok_or(StoreError::BadRow);
  Ok(Changeset {
    repository: field(key, AFTER_TAG)
      .map(u128::from_be_bytes)
      .ok_or(StoreError::BadRow)?,
    sequence: be(K_SEQUENCE)?,
    offset: le(0)?,
    len: le(V_LEN)?,
    identity: field(value, V_IDENTITY).ok_or(StoreError::BadRow)?,
    tool,
    work: le(V_WORK)?,
  })
}

#[cfg(test)]
mod tests;
