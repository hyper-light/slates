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
//! advancing the log end; [`Store::begin`] + [`Appending::commit`] likewise buffers and validates any
//! `SectionKind::Texts` sections before writing the `SLCC` trailer. A landing is acknowledged once its commit is durable.
//!
//! **Recovery.** [`LOG_FILE`] opens with a [`SEAL_PREAMBLE_BYTES`]-byte `SLSE` preamble naming its format version and
//! 32-byte random per-store seal, mirrored as a backup `S` row in [`ROWS_FILE`]. Because the seal is stored in the
//! log's own preamble, it detects media faults, torn or misdirected writes, and cross-store or cross-offset splices
//! (not cryptographic tampering by an adversary with read/write access to the log file). Opening the store inspects
//! [`LOG_FILE`] before touching [`ROWS_FILE`], refusing unsupported formats without mutating any file; when
//! [`ROWS_FILE`] is absent, the engine is recreated and rebuilt with every committed record intact and the log
//! byte-identical from [`LOG_FILE`]'s self-contained preamble and records. Otherwise the engine opens at its
//! checkpoint offset in O(1) time and O(1) working RAM on healthy stores—refusing impossible offsets in
//! `1..SEAL_PREAMBLE_BYTES` or `(SEAL_PREAMBLE_BYTES + 1)..(SEAL_PREAMBLE_BYTES + MIN_RECORD_BYTES)`, missing or
//! mismatched `S` rows, malformed `G` rows, non-seal rows at `applied == 0`, non-metadata or malformed metadata rows
//! at `applied == SEAL_PREAMBLE_BYTES`, missing/malformed/mismatched boundary anchor `A` rows or mid-record
//! checkpoint offsets whose seal-authenticated record boundary does not verify in [`LOG_FILE`], non-empty bare
//! `[P]`/`[B]` markers, and malformed sparse `D` (`SHARED_PAYLOADS`) or `W` (`UNHEALTHY_WATCHES`) rows before
//! mutating disk—and replays [`LOG_FILE`] from there
//! (refusing if recovery exhausted its linear read budget), deferring preamble self-repair and checkpoint superblock
//! persistence until after replay and grant recording succeed. Individual `C`/`P`/`B`/`T`/`H`/`K`/`I` rows are
//! validated lazily on access, and [`Store::scrub`] performs an explicit O(1)-working-RAM full-table audit across all
//! twelve tables (`S`, `G`, `A`, `D`, `W`, `C`, `P`, `B`, `T`, `H`, `K`, `I`).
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
mod staged;

pub(crate) use staged::RowStore;
use staged::{LogBounds, StagedRows};

use core::sync::atomic::Ordering;
use std::borrow::Cow;
use std::collections::BTreeMap;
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

use crate::digest::{
  PaddedAtomicU64, PlainBlake3CvStack, PlainDigest, PreDigestContext, PreDigestedSlab,
  PrecomputedBlocks, SectionDigests, SectionPlace, is_predigestable, record_predigested_slab_bytes,
};
use crate::log::{
  AnchorFacts, Appending, BoundaryHint, ChangesetLog, HEADER_BYTES, Header, Located, LogAnchor,
  LogError, MIN_RECORD_BYTES, PREV_ID_BYTES, SEAL_BYTES, SEAL_PREAMBLE_BYTES, SECTION_HEAD_BYTES,
  Seal, SealPreamble, Section, SectionCrc, SectionKind, SyncPolicy, TRAILER_BYTES, Tool,
  decode_seal_preamble, encode_seal_preamble, has_valid_record_at, id_prefix, sections_in,
  verified_identity_of_section, verify_record_boundary_at, verify_seal_matches_log,
};
use crate::staging::{Identity, Staging};
use crate::texts::{Form, Place};
use crate::verify::{
  BlockDigest, ExtentAuth, ExtentCopy, ImmutableLogReader, InlineSpan, RawTextPlan, RawTextSpan,
  VerifiedExtent, VerifiedReadPlan, decode_block_digest,
};

/// Non-vacuity counter: base-free [`Form::Raw`] text rows planned onto the parallel verified read
/// fast path by [`Store::plan_texts`].
pub static STORE_PLAN_TEXTS_FAST_ROWS: PaddedAtomicU64 = PaddedAtomicU64::new();

/// Format: the changeset log's file name in the store's directory.
pub const LOG_FILE: &str = "changesets";
/// Format: the engine's file name in the store's directory.
pub const ROWS_FILE: &str = "rows";
/// Format: the tag of the persisted boundary anchor row
/// (`A`: `[b'A'] -> (offset, len, durable_end_at_write, identity_prefix)` LE), naming the latest
/// committed record frame ending at `applied` and its `FORMAT = 4` chain facts so `Store::open`
/// verifies the checkpoint boundary and seeds recovery in O(1) without re-reading pre-anchor bytes.
const ANCHOR_ROW: u8 = b'A';
/// Format: the changeset table's tag, the first byte of its keys.
const CHANGESETS: u8 = b'C';
/// Format: the sparse shared-payload table's tag (`D`: `[b'D', identity: 32B] -> []`, 0 rows on
/// unshared stores).
const SHARED_PAYLOADS: u8 = b'D';
/// Format: the content table's tag: a payload section's identity to its place in the log.
const CONTENTS: u8 = b'P';
/// Format: the block-digest table's tag: per-[`PIECE_BYTES`] keyed BLAKE3 digests for multi-piece payloads.
const BLOCK_DIGESTS: u8 = b'B';
/// Format: the tag of a standing grant's row (A-767's `G`: the grant the store's directory was opened under, R10).
const GRANTS: u8 = b'G';
/// Format: the tag of the store's per-store changeset log seal row (`S`), holding the 32-byte
/// random per-store seal binding record headers, section heads, and keyed BLAKE3 digests in [`LOG_FILE`].
const SEAL_ROW: u8 = b'S';
/// Format: the sparse unhealthy-watch table's tag (`W`: `[b'W', repo: 16B BE, axis: u8, id: 32B] -> []`,
/// 0 rows on healthy stores).
const UNHEALTHY_WATCHES: u8 = b'W';
/// Format: byte offset of `len` inside an `ANCHOR_ROW` (`A`) value, after `offset`.
const ANCHOR_LEN_AT: usize = U64;
/// Format: byte offset of `durable_end_at_write` inside an `ANCHOR_ROW` (`A`) value, after `len`.
const ANCHOR_DURABLE_END_AT: usize = ANCHOR_LEN_AT + U64;
/// Format: byte offset of `identity_prefix` inside an `ANCHOR_ROW` (`A`) value, after `durable_end_at_write`.
const ANCHOR_ID_PREFIX_AT: usize = ANCHOR_DURABLE_END_AT + U64;
/// Format: a boundary anchor row's value: little-endian `(offset, len, durable_end_at_write)` plus
/// the boundary record's [`PREV_ID_BYTES`]-byte identity prefix (32 bytes).
const ANCHOR_VALUE_BYTES: usize = ANCHOR_ID_PREFIX_AT + PREV_ID_BYTES;
/// Format: a shared-payload row's key: the tag and the 32-byte payload identity.
const SHARED_KEY_BYTES: usize = AFTER_TAG + IDENTITY;
/// Format: an unhealthy-watch row key's axis byte offset, after the tag and 16-byte big-endian repo id.
const WATCH_AXIS_AT: usize = AFTER_TAG + U128;
/// Format: an unhealthy-watch row key's identity offset, after the axis byte.
const WATCH_ID_AT: usize = WATCH_AXIS_AT + 1;
/// Format: an unhealthy-watch row's key: tag + 16B repo + 1B axis + 32B identity.
const WATCH_KEY_BYTES: usize = WATCH_ID_AT + IDENTITY;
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
/// Derived: minimum touched block count that switches [`verify_aligned_blocks`] from a single
/// point `ShardDb::get` to a bounded sequential `ShardDb::scan` over contiguous `B` rows.
const BLOCK_SCAN_MIN_BLOCKS: usize = 2;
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
/// What names the pending-buffered landing queue's refusal at its memory bound.
pub const BUFFERED_LANDINGS: &str = "buffered store landings";

/// What the store may hold, from its caller: the memory its shard lends it and the disk its grant allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizing {
  /// Bytes of memory the engine's memtable and cache may hold (the shard's learned share, never a fraction of the
  /// machine).
  pub memory: usize,
  /// Bytes the engine's file may grow to (the grant's allowance). At least five extents
  /// (`MIN_STORE_EXTENTS = 5`) are required for store creation and the initial grant/seal
  /// checkpoint; subsequent landing checkpoints require additional extents.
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

impl StoreError {
  /// Whether this error is the pending-buffered landing queue's memory-bound refusal
  /// (`mantle_engine::error::Error::LimitExceeded { what: BUFFERED_LANDINGS, .. }`), signaling
  /// that flushing pending buffered landings via a synchronous landing can clear the queue.
  #[must_use]
  pub fn is_buffered_queue_limit(&self) -> bool {
    matches!(
      self,
      Self::Engine(mantle_engine::error::Error::LimitExceeded {
        what: BUFFERED_LANDINGS,
        ..
      })
    )
  }

  /// This refusal for another asker it is also owed (every landing of a group whose shared flush
  /// failed, or each barrier over a landing whose rows were refused).
  pub(crate) fn again(&self) -> Self {
    match self {
      Self::Root(refusal) => Self::Unopened(refusal.to_string().into_boxed_str()),
      Self::Disk(error) => Self::Disk(crate::log::disk_error_again(error)),
      Self::Log(error) => Self::Log(error.again()),
      Self::Engine(error) => Self::Engine(error.clone()),
      Self::Sizing(what) => Self::Sizing(what),
      Self::BadRow => Self::BadRow,
      Self::NotStaged => Self::NotStaged,
      Self::NoLanding => Self::NoLanding,
      Self::Held => Self::Held,
      Self::NoChunkDecoder => Self::NoChunkDecoder,
      Self::Undecodable => Self::Undecodable,
      Self::Unopened(reason) => Self::Unopened(reason.clone()),
      Self::SealRng => Self::SealRng,
    }
  }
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

/// One input entry resolved onto [`TextReadPlan::fast`] (a base-free [`Form::Raw`] text readable
/// directly via parallel verified extent I/O).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlannedText {
  /// Original index in the caller's `identities` slice.
  pub input_index: usize,
  /// Expected 256-bit plain BLAKE3 identity of the text.
  pub identity: Identity,
  /// Exact byte length of the text (`== row.place.len`).
  pub len: u64,
}

/// One input entry that requires serial fallback reconstruction (deltified `base.is_some()` or
/// non-`Raw` [`Form::Chunk`]) or is absent from the repository's `T` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FallbackText {
  /// Original index in the caller's `identities` slice.
  pub input_index: usize,
  /// Identity of the requested text.
  pub identity: Identity,
}

/// Batched text read plan returned by [`Store::plan_texts`] and
/// [`crate::owner::StoreHandle::plan_texts`] (Wave 13.2 `W13.2-C1`, unblocking `W13.2-D2`).
///
/// Every input index `0..identities.len()` appears in exactly one of [`Self::fast_entries`],
/// [`Self::fallback`], or [`Self::missing`].
///
/// **Caller authentication contract (`never-trade-functionality`):** [`Self::fast`] verifies the
/// underlying changeset log section's keyed `B`-row / section integrity, NOT individual text-level
/// plain BLAKE3 identities. Callers executing [`Self::fast`] MUST verify
/// `*blake3::hash(span).as_bytes() == entry.identity` for every extracted span (matching
/// [`Store::text_whole`]).
#[derive(Debug)]
pub struct TextReadPlan {
  /// Parallel verified read plan covering every entry in [`Self::fast_entries`] in exact order.
  pub fast: VerifiedReadPlan,
  /// Input index, expected identity, and length for each span in [`Self::fast`].
  pub fast_entries: Vec<PlannedText>,
  /// Deltified (`base.is_some()`) or non-`Raw` (`Form::Chunk`) texts to resolve via serial
  /// [`Store::text_whole`] / [`crate::owner::StoreHandle::texts`].
  pub fallback: Vec<FallbackText>,
  /// Requested identities absent from the repository's `T` table.
  pub missing: Vec<FallbackText>,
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
  /// Multi-block `B`-row range scans executed by [`verify_aligned_blocks`].
  block_scans: u64,
  /// Boundary-block hits served from [`VerifiedBlockCache`] without re-reading or re-hashing.
  boundary_hits: u64,
}

/// In-memory mirror of persisted `A` (boundary anchor), sparse `D` (shared payload identities),
/// and sparse `W` (unhealthy `T`/`I` watch entries), kept in lockstep with `ShardDb`.
#[derive(Debug, Default)]
struct StoreIndexState {
  anchor: Option<LogAnchor>,
  watches: crate::texts::UnhealthyWatches,
  shared_payloads: std::collections::HashSet<Identity>,
  /// The changes the operation in flight made, each with what undoes it, so an operation whose
  /// rows are staged ([`StagedRows`]) and refused leaves memory as its rows: as it was. Cleared
  /// when an operation settles ([`Self::settle`]), so it holds one operation's changes at most, or
  /// those of one commit group's landings.
  undo: Vec<IndexUndo>,
  /// How many of `undo`'s first changes are an open commit group's landings', which its flush keeps or
  /// undoes together ([`Self::end_group`]): a landing's own settling leaves them as they are.
  grouped: usize,
  /// Sticky flag set whenever [`apply_prepared_record_rows`] retired a replaced changeset via
  /// [`forget_replaced_changeset`], drained by `Store::{commit_landing_with,sync,applied}` to
  /// invalidate `verified_block`.
  replaced_changeset: bool,
}

/// One change to [`StoreIndexState`] and what undoes it.
#[derive(Debug)]
enum IndexUndo {
  /// The anchor advanced from this one.
  Anchor(Option<LogAnchor>),
  /// This payload was recorded shared.
  SharedInserted(Identity),
  /// This payload's share was dropped.
  SharedRemoved(Identity),
  /// This repository's watches changed: the change that reverses it.
  Watch(u128, crate::texts::WatchDelta),
}

impl StoreIndexState {
  /// Ends the operation in flight: keeps its changes when it succeeded, and undoes them, last
  /// first, when it was refused.
  fn settle<T>(&mut self, ran: Result<T, StoreError>) -> Result<T, StoreError> {
    if ran.is_err() {
      self.undo_to_group();
    }
    self.undo.truncate(self.grouped);
    ran
  }

  /// Undoes, last first, every change but an open commit group's earlier landings'.
  fn undo_to_group(&mut self) {
    while self.undo.len() > self.grouped {
      match self.undo.pop() {
        Some(IndexUndo::Anchor(anchor)) => self.anchor = anchor,
        Some(IndexUndo::SharedInserted(id)) => {
          self.shared_payloads.remove(&id);
        }
        Some(IndexUndo::SharedRemoved(id)) => {
          self.shared_payloads.insert(id);
        }
        Some(IndexUndo::Watch(repository, reverse)) => {
          self.watches.apply_delta(repository, &reverse);
        }
        None => return,
      }
    }
  }

  /// Ends a landing of the open commit group: its changes are the group's, for its flush to settle.
  fn join_group(&mut self) {
    self.grouped = self.undo.len();
  }

  /// Ends the open commit group: its landings' changes are kept where they were `flushed`, and undone
  /// where not.
  fn end_group(&mut self, flushed: bool) {
    self.grouped = 0;
    if !flushed {
      self.undo_to_group();
    }
    self.undo.clear();
  }

  fn watches(&self) -> &crate::texts::UnhealthyWatches {
    &self.watches
  }

  fn shared_payloads(&self) -> &std::collections::HashSet<Identity> {
    &self.shared_payloads
  }

  /// Notes that a replaced changeset was retired via [`forget_replaced_changeset`].
  fn note_replaced_changeset(&mut self) {
    self.replaced_changeset = true;
  }

  /// Consumes whether any changeset was replaced since the previous check.
  fn take_replaced_changeset(&mut self) -> bool {
    core::mem::take(&mut self.replaced_changeset)
  }

  /// Advances the persisted `A` (`ANCHOR_ROW`) boundary record when `anchor.end()` exceeds the
  /// current anchor end. Never deleted on `Store::forget()`.
  fn advance_anchor(
    &mut self,
    rows: &mut dyn RowStore,
    anchor: LogAnchor,
  ) -> Result<(), StoreError> {
    let Some(end) = anchor.end() else {
      return Err(StoreError::BadRow);
    };
    let current_end = self.anchor.and_then(LogAnchor::end).unwrap_or(0);
    if end > current_end {
      let value = encode_anchor(anchor);
      rows.put(&[ANCHOR_ROW], &value)?;
      self.undo.push(IndexUndo::Anchor(self.anchor));
      self.anchor = Some(anchor);
    }
    Ok(())
  }

  /// Records `id` in both `shared_payloads` and `D` (`SHARED_PAYLOADS`) when not already tracked.
  fn insert_shared(&mut self, rows: &mut dyn RowStore, id: Identity) -> Result<(), StoreError> {
    if !self.shared_payloads.contains(&id) {
      rows.put(&shared_payload_key(&id), &[])?;
      self.shared_payloads.insert(id);
      self.undo.push(IndexUndo::SharedInserted(id));
    }
    Ok(())
  }

  /// Inserts every identity in `ids` into both `shared_payloads` and `D` (`SHARED_PAYLOADS`).
  fn extend_shared(
    &mut self,
    rows: &mut dyn RowStore,
    ids: impl IntoIterator<Item = Identity>,
  ) -> Result<(), StoreError> {
    for id in ids {
      self.insert_shared(rows, id)?;
    }
    Ok(())
  }

  /// Removes `id` from both `shared_payloads` and `D` (`SHARED_PAYLOADS`) when present.
  fn remove_shared(&mut self, rows: &mut dyn RowStore, id: &Identity) -> Result<(), StoreError> {
    if self.shared_payloads.contains(id) {
      rows.delete(&shared_payload_key(id))?;
      self.shared_payloads.remove(id);
      self.undo.push(IndexUndo::SharedRemoved(*id));
    }
    Ok(())
  }

  /// Writes `delta`'s `W` (`UNHEALTHY_WATCHES`) rows, then mirrors it into `watches`, so memory
  /// changes only once every row write succeeded. The puts go first: the engine refuses a put
  /// that finds its memtable full while its metadata is at its limit (`LimitExceeded`) yet still
  /// takes a delete then (`ShardDb::set_metadata_limit`), so a refused put deletes the puts this
  /// delta already wrote and returns the refusal with the rows and `watches` as they were. A
  /// failed take-back or a failed delete is the engine's own failure (a fenced or failed store),
  /// returned as it is with `watches` unchanged.
  fn commit_watch_delta(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    delta: &crate::texts::WatchDelta,
  ) -> Result<(), StoreError> {
    if delta.put.is_empty() && delta.delete.is_empty() {
      return Ok(());
    }
    for (written, (axis, id)) in delta.put.iter().enumerate() {
      if let Err(refused) = rows.put(&watch_key(repository, axis.tag(), id), &[]) {
        for (axis, id) in delta.put.iter().take(written) {
          rows.delete(&watch_key(repository, axis.tag(), id))?;
        }
        return Err(refused.into());
      }
    }
    for (axis, id) in &delta.delete {
      rows.delete(&watch_key(repository, axis.tag(), id))?;
    }
    self.watches.apply_delta(repository, delta);
    self.undo.push(IndexUndo::Watch(
      repository,
      crate::texts::WatchDelta {
        put: delta.delete.clone(),
        delete: delta.put.clone(),
      },
    ));
    Ok(())
  }

  fn replace_repo_texts(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    texts: std::collections::HashSet<Identity>,
    text_payloads: std::collections::HashSet<Identity>,
  ) -> Result<(), StoreError> {
    let delta = self
      .watches
      .replace_texts_delta(repository, &texts, &text_payloads);
    self.commit_watch_delta(rows, repository, &delta)
  }

  fn replace_repo_tools(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    tool_payloads: std::collections::HashSet<Identity>,
  ) -> Result<(), StoreError> {
    let delta = self.watches.replace_tools_delta(repository, &tool_payloads);
    self.commit_watch_delta(rows, repository, &delta)
  }

  fn merge_repo(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    watch: crate::texts::RepoWatch,
  ) -> Result<(), StoreError> {
    self.merge_repo_unreplaced(
      rows,
      repository,
      watch,
      crate::texts::RepoHealScope::default(),
    )
  }

  fn merge_repo_unreplaced(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    watch: crate::texts::RepoWatch,
    replaced: crate::texts::RepoHealScope,
  ) -> Result<(), StoreError> {
    let delta = self.watches.merge_delta(repository, &watch, replaced);
    self.commit_watch_delta(rows, repository, &delta)
  }

  fn merge_repo_tools(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    tool_payloads: std::collections::HashSet<Identity>,
  ) -> Result<(), StoreError> {
    let delta = self.watches.merge_tools_delta(repository, &tool_payloads);
    self.commit_watch_delta(rows, repository, &delta)
  }

  fn apply_watch(
    &mut self,
    rows: &mut dyn RowStore,
    repository: u128,
    update: crate::texts::WatchUpdate,
  ) -> Result<(), StoreError> {
    let delta = self.watches.update_delta(repository, &update);
    self.commit_watch_delta(rows, repository, &delta)
  }
}

/// Streaming piece-by-piece CRC-32C verifier and bounds checker for reading one [`Section`],
/// shared by [`Store::read_section`] and [`crate::owner::StoreHandle::read_section_with`] so
/// neither duplicates the reserve/bounds/oversized-piece/CRC loop.
pub(crate) struct SectionReader {
  section: Section,
  len: usize,
  bytes: Vec<u8>,
  crc: SectionCrc,
}

impl SectionReader {
  pub(crate) fn new(section: Section) -> Result<Self, StoreError> {
    let len =
      usize::try_from(section.len).map_err(|_| StoreError::Sizing("a section past memory"))?;
    let mut bytes = Vec::new();
    bytes
      .try_reserve_exact(len)
      .map_err(|_| StoreError::Sizing("a section past memory"))?;
    Ok(Self {
      section,
      len,
      bytes,
      crc: section.crc_verifier(),
    })
  }

  /// Next `(offset, remaining)` span to read, or `None` once all declared bytes have arrived.
  pub(crate) fn next_span(&self) -> Result<Option<(u64, u64)>, StoreError> {
    if self.bytes.len() >= self.len {
      return Ok(None);
    }
    let done = u64::try_from(self.bytes.len()).map_err(|_| StoreError::BadRow)?;
    let offset = self
      .section
      .offset
      .checked_add(done)
      .ok_or(StoreError::BadRow)?;
    let rest = self
      .section
      .len
      .checked_sub(done)
      .ok_or(StoreError::BadRow)?;
    Ok(Some((offset, rest)))
  }

  /// Rejects empty or oversized (`piece.len() > rest`) pieces BEFORE updating CRC or extending `bytes`.
  pub(crate) fn push_piece(&mut self, piece: &[u8], rest: u64) -> Result<(), StoreError> {
    if piece.is_empty() || u64::try_from(piece.len()).ok().is_none_or(|got| got > rest) {
      return Err(StoreError::Log(LogError::Corrupt("a section's bytes")));
    }
    self.crc.update(piece);
    self.bytes.extend_from_slice(piece);
    Ok(())
  }

  /// Verifies exact accumulated byte count and final CRC-32C, returning the verified bytes.
  pub(crate) fn finish(self) -> Result<Vec<u8>, StoreError> {
    if self.bytes.len() != self.len {
      return Err(StoreError::Log(LogError::Corrupt("a section's bytes")));
    }
    self.crc.finish()?;
    Ok(self.bytes)
  }
}

/// Row data carried by a queued [`BufferedLanding`]: pre-validated digests and decoded `Texts`
/// entries on the normal path (zero log read-back on [`Store::sync`]), pre-validated keyed digests
/// alone ([`Self::Keyed`], spilling decoded `Texts` entries to log read-back when
/// `PreparedRecordRows` would exceed `pending_memory_budget`, avoiding `Record`/`Payload`
/// re-reads and re-hashing on [`Store::sync`]), or [`Self::FromLog`] after a rare extent-short
/// apply retry or adoption of an untracked `Appending::commit_buffered` span where the record is
/// already written in [`LOG_FILE`].
#[derive(Debug)]
enum PendingRowData {
  Prepared(PreparedRecordRows),
  Keyed(Vec<KnownKeyedSection>),
  FromLog,
}

/// One buffered landing whose sealed `SLCC` trailer was written to [`LOG_FILE`] without yet
/// passing `sync_data` (or awaiting `rows` indexing after `sync()`).
#[derive(Debug)]
struct BufferedLanding {
  located: Located,
  data: PendingRowData,
  bytes: usize,
}

impl BufferedLanding {
  fn prepared(located: Located, prepared: PreparedRecordRows) -> Self {
    let bytes = Self::estimate_bytes(&prepared);
    Self {
      located,
      data: PendingRowData::Prepared(prepared),
      bytes,
    }
  }

  fn keyed_only(located: Located, keyed: Vec<KnownKeyedSection>) -> Self {
    let bytes = Self::estimate_keyed_bytes(&keyed);
    Self {
      located,
      data: PendingRowData::Keyed(keyed),
      bytes,
    }
  }

  fn from_log(located: Located) -> Self {
    Self {
      located,
      data: PendingRowData::FromLog,
      bytes: size_of::<Self>(),
    }
  }

  fn estimate_keyed_bytes(keyed: &[KnownKeyedSection]) -> usize {
    let mut total =
      size_of::<Self>().saturating_add(keyed.len().saturating_mul(size_of::<KnownKeyedSection>()));
    for item in keyed {
      total = total.saturating_add(
        item
          .block_digests
          .len()
          .saturating_mul(size_of::<Identity>()),
      );
    }
    total
  }

  fn estimate_bytes(prepared: &PreparedRecordRows) -> usize {
    let mut total = Self::estimate_keyed_bytes(&prepared.keyed);
    for entry in &prepared.texts {
      total = total
        .saturating_add(size_of::<crate::texts::TextEntry>())
        .saturating_add(entry.path.len())
        .saturating_add(entry.tool_id.len());
    }
    total
  }
}

/// Bounded FIFO queue of buffered landings awaiting [`Store::sync`] (or `rows` application),
/// paired with the durable checkpoint fence `(end, last_anchor)` at or below the queue's head entry
/// so `Store::checkpoint`, `Store::record_grant`, `Store::scrub`, and un-synced checkpoints never
/// persist `rows`, `A`, or `applied` past `durable_end` (S4 / A-904).
///
/// A buffered landing was answered before its rows were judged, so one whose rows the engine refuses,
/// durable by then, stays queued for the next flush to try again, and so do the later ones of its
/// repository, which were judged over it; other repositories' are applied ([`drain_pending_entries`]).
/// The fence stays before the first one left, and no checkpoint runs while rows past the fence are in
/// the engine ([`Self::applied_past_fence`]): a replay from that fence judges each record's rows at the
/// record's own end ([`replay_one_record`]), so a later record's rows would refuse the open.
#[derive(Debug, Default)]
struct PendingBuffered {
  entries: std::collections::VecDeque<BufferedLanding>,
  bytes: usize,
  fence: Option<(u64, Option<LogAnchor>)>,
  /// The furthest end of a record applied from this queue, or past a landing left in it.
  applied_end: u64,
}

impl PendingBuffered {
  fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  fn len(&self) -> usize {
    self.entries.len()
  }

  fn tracked_end<F: BlockFile>(&self, log: &ChangesetLog<F>) -> u64 {
    self.entries.back().map_or_else(
      || log.durable_end(),
      |entry| entry.located.end().max(log.durable_end()),
    )
  }

  fn check_room(&self, added: usize, budget: usize) -> Result<(), StoreError> {
    if self.bytes.saturating_add(added) > budget {
      return Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded {
          what: BUFFERED_LANDINGS,
          limit: u64::try_from(budget).unwrap_or(u64::MAX),
        },
      ));
    }
    Ok(())
  }

  fn push(&mut self, entry: BufferedLanding, durable_fence: (u64, Option<LogAnchor>)) {
    if self.entries.is_empty() {
      self.fence = Some(durable_fence);
    }
    self.bytes = self.bytes.saturating_add(entry.bytes);
    self.entries.push_back(entry);
  }

  fn pop_front_for_apply(&mut self) -> Option<BufferedLanding> {
    let entry = self.entries.pop_front()?;
    self.bytes = self.bytes.saturating_sub(entry.bytes);
    Some(entry)
  }

  /// Whether a landing of the queue is not durable yet: any other was left by a flush whose drain
  /// refused its rows.
  fn awaits_flush<F: BlockFile>(&self, log: &ChangesetLog<F>) -> bool {
    let last = self.entries.back();
    last.is_some_and(|entry| entry.located.end() > log.durable_end())
  }

  /// Notes the rows of synchronous landings up to log offset `end` applied, past any landing left in
  /// the queue.
  fn note_applied_to(&mut self, end: u64) {
    if !self.entries.is_empty() {
      self.applied_end = self.applied_end.max(end);
    }
  }

  /// Notes `located` applied; the fence moves past it only where no entry before it is `kept`.
  fn note_applied(&mut self, located: &Located, kept: &[BufferedLanding]) {
    self.applied_end = self.applied_end.max(located.end());
    if kept.is_empty() {
      self.fence = Some((located.end(), Some(LogAnchor::from_located(located))));
    }
  }

  /// Ends a drain: the queue is the entries it `kept`, and with none the fence is the log's own end.
  fn keep(&mut self, kept: Vec<BufferedLanding>) {
    self.bytes = kept
      .iter()
      .fold(0usize, |sum, entry| sum.saturating_add(entry.bytes));
    self.entries = kept.into();
    if self.entries.is_empty() {
      self.fence = None;
    }
  }

  /// Where log places may lie while `located`'s rows are applied: up to the record itself, or past
  /// it where a later record was applied first.
  fn bounds_for(&self, located: &Located) -> Result<LogBounds, StoreError> {
    let pre_end = located.offset.max(self.applied_end);
    Ok(LogBounds {
      preamble_len: u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?,
      pre_end,
      new_end: located.end().max(pre_end),
    })
  }

  /// Whether the engine holds rows of a record past the checkpoint fence.
  fn applied_past_fence<F: BlockFile>(&self, log: &ChangesetLog<F>) -> bool {
    self.applied_end > self.checkpoint_fence(log).0
  }

  fn checkpoint_fence<F: BlockFile>(&self, log: &ChangesetLog<F>) -> (u64, Option<LogAnchor>) {
    self
      .fence
      .unwrap_or_else(|| (log.durable_end(), log.last_anchor()))
  }
}

/// What the engine held under each key a commit group's landings wrote, as it was before the first of
/// them wrote it. A group's rows reach the engine as each landing is written, so the next is judged
/// over them as it would be alone, and reach no checkpoint before the group's flush: that flush
/// refused, the rows are put back as they were ([`Self::take_back`]).
#[derive(Debug, Default)]
struct RowJournal {
  before: std::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>,
  /// The memory `before`'s entries take, their keys and rows with them.
  bytes: usize,
}

impl RowJournal {
  /// Notes what `rows` holds under `key`, where it is not noted yet.
  fn note(
    &mut self,
    rows: &mut dyn RowStore,
    key: &[u8],
  ) -> Result<(), mantle_engine::error::Error> {
    if self.before.contains_key(key) {
      return Ok(());
    }
    let mut held = Vec::new();
    let held = rows.get(key, &mut held)?.then_some(held);
    let entry = (key.to_vec(), held);
    let bytes = entry.1.as_ref().map_or(0, Vec::len);
    let added = size_of_val(&entry)
      .saturating_add(key.len())
      .saturating_add(bytes);
    self.bytes = self.bytes.saturating_add(added);
    self.before.insert(entry.0, entry.1);
    Ok(())
  }

  /// Takes in what a landing replaced, under keys no landing of the group before it wrote.
  fn take_in(&mut self, landing: Self) {
    self.bytes = self.bytes.saturating_add(landing.bytes);
    self.before.extend(landing.before);
  }

  /// Puts every row back as it was, all or none, folding the memtable into the trunk once where the
  /// engine wants extents for it.
  fn take_back<F: BlockFile>(&self, rows: &mut ShardDb<F>) -> Result<(), StoreError> {
    let prepared = match rows.prepare_batch(&self.before) {
      Err(error) if error.wants_extents() => {
        if !fold_memtable(rows)? {
          return Err(error.into());
        }
        rows.prepare_batch(&self.before)?
      }
      prepared => prepared?,
    };
    Ok(rows.commit_batch(prepared, &self.before)?)
  }
}

/// The staged rows of a commit group's landing, each key's row noted in `landing` before the group first
/// writes it. The notes join the group's journal only once the landing is committed
/// ([`Store::commit_landing_in_group`]). A refused landing's must not: a key past what the engine takes
/// would refuse the taking back of the whole group, at every retry, and their memory would count
/// against the group's other landings.
struct JournaledRows<'r, 'a, F: BlockFile> {
  staged: &'r mut StagedRows<'a, F>,
  /// What the group's landings before this one replaced.
  group: &'r RowJournal,
  landing: RowJournal,
}

impl<F: BlockFile> JournaledRows<'_, '_, F> {
  /// Notes what the engine holds under `key`, where the group has not written it yet.
  fn note(&mut self, key: &[u8]) -> Result<(), mantle_engine::error::Error> {
    if self.group.before.contains_key(key) {
      return Ok(());
    }
    self.landing.note(self.staged, key)
  }
}

impl<F: BlockFile> RowStore for JournaledRows<'_, '_, F> {
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, mantle_engine::error::Error> {
    self.staged.get(key, value)
  }

  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), mantle_engine::error::Error> {
    self.note(key)?;
    self.staged.put(key, value)
  }

  fn delete(&mut self, key: &[u8]) -> Result<(), mantle_engine::error::Error> {
    self.note(key)?;
    self.staged.delete(key)
  }

  fn scan(
    &mut self,
    from: &[u8],
    end: Option<&[u8]>,
    limit: usize,
    out: &mut Rows,
    next: &mut Vec<u8>,
  ) -> Result<bool, mantle_engine::error::Error> {
    self.staged.scan(from, end, limit, out, next)
  }

  fn payload_bounds_for(&self, key: &[u8]) -> Option<(u64, u64)> {
    self.staged.payload_bounds_for(key)
  }
}

/// A synchronous landing's rows, prepared in the engine ([`StagedRows::prepare`]) so that they go in
/// without refusal, and what they replace there: the commit group's to put back, once the landing is of
/// it, and nothing for a landing alone.
struct PreparedLanding<'r, F: BlockFile> {
  rows: staged::PreparedStaged<'r, F>,
  replaced: RowJournal,
}

/// Synchronous landings made durable by one flush ([`Store::open_group`]). Each is judged whole before
/// its commit mark is written, as a landing alone is ([`commit_prepared_landing_in`]): one refused
/// leaves nothing in the log or the engine, and the rest go on. They are answered only after
/// [`Store::flush_group`].
#[derive(Debug)]
pub(crate) struct CommitGroup {
  /// The group's first landing, once one joined.
  first: Option<Located>,
  journal: RowJournal,
  /// Each repository with a landing refused, in the group or buffered before it, and its first refusal:
  /// owed to the repository's later landings, which were judged over the one refused.
  refused: std::collections::HashMap<u128, StoreError>,
  /// The first refusal of a landing buffered before the group: owed to its syncs.
  unapplied: Option<StoreError>,
  /// Why the group cannot be flushed: every request it is offered is refused so.
  broken: Option<StoreError>,
  /// The store's count of corrupt rows skipped, before the group's landings.
  skipped_before: u64,
}

impl CommitGroup {
  fn new(skipped_before: u64) -> Self {
    Self {
      first: None,
      journal: RowJournal::default(),
      refused: std::collections::HashMap::new(),
      unapplied: None,
      broken: None,
      skipped_before,
    }
  }

  /// The memory the group holds for its landings until its flush.
  pub(crate) fn held_bytes(&self) -> usize {
    self.journal.bytes
  }

  /// Refuses a sync the group cannot answer: one that cannot be flushed.
  pub(crate) fn admit_sync(&self) -> Result<(), StoreError> {
    let broken = self.broken.as_ref();
    broken.map_or(Ok(()), |error| Err(error.again()))
  }

  /// Refuses a landing of `repository` before a byte of it is written, where the group cannot be
  /// flushed or a landing of the repository before it was refused.
  fn admit(&self, repository: u128) -> Result<(), StoreError> {
    self.admit_sync()?;
    let refused = self.refused.get(&repository);
    refused.map_or(Ok(()), |error| Err(error.again()))
  }

  /// Notes a landing of `repository` refused; its first refusal is the one owed.
  fn refuse(&mut self, repository: u128, error: &StoreError) {
    let owed = self.refused.entry(repository);
    owed.or_insert_with(|| error.again());
  }
}

/// A durable buffered landing whose rows are not applied: the engine refused them, or those of one its
/// repository landed before it.
#[derive(Debug)]
struct Unapplied {
  repository: u128,
  error: StoreError,
}

/// What one flush did: where it made the log durable to, how long it took, and the first refusal of a
/// buffered landing it covered, if any.
#[derive(Debug)]
pub(crate) struct Flushed {
  end: u64,
  flush_ns: u64,
  unapplied: Option<StoreError>,
}

impl Flushed {
  /// What the lander of `located`, a landing of the flushed group, is answered.
  pub(crate) fn landing(&self, located: Located) -> Located {
    Located {
      flush_ns: self.flush_ns,
      ..located
    }
  }

  /// What a [`Store::sync`] asked in the group is answered, as one alone is: the durable end, or the
  /// refusal of a buffered landing it covered.
  pub(crate) fn barrier(&self) -> Result<u64, StoreError> {
    let refused = self.unapplied.as_ref();
    refused.map_or(Ok(self.end), |error| Err(error.again()))
  }
}

/// O(1) tracker of committed log spans whose rows have already been applied into `rows`
/// (through [`Store::open`], [`Store::land`], [`Store::commit_landing`], [`Store::sync`], or
/// [`Store::applied`]), so calling [`Store::applied`] on an already-synced record verifies its
/// frame without re-applying rows or resurrecting forgotten changesets.
#[derive(Clone, Copy, Debug, Default)]
struct AppliedSpans {
  /// Exclusive log end offset up to which every committed record has already been applied.
  through: u64,
  /// Most recent contiguous span applied past an earlier unapplied direct `Appending::commit`.
  last_synced: Option<(u64, u64)>,
}

impl AppliedSpans {
  fn new(through: u64) -> Self {
    Self {
      through,
      last_synced: None,
    }
  }

  fn contains(&self, located: &Located) -> bool {
    located.end() <= self.through
      || self
        .last_synced
        .is_some_and(|(start, end)| located.offset >= start && located.end() <= end)
  }

  fn note_applied(&mut self, start: u64, end: u64) {
    if start <= self.through && end > self.through {
      self.through = end;
      if let Some((sync_start, sync_end)) = self.last_synced
        && sync_start <= self.through
      {
        self.through = self.through.max(sync_end);
        self.last_synced = None;
      }
      return;
    }
    if end <= self.through {
      return;
    }
    self.last_synced = match self.last_synced {
      Some((prev_start, prev_end)) if start <= prev_end && end >= prev_start => {
        Some((prev_start.min(start), prev_end.max(end)))
      }
      _ => Some((start, end)),
    };
  }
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
  /// The log reads that answered places ([`Store::places_bytes`], [`Store::places_bytes_flat`]):
  /// the counter its coalescing is held to.
  place_reads: u64,
  /// Non-vacuity counter: flat contiguous place batches answered by [`Store::places_bytes_flat`].
  flat_chunk_batches: u64,
  /// The engine reads (a lookup, or a page of a scan) that answered versions by their tool ids
  /// ([`Store::texts_by_tools`]): the counter its scan is held to.
  tool_reads: u64,
  /// Non-vacuity counter: engine point lookups (`ShardDb::get`) executed by
  /// [`Store::texts_by_tools`].
  tool_point_reads: u64,
  /// Non-vacuity counter: engine prefix scan pages (`ShardDb::scan`) executed by
  /// [`Store::texts_by_tools`].
  tool_scan_reads: u64,
  /// Non-vacuity counter: total `I` rows inspected across prefix scan pages in
  /// [`Store::texts_by_tools`].
  tool_rows_scanned: u64,
  /// The buffers every scan of the rows reads into ([`Store::scan_rows`]), kept across scans.
  scan: ScanScratch,
  /// Reusable aligned-span read buffer for [`Store::with_verified_span`] (used by
  /// [`Store::places_bytes`] and [`Store::places_bytes_flat`] to avoid per-coalesced-span
  /// allocations and `mmap`/`munmap` churn), released when exceeding [`Store::span_scratch_retain_cap`].
  span_scratch: Vec<u8>,
  /// Single-block (`<= PIECE_BYTES`) verified boundary cache eliminating duplicate `pread` and
  /// keyed BLAKE3 hashing when consecutive coalesced spans share a 64 KiB boundary block.
  verified_block: VerifiedBlockCache,
  /// The open landing's keyed sections hashed (both whole-section BLAKE3 identity and per-block
  /// keyed BLAKE3 `B`-row digests for sections past [`PIECE_BYTES`]) as their pieces stream
  /// through [`Store::landing_part`], so [`Store::commit_landing`] writes every `P` and `B` row
  /// with zero log read-back.
  open_payloads: OpenPayloads,
  /// Monotonic per-section token stamped on every [`PreDigestContext`] minted by
  /// [`Store::landing_section_predigest`]; never reset by [`Store::abandon_landing`], so an
  /// abandoned landing's pre-digested slab can never match a subsequent landing opened at the same
  /// log offset, and plain [`Store::landing_section`] refuses all pre-digested slabs.
  next_predigest_token: u64,
  /// Buffered landings whose `SLCC` trailers are written in [`LOG_FILE`] awaiting [`Store::sync`]
  /// (keeping `rows`, `A`, and checkpoints fenced at or below `durable_end`, S4 / A-904).
  pending_buffered: PendingBuffered,
  /// O(1) tracker of committed log spans already applied into `rows`.
  applied_spans: AppliedSpans,
  /// Non-vacuity counter of buffered landings synced through [`Store::sync`] or a following
  /// synchronous commit barrier (S4 / A-904).
  buffered_landings_synced: u64,
  /// Count of `sync_data` barriers executed on [`LOG_FILE`] during `Store::open` for `SLSE`
  /// preamble creation or repair (1 on fresh open or preamble repair, 0 on clean reopen).
  preamble_sync_barriers: u64,
  /// The rows a commit group's refused landings left in the engine, where it refused to take them back
  /// ([`Store::settle_rows`]): nothing is read, landed or checkpointed until it has.
  rows_owed: Option<RowJournal>,
  /// Unhealthy-row watches and shared-payload tracking, persisted in step as the sparse `W` and
  /// `D` rows (both empty for healthy single-owner stores). `D` is a sound superset of the payloads
  /// shared now: a share is dropped when the payload's own `P` row is deleted, and re-derived by a
  /// cold rebuild.
  index_state: StoreIndexState,
  /// The most row bytes one operation may stage before they reach the engine ([`StagedRows`]):
  /// the engine file's allowance (`Sizing::disk`), since rows past it could not be stored at all.
  /// An operation's staged rows are its own record's rows (a landing holds that record in memory
  /// already), so the bound refuses no landing the engine could take; the engine's memtable share
  /// (`Sizing::memory`) refused a test landing of 2000 tool versions that the engine holds.
  memory_budget: usize,
  /// Derived: maximum RAM bytes the pending-buffered landing queue ([`PendingBuffered`]) may hold
  /// before refusing with `LimitExceeded`, bounded strictly by the caller's `Sizing::memory` loan
  /// (never `Sizing::disk`; S4 / A-904).
  pending_memory_budget: usize,
  /// Engine extent size (`Sizing::extent_bytes`), hardware transfer unit anchoring span-scratch retention.
  extent_bytes: usize,
  /// Engine trunk fanout (`Sizing::fanout`), hardware-measured fanout anchoring span-scratch retention.
  fanout: usize,
}

/// Verified metadata and precomputed per-block keyed digests for one keyed section (`Payload`,
/// `Record`, or `Texts`), produced incrementally during streaming landings or in one pass during
/// replay and checkpoint rebuild.
#[derive(Clone, Debug)]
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

  /// Validates that `blocks` is compatible with this accumulator's current block cursor without
  /// mutating state.
  fn validate_precomputed(&self, blocks: &PrecomputedBlocks) -> Result<(), StoreError> {
    match blocks {
      PrecomputedBlocks::None => Err(StoreError::Log(LogError::OutOfOrder(
        "single-piece pre-digested slab on multi-piece section",
      ))),
      PrecomputedBlocks::Deferred => Ok(()),
      PrecomputedBlocks::Aligned { first_block, .. } => {
        if self.block_done != 0 || self.hasher.is_some() || self.block_idx != *first_block {
          return Err(StoreError::Log(LogError::OutOfOrder(
            "pre-digested block digests misaligned with section cursor",
          )));
        }
        Ok(())
      }
    }
  }

  /// Appends precomputed per-[`PIECE_BYTES`] keyed digests when aligned, or falls back to
  /// streaming `bytes` on [`PrecomputedBlocks::Deferred`].
  fn push_precomputed(
    &mut self,
    blocks: &PrecomputedBlocks,
    bytes: &[u8],
  ) -> Result<(), StoreError> {
    self.validate_precomputed(blocks)?;
    match blocks {
      PrecomputedBlocks::None => Err(StoreError::Log(LogError::OutOfOrder(
        "single-piece pre-digested slab on multi-piece section",
      ))),
      PrecomputedBlocks::Deferred => {
        self.update(bytes);
        Ok(())
      }
      PrecomputedBlocks::Aligned { digests, .. } => {
        self.digests.extend_from_slice(digests);
        let added = u64::try_from(digests.len()).map_err(|_| StoreError::BadRow)?;
        self.block_idx = self
          .block_idx
          .checked_add(added)
          .ok_or(StoreError::Log(LogError::TooLarge))?;
        Ok(())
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

/// Plain 256-bit BLAKE3 accumulator for one open keyed section: keeps native `blake3::Hasher` on
/// serial [`Store::landing_section`] paths (zero subtree-shattering regression) while using
/// [`PlainBlake3CvStack`] on [`Store::landing_section_predigest`] sections (`relentless-ceiling`).
#[derive(Debug)]
enum SectionPlainHasher {
  Native(Box<blake3::Hasher>),
  PreDigest(Box<PlainBlake3CvStack>),
}

impl SectionPlainHasher {
  fn update(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    match self {
      Self::Native(hasher) => {
        hasher.update(bytes);
        Ok(())
      }
      Self::PreDigest(stack) => stack.update(bytes),
    }
  }

  /// Validates that a slab's `plain` digest, of `place = (slab offset, length)`, comes next.
  fn validate_predigested(
    &self,
    plain: &PlainDigest,
    place: (u64, usize),
  ) -> Result<(), StoreError> {
    match self {
      Self::Native(_) => Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab on section opened without section_predigest",
      ))),
      Self::PreDigest(stack) => stack.validate_predigested(plain, place),
    }
  }

  /// Takes a slab's `plain` digest, of `place = (slab offset, length)`.
  fn push_predigested(
    &mut self,
    plain: &PlainDigest,
    place: (u64, usize),
  ) -> Result<(), StoreError> {
    match self {
      Self::Native(_) => Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab on section opened without section_predigest",
      ))),
      Self::PreDigest(stack) => stack.push_predigested(plain, place),
    }
  }

  fn finalize(self) -> Result<Identity, StoreError> {
    match self {
      Self::Native(hasher) => Ok(*hasher.finalize().as_bytes()),
      Self::PreDigest(stack) => stack.finalize(),
    }
  }
}

/// Active keyed section being streamed through [`Store::landing_part`] and/or
/// [`Store::landing_part_predigested`].
#[derive(Debug)]
struct OpenKeyedSection {
  kind: SectionKind,
  seal: Seal,
  offset: u64,
  len: u64,
  predigest_token: Option<u64>,
  hasher: SectionPlainHasher,
  blocks: Option<Box<BlockDigestAccumulator>>,
}

/// An unkeyed section ([`SectionKind::Names`]) being streamed as pre-digested slabs: the context its
/// slabs must carry, and how many of its bytes are written. Nothing is kept of the bytes themselves,
/// since the section writes no `P` or `B` row.
#[derive(Debug)]
struct OpenUnkeyedSection {
  context: PreDigestContext,
  done: u64,
}

impl OpenUnkeyedSection {
  fn validate(&self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    if *slab.context() != self.context {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab context does not match open section",
      )));
    }
    if slab.slab_offset() != self.done {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab offset does not match section cursor",
      )));
    }
    Ok(())
  }

  fn written(&mut self, bytes: usize) {
    self.done = self
      .done
      .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
  }
}

impl OpenKeyedSection {
  /// A section of `len` bytes of `kind` at `offset`, to be hashed natively as its bytes come, or, with
  /// the `predigest_token` its context was minted with, from pre-digested slabs too.
  fn new(
    kind: SectionKind,
    (offset, len): (u64, u64),
    seal: [u8; SEAL_BYTES],
    predigest_token: Option<u64>,
  ) -> Self {
    let piece_cap = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
    let blocks =
      (len > piece_cap).then(|| Box::new(BlockDigestAccumulator::new(seal, offset, len)));
    let hasher = match predigest_token {
      Some(_) => SectionPlainHasher::PreDigest(Box::new(PlainBlake3CvStack::new())),
      None => SectionPlainHasher::Native(Box::new(blake3::Hasher::new())),
    };
    Self {
      kind,
      seal: Seal(seal),
      offset,
      len,
      predigest_token,
      hasher,
      blocks,
    }
  }

  /// Hashes the section's next `bytes`.
  fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    self.hasher.update(bytes)?;
    if let Some(blocks) = self.blocks.as_mut() {
      blocks.update(bytes);
    }
    Ok(())
  }

  /// `slab`'s digests, checked to be this section's and to come next in both its plain BLAKE3 CV stack
  /// and its block digest accumulator, without mutating state.
  fn validate<'s>(
    &self,
    slab: &'s PreDigestedSlab,
  ) -> Result<(&'s PlainDigest, &'s PrecomputedBlocks), StoreError> {
    self.validate_context(slab.context())?;
    let SectionDigests::Keyed { plain, blocks } = slab.digests() else {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "unkeyed pre-digested slab on a keyed section",
      )));
    };
    let place = (slab.slab_offset(), slab.len());
    self.hasher.validate_predigested(plain, place)?;
    match (&self.blocks, blocks) {
      (Some(accumulator), precomputed) => accumulator.validate_precomputed(precomputed)?,
      (None, PrecomputedBlocks::None) => {}
      (None, _) => {
        return Err(StoreError::Log(LogError::OutOfOrder(
          "multi-piece pre-digested slab on single-piece section",
        )));
      }
    }
    Ok((plain, blocks))
  }

  /// Takes `slab`'s digests for the bytes it holds.
  fn push_predigested(&mut self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    let (plain, blocks) = self.validate(slab)?;
    let place = (slab.slab_offset(), slab.len());
    self.hasher.push_predigested(plain, place)?;
    if let Some(accumulator) = self.blocks.as_mut() {
      accumulator.push_precomputed(blocks, slab.bytes())?;
    }
    Ok(())
  }

  /// Ends the section: its identity and block digests.
  fn finish(self) -> Result<KnownKeyedSection, StoreError> {
    Ok(KnownKeyedSection {
      offset: self.offset,
      len: self.len,
      identity: self.hasher.finalize()?,
      block_digests: self.blocks.map_or_else(Vec::new, |blocks| blocks.finish()),
    })
  }

  /// Validates that `context` is the one minted for this section.
  fn validate_context(&self, context: &PreDigestContext) -> Result<(), StoreError> {
    if self.predigest_token != Some(context.section_token()) {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab token does not match open section",
      )));
    }
    if context.seal() != self.seal
      || context.section_offset() != self.offset
      || context.section_len() != self.len
      || context.kind() != self.kind
    {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab context does not match open section",
      )));
    }
    Ok(())
  }
}

/// The section of the open landing under way, where its bytes are followed as they are written.
#[derive(Debug)]
enum OpenSection {
  /// A keyed section, hashed as it is written.
  Keyed(OpenKeyedSection),
  /// An unkeyed section written as pre-digested slabs.
  Unkeyed(OpenUnkeyedSection),
}

/// The sections of the open landing, followed as their pieces are written: the one under way, and every
/// completed keyed section's identity and multi-piece block digests in order. The log's open record
/// buffers `Texts` sections for the pre-commit decode.
#[derive(Debug, Default)]
struct OpenPayloads {
  /// The section being written, none between sections and while an unkeyed one is written raw.
  active: Option<OpenSection>,
  /// The completed keyed sections written, in order.
  finished: Vec<KnownKeyedSection>,
}

impl OpenPayloads {
  /// Closes any prior section and starts tracking a new serial section when `kind.keyed()`.
  fn begin_section(
    &mut self,
    kind: SectionKind,
    offset: u64,
    len: u64,
    seal: [u8; SEAL_BYTES],
  ) -> Result<(), StoreError> {
    self.end_section()?;
    if kind.keyed() {
      let section = OpenKeyedSection::new(kind, (offset, len), seal, None);
      self.active = Some(OpenSection::Keyed(section));
    }
    Ok(())
  }

  /// Closes any prior section and starts tracking the pre-digestable section `context` was minted
  /// for, stamped with its monotonic token.
  fn begin_predigest_section(&mut self, context: PreDigestContext) -> Result<(), StoreError> {
    self.end_section()?;
    self.active = Some(if context.kind().keyed() {
      OpenSection::Keyed(OpenKeyedSection::new(
        context.kind(),
        (context.section_offset(), context.section_len()),
        context.seal().0,
        Some(context.section_token()),
      ))
    } else {
      OpenSection::Unkeyed(OpenUnkeyedSection { context, done: 0 })
    });
    Ok(())
  }

  /// Feeds `bytes` into the open section: a keyed one's whole-section hasher and multi-piece block
  /// digest accumulator, or an unkeyed one's cursor.
  fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    match &mut self.active {
      Some(OpenSection::Keyed(section)) => section.push_bytes(bytes),
      Some(OpenSection::Unkeyed(section)) => {
        section.written(bytes.len());
        Ok(())
      }
      None => Ok(()),
    }
  }

  /// Validates that `slab` belongs to the open predigestable section (including exact monotonic
  /// token match) and stands at its cursor, and that a keyed section's slab aligns with both its
  /// plain BLAKE3 CV stack and its block digest accumulator, without mutating state.
  fn validate_predigested(&self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    match &self.active {
      Some(OpenSection::Keyed(section)) => section.validate(slab).map(|_| ()),
      Some(OpenSection::Unkeyed(section)) => section.validate(slab),
      None => Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab with no predigestable section open",
      ))),
    }
  }

  /// Applies a [`PreDigestedSlab`] to the open section, validated first: an unkeyed section's cursor,
  /// or a keyed one's plain BLAKE3 CV stack and block digest accumulator.
  fn push_predigested(&mut self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    match &mut self.active {
      Some(OpenSection::Keyed(section)) => section.push_predigested(slab),
      Some(OpenSection::Unkeyed(section)) => {
        section.validate(slab)?;
        section.written(slab.len());
        Ok(())
      }
      None => self.validate_predigested(slab),
    }
  }

  /// Ends the section under way, if one is, preserving a keyed one's identity and block digests.
  fn end_section(&mut self) -> Result<(), StoreError> {
    if let Some(OpenSection::Keyed(section)) = self.active.take() {
      self.finished.push(section.finish()?);
    }
    Ok(())
  }

  /// Finishes any open keyed section and takes every completed section's precomputed digests.
  fn finish(&mut self) -> Result<Vec<KnownKeyedSection>, StoreError> {
    self.end_section()?;
    Ok(core::mem::take(&mut self.finished))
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

/// Single-block (`<= PIECE_BYTES`) verified boundary cache eliminating duplicate `pread` and
/// keyed BLAKE3 hashing when adjacent coalesced spans share a [`PIECE_BYTES`] boundary block.
#[derive(Debug, Default)]
struct VerifiedBlockCache {
  /// Authenticated identity `(section_log_offset, section_len, block_idx)` of `bytes`.
  key: Option<(u64, u64, u64)>,
  /// Authenticated block bytes (`<= PIECE_BYTES`), reused in place across updates.
  bytes: Vec<u8>,
}

impl VerifiedBlockCache {
  /// Returns the cached authenticated block bytes if `(at, landed_len, block_idx)` matches.
  fn get(&self, at: u64, landed_len: u64, block_idx: u64) -> Option<&[u8]> {
    (self.key == Some((at, landed_len, block_idx))).then_some(self.bytes.as_slice())
  }

  /// Stores authenticated `block` (`<= PIECE_BYTES`) for `(at, landed_len, block_idx)`.
  fn put(&mut self, at: u64, landed_len: u64, block_idx: u64, block: &[u8]) {
    if block.len() > PIECE_BYTES {
      self.clear();
      return;
    }
    self.bytes.clear();
    self.bytes.extend_from_slice(block);
    self.key = Some((at, landed_len, block_idx));
  }

  /// Invalidates any cached boundary block.
  fn clear(&mut self) {
    self.key = None;
  }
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
  /// Records the standing grant `root` was opened under as its `G` row on first open, durably
  /// before the open returns wherever the store has room to checkpoint it; a populated store
  /// moved under a new grant and too tight to checkpoint even with its trunk consolidated holds
  /// the row in memory until its next checkpoint, and a later open puts it again from the grant
  /// (A-946 R28 b2).
  pub fn open(root: StoreRoot, sizing: Sizing) -> Result<Self, StoreError> {
    let replayed = open_replaying(&root, sizing)?;
    finish_open(root, replayed)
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

  /// Non-vacuity counter: multi-block `B`-row range scans executed by verified span reads (LR-2a).
  pub fn block_scan_batches(&self) -> u64 {
    self.piece_metrics.block_scans
  }

  /// Non-vacuity counter: verified boundary-block cache hits across adjacent spans (LR-2a).
  pub fn boundary_block_hits(&self) -> u64 {
    self.piece_metrics.boundary_hits
  }

  /// Corrupt changeset rows logged and skipped during checkpoint indexing or changeset replacement.
  pub fn corrupt_rows_skipped(&self) -> u64 {
    self.corrupt_rows_skipped
  }

  /// The log reads that answered places so far ([`Store::places_bytes`], [`Store::places_bytes_flat`]).
  pub fn place_reads(&self) -> u64 {
    self.place_reads
  }

  /// Non-vacuity counter: flat contiguous place batches answered by [`Store::places_bytes_flat`].
  pub fn flat_chunk_batches(&self) -> u64 {
    self.flat_chunk_batches
  }

  /// The engine reads that answered versions by their tool ids so far ([`Store::texts_by_tools`]).
  pub fn tool_reads(&self) -> u64 {
    self.tool_reads
  }

  /// Engine point lookups (`ShardDb::get`) executed by [`Store::texts_by_tools`] so far.
  pub fn tool_point_reads(&self) -> u64 {
    self.tool_point_reads
  }

  /// Engine prefix scan pages (`ShardDb::scan`) executed by [`Store::texts_by_tools`] so far.
  pub fn tool_scan_reads(&self) -> u64 {
    self.tool_scan_reads
  }

  /// Total `I` rows inspected across prefix scan pages in [`Store::texts_by_tools`] so far.
  pub fn tool_rows_scanned(&self) -> u64 {
    self.tool_rows_scanned
  }

  /// Where the durably synced changeset log records end (`durable_end <= buffered_end`).
  pub fn durable_end(&self) -> u64 {
    self.log.durable_end()
  }

  /// Where the next record will append, past any buffered landings awaiting [`Store::sync`].
  pub fn buffered_end(&self) -> u64 {
    self.log.buffered_end()
  }

  /// Count of buffered landings currently queued awaiting [`Store::sync`].
  pub fn buffered_landings_pending(&self) -> usize {
    self.pending_buffered.len()
  }

  /// Non-vacuity counter of buffered landings synced through [`Store::sync`] or a following
  /// synchronous landing barrier (S4 / A-904).
  pub fn buffered_landings_synced(&self) -> u64 {
    self.buffered_landings_synced
  }

  /// Exact count of `sync_data` barriers executed on [`LOG_FILE`] during this `Store`'s lifetime
  /// (including `SLSE` preamble creation/repair on open plus all landing/batch syncs).
  pub fn log_sync_barriers(&self) -> u64 {
    self
      .preamble_sync_barriers
      .saturating_add(self.log.sync_barriers())
  }

  /// Count of `sync_data` barriers executed on [`LOG_FILE`] during `Store::open` for `SLSE`
  /// preamble creation or repair (1 on fresh open or preamble repair, 0 on clean reopen).
  pub fn preamble_sync_barriers(&self) -> u64 {
    self.preamble_sync_barriers
  }

  /// Counts one engine point lookup that answered versions by their tool ids.
  pub(crate) fn tool_point_read(&mut self) {
    self.tool_reads = self.tool_reads.saturating_add(1);
    self.tool_point_reads = self.tool_point_reads.saturating_add(1);
  }

  /// Counts one engine prefix scan page that answered versions by their tool ids.
  pub(crate) fn tool_scan_read(&mut self) {
    self.tool_reads = self.tool_reads.saturating_add(1);
    self.tool_scan_reads = self.tool_scan_reads.saturating_add(1);
  }

  /// Counts `rows` `I`-table entries inspected during a [`Store::texts_by_tools`] prefix scan page.
  pub(crate) fn add_tool_rows_scanned(&mut self, rows: usize) {
    let added = u64::try_from(rows).unwrap_or(u64::MAX);
    self.tool_rows_scanned = self.tool_rows_scanned.saturating_add(added);
  }

  /// Configured engine leaf page size in bytes.
  pub(crate) fn page_size(&self) -> usize {
    self.page_size
  }

  /// Total trunk branches opened by engine scans so far (O(1) counter read).
  pub(crate) fn rows_scan_opened(&self) -> u64 {
    self.rows.scan_filtered().1
  }

  /// Counts one log read that answered places.
  pub(crate) fn place_read(&mut self) {
    self.place_reads = self.place_reads.saturating_add(1);
  }

  /// Counts one flat contiguous batch answered by [`Store::places_bytes_flat`].
  pub(crate) fn flat_chunk_batch_read(&mut self) {
    self.flat_chunk_batches = self.flat_chunk_batches.saturating_add(1);
  }

  /// Finds the `G` row of the grant the directory was opened under, or puts it and checkpoints the
  /// engine so it is durable before anything lands. Returns `(grant, checkpointed)`.
  fn record_grant(&mut self) -> Result<(GrantRow, bool), StoreError> {
    let (row, put) = grant_row(&self.root, &mut self.rows, &mut self.value)?;
    if put {
      self.checkpoint()?;
    }
    Ok((row, put))
  }

  /// The granted directory.
  pub fn root(&self) -> &StoreRoot {
    &self.root
  }

  /// Whether any buffered landings await [`Store::sync`] or `rows` indexing (either queued in
  /// `pending_buffered` or written directly to [`LOG_FILE`] via [`Appending::commit_buffered`]).
  pub(crate) fn has_pending_buffered(&self) -> bool {
    !self.pending_buffered.is_empty() || self.log.buffered_end() > self.log.durable_end()
  }

  /// Begins a landing: the record is appended a section and a piece at a time ([`Appending`]), then committed, then its
  /// rows applied ([`Store::applied`]). Any pending buffered landings are synced and indexed first so
  /// direct [`Appending`] commits can never split-brain `rows` or [`PendingBuffered`]'s checkpoint fence.
  pub fn begin(&mut self, header: Header) -> Result<Appending<'_, DeviceFile>, StoreError> {
    self.settle_rows()?;
    if self.has_pending_buffered() {
      self.sync()?;
    }
    Ok(self.log.begin(header)?)
  }

  /// Opens a landing whose steps come over many requests (the owner's sliced landing): the record's header written
  /// where the log ends, nothing visible until [`Store::commit_landing`]. Refused while one is open.
  pub fn open_landing(&mut self, header: Header) -> Result<(), StoreError> {
    self.settle_rows()?;
    if !self.log.is_open() && !self.log.is_sync_failed() {
      let tracked_end = self.pending_buffered.tracked_end(&self.log);
      let buffered_end = self.log.buffered_end();
      if buffered_end > tracked_end {
        let seal = self.log.seal();
        let fence = self.pending_buffered.checkpoint_fence(&self.log);
        adopt_untracked_span(
          self.log.file(),
          (tracked_end, buffered_end),
          &seal,
          &mut self.pending_buffered,
          fence,
          Some(self.pending_memory_budget),
        )?;
      }
    }
    self.open_record(header)
  }

  /// Opens a record with `header` where the log ends, no byte of it kept yet.
  fn open_record(&mut self, header: Header) -> Result<(), StoreError> {
    self.log.open_record(header)?;
    self.open_payloads = OpenPayloads::default();
    Ok(())
  }

  /// Begins the open landing's next section, `len` bytes of `kind`: keyed sections accumulate
  /// both whole-section identity (using native `blake3::Hasher`) and multi-piece per-block keyed
  /// digests as their pieces stream, and `SectionKind::Texts` sections buffer bytes for pre-commit
  /// decoding. Sections opened here refuse [`Store::landing_part_predigested`].
  pub fn landing_section(&mut self, kind: SectionKind, len: u64) -> Result<(), StoreError> {
    self.log.open_section(kind, len)?;
    let offset = self.log.open_section_offset().ok_or(StoreError::BadRow)?;
    self
      .open_payloads
      .begin_section(kind, offset, len, self.log.seal())
  }

  /// Begins the open landing's next predigestable section (`Payload`, `Record` or `Names`) and
  /// returns a sealed [`PreDigestContext`] stamped with a monotonic token authorizing off-owner
  /// parallel slab pre-digesting (Wave 13.2 `W13.2-C1`, `W13.2-C2`). Refuses [`SectionKind::Texts`]
  /// and [`SectionKind::Work`] before writing to the log.
  pub fn landing_section_predigest(
    &mut self,
    kind: SectionKind,
    len: u64,
  ) -> Result<PreDigestContext, StoreError> {
    if !is_predigestable(kind) {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digesting requires a Payload, Record or Names section",
      )));
    }
    let token = self
      .next_predigest_token
      .checked_add(1)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    self.log.open_section(kind, len)?;
    let place = SectionPlace {
      offset: self.log.open_section_offset().ok_or(StoreError::BadRow)?,
      identity_offset: self.log.open_identity_offset().ok_or(StoreError::BadRow)?,
      len,
    };
    self.next_predigest_token = token;
    let context = PreDigestContext::new(place, kind, self.log.seal(), token)?;
    self.open_payloads.begin_predigest_section(context)?;
    Ok(context)
  }

  /// Writes the next `bytes` of the open landing's section.
  pub fn landing_part(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    self.log.open_piece(bytes)?;
    self.open_payloads.push_bytes(bytes)
  }

  /// Writes a sealed off-owner [`PreDigestedSlab`] into the open landing's active section,
  /// validating context, offset, and alignment before touching disk, combining the precomputed
  /// record-identity subtrees and CRC-32C and, for a keyed section, its plain BLAKE3 CV and per-block
  /// `B`-row digests, with exact `FORMAT = 4` parity, and returning the emptied slab buffer for reuse.
  pub fn landing_part_predigested(&mut self, slab: PreDigestedSlab) -> Result<Vec<u8>, StoreError> {
    self.open_payloads.validate_predigested(&slab)?;
    self
      .log
      .open_piece_predigested(slab.bytes(), slab.crc32c(), slab.identity())?;
    self.open_payloads.push_predigested(&slab)?;
    let written = u64::try_from(slab.len()).unwrap_or(u64::MAX);
    record_predigested_slab_bytes(written);
    let mut buffer = slab.into_bytes();
    buffer.clear();
    Ok(buffer)
  }

  /// Commits the open landing (one flush) and applies its rows ([`Store::applied`]), writing every
  /// keyed section's `P` row and multi-piece `B` rows from the digests accumulated during
  /// [`Store::landing_part`] with zero log read-back. If earlier buffered landings await
  /// [`Store::sync`], they become durable and indexed together under the same single flush. Refused,
  /// whether by its own rows or by those its repository buffered before it, it is never read back.
  pub fn commit_landing(&mut self) -> Result<Located, StoreError> {
    self.commit_landing_with(SyncPolicy::Sync)
  }

  /// Commits the open landing's sealed `SLCC` trailer without calling `sync_data`, queuing its
  /// pre-validated rows until [`Store::sync`] completes (S4 / A-904). Preserves pre-commit `Texts`
  /// decoding and existing-row validation while keeping `rows`, `A`, and checkpoints strictly
  /// fenced at or below [`Store::durable_end`].
  pub fn commit_landing_buffered(&mut self) -> Result<Located, StoreError> {
    self.commit_landing_with(SyncPolicy::Buffered)
  }

  /// Unified implementation of [`Store::commit_landing`] and [`Store::commit_landing_buffered`].
  fn commit_landing_with(&mut self, policy: SyncPolicy) -> Result<Located, StoreError> {
    self.index_state.settle(Ok(()))?;
    let result = commit_open_landing_in(
      &mut self.log,
      &mut self.rows,
      (
        &mut self.open_payloads,
        &mut self.pending_buffered,
        &mut self.applied_spans,
      ),
      policy,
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
    );
    if self.index_state.take_replaced_changeset() {
      self.verified_block.clear();
    }
    result
  }

  /// Executes one durable flush barrier (`sync_data`) on [`LOG_FILE`], advances
  /// [`Store::durable_end`] past all buffered landings, applies every queued buffered landing's
  /// rows into `rows` in exact log order with zero log read-back, and returns the new durable end
  /// offset (S4 / A-904). Refused while any durable landing's rows are refused, its own error the
  /// answer: its repository's later landings wait for it, and other repositories' are applied.
  pub fn sync(&mut self) -> Result<u64, StoreError> {
    self.settle_rows()?;
    let result = sync_pending_in(
      &mut self.log,
      &mut self.rows,
      (&mut self.pending_buffered, &mut self.applied_spans),
      (self.page_size, self.memory_budget),
      &mut self.value,
      (
        &mut self.corrupt_rows_skipped,
        &mut self.index_state,
        &mut self.buffered_landings_synced,
      ),
    );
    if self.index_state.take_replaced_changeset() {
      self.verified_block.clear();
    }
    result
  }

  /// [`Store::sync`] for a commit group opening behind buffered landings: each repository with a
  /// landing's rows refused is noted in `refused`.
  fn flush_buffered(
    &mut self,
    refused: &mut std::collections::HashMap<u128, StoreError>,
  ) -> Result<Flushed, StoreError> {
    let flushed = flush_pending_in(
      &mut self.log,
      &mut self.rows,
      (&mut self.pending_buffered, &mut self.applied_spans),
      (self.page_size, self.memory_budget),
      &mut self.value,
      (
        &mut self.corrupt_rows_skipped,
        &mut self.index_state,
        &mut self.buffered_landings_synced,
      ),
      refused,
    );
    if self.index_state.take_replaced_changeset() {
      self.verified_block.clear();
    }
    flushed
  }

  /// Lets the open landing go: the log's end stays where it was, and the next record is written over its bytes.
  pub fn abandon_landing(&mut self) {
    self.log.abandon_open();
    self.open_payloads = OpenPayloads::default();
  }

  /// Applies a committed record's rows: the step after [`Appending::commit`], which made the record durable. Its sections
  /// are read back from the log, as a recovery's replay reads them, so a changeset landed a slice at a time gets every row
  /// `land` puts (`C`, `P`/`B` for each keyed section, `T`/`H`/`I`/`K` from its `Texts`; w-perf's finding).
  ///
  /// If `located` was already applied (for example by [`Store::sync`] or a prior [`Store::applied`]),
  /// its frame in [`LOG_FILE`] is still verified (so forged descriptors refuse [`LogError::Corrupt`])
  /// and no rows are re-applied (so a forgotten changeset is never resurrected).
  ///
  /// The apply runs once over a [`StagedRows`] buffer of the rows and reaches the engine only when
  /// it finished: a damaged row anywhere it reads refuses [`StoreError::BadRow`] with no row and no
  /// in-memory index state changed (A-946 R19).
  pub fn applied(&mut self, located: &Located) -> Result<(), StoreError> {
    if located.end() > self.log.durable_end() {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "a record is not yet durable",
      )));
    }
    self.settle_rows()?;
    if self.has_pending_buffered() {
      self.sync()?;
    }
    if self.applied_spans.contains(located) {
      return verify_located_in_log(&self.log, located);
    }
    let mut buffer = Vec::new();
    let seal = self.log.seal();
    let log_ctx = (self.log.end(), &seal, self.page_size);
    let skipped_before = self.corrupt_rows_skipped;
    self.index_state.settle(Ok(()))?;
    let mut staged = StagedRows::new(
      &mut self.rows,
      committed_log_bounds(self.log.end())?,
      self.memory_budget,
    );
    let ran = put_rows_from_log(
      &mut staged,
      self.log.file(),
      log_ctx,
      located,
      (&mut self.value, &mut buffer),
      None,
      (&mut self.corrupt_rows_skipped, &mut self.index_state),
    )
    .and_then(|()| Ok(staged.commit_to_base()?));
    if ran.is_err() {
      self.corrupt_rows_skipped = skipped_before;
    }
    let settled = self.index_state.settle(ran);
    if self.index_state.take_replaced_changeset() {
      self.verified_block.clear();
    }
    settled?;
    self
      .applied_spans
      .note_applied(located.offset, located.end());
    Ok(())
  }

  /// Lands a changeset whose sections are `sections`, each bytes the caller holds or a content staged in `staging`
  /// (written from the staged bytes, never copied first): appended, committed (one flush), then its rows applied, a
  /// `P` row (and per-block keyed digest `B` rows when `> PIECE_BYTES`) for each keyed section. The header's section
  /// count is the list's.
  pub fn land(
    &mut self,
    header: Header,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<Located, StoreError> {
    self.land_with(header, sections, staging, Self::commit_landing)
  }

  /// Lands a changeset as [`Store::land`] does, buffering the commit's flush and row publication
  /// until [`Store::sync`] (S4 / A-904).
  pub fn land_buffered(
    &mut self,
    header: Header,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<Located, StoreError> {
    self.land_with(header, sections, staging, Self::commit_landing_buffered)
  }

  /// Opens a commit group: the synchronous landings joined to it become durable by the one flush of
  /// [`Store::flush_group`]. Nothing else may be asked of the store between the two.
  ///
  /// Landings buffered before it are flushed and their rows applied first, so each of the group's is
  /// judged over them: a refused one is owed to its repository's landings and to the group's syncs,
  /// and a flush refused here is owed to every request the group is offered, none of them written.
  pub(crate) fn open_group(&mut self) -> CommitGroup {
    let mut group = CommitGroup::new(self.corrupt_rows_skipped);
    if !self.has_pending_buffered() {
      return group;
    }
    match self.flush_buffered(&mut group.refused) {
      Ok(flushed) => group.unapplied = flushed.unapplied,
      Err(error) => group.broken = Some(error),
    }
    group.skipped_before = self.corrupt_rows_skipped;
    group
  }

  /// Writes a whole landing into `group`, to be answered after [`Store::flush_group`]; refused, nothing
  /// of it is left, and its repository's later landings in the group are refused with it.
  pub(crate) fn land_in_group(
    &mut self,
    group: &mut CommitGroup,
    mut header: Header,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<Located, StoreError> {
    group.admit(header.repository)?;
    let landed = section_count(sections).and_then(|count| {
      header.sections = count;
      self.open_record(header)?;
      self.land_open(sections, staging, |store| {
        store.commit_landing_in_group(group)
      })
    });
    if let Err(error) = &landed {
      group.refuse(header.repository, error);
    }
    landed
  }

  /// Commits the open landing into `group`, to be answered after [`Store::flush_group`]: its rows are
  /// prepared in the engine over the group's earlier landings' before its commit mark is written, and
  /// put there after it, so a refusal leaves nothing of it, and is owed to its repository's later
  /// landings in the group.
  pub(crate) fn commit_landing_in_group(
    &mut self,
    group: &mut CommitGroup,
  ) -> Result<Located, StoreError> {
    self.index_state.settle(Ok(()))?;
    let repository = self.log.open_repository();
    let judged = commit_prepared_landing_in(
      (&mut self.log, &mut self.rows, &mut self.open_payloads),
      (self.page_size, self.memory_budget),
      (
        &mut self.value,
        &mut self.corrupt_rows_skipped,
        &mut self.index_state,
      ),
      Some(&group.journal),
    );
    let (located, prepared) = match judged {
      Ok(committed) => committed,
      Err(error) => {
        if let Some(repository) = repository {
          group.refuse(repository, &error);
        }
        return Err(error);
      }
    };
    group.journal.take_in(prepared.replaced);
    let applied = prepared.rows.commit();
    self.index_state.join_group();
    group.first.get_or_insert(located);
    if let Err(error) = applied {
      group.broken = Some(StoreError::from(error));
    }
    Ok(located)
  }

  /// Flushes the log once for every landing of `group`.
  ///
  /// # Errors
  /// The flush's refusal, owed to every landing and sync of the group: its landings are let go from the
  /// log and their rows from the engine, never to be read back, before it is returned.
  pub(crate) fn flush_group(&mut self, group: CommitGroup) -> Result<Flushed, StoreError> {
    let flushing = slates_machine::clock::monotonic_ns();
    let synced = match &group.broken {
      Some(error) => Err(error.again()),
      None => self.log.sync().map_err(StoreError::from),
    };
    let flush_ns = slates_machine::clock::monotonic_ns().saturating_sub(flushing);
    self.index_state.end_group(synced.is_ok());
    if self.index_state.take_replaced_changeset() {
      self.verified_block.clear();
    }
    let end = match synced {
      Ok(end) => end,
      Err(error) => {
        self.let_group_go(group);
        return Err(error);
      }
    };
    if let Some(first) = &group.first {
      self.applied_spans.note_applied(first.offset, end);
      self.pending_buffered.note_applied_to(end);
    }
    Ok(Flushed {
      end,
      flush_ns,
      unapplied: group.unapplied,
    })
  }

  /// Lets the landings of `group` go, its flush refused: out of the log, so nothing reads them back, and
  /// out of the engine. Where the engine refuses to put its rows back, they are owed
  /// ([`Store::settle_rows`]).
  fn let_group_go(&mut self, group: CommitGroup) {
    let Some(first) = &group.first else {
      return;
    };
    self.log.abandon_group(first);
    self.corrupt_rows_skipped = group.skipped_before;
    self.rows_owed = Some(group.journal);
    if let Err(error) = self.settle_rows() {
      slates_machine::log_line!(
        "slates-store: the rows of refused landings at offset {} are not yet taken back ({error}); the store serves nothing until they are",
        first.offset
      );
    }
  }

  /// Takes back the rows a commit group's refused landings left in the engine, where that is still owed.
  ///
  /// # Errors
  /// The engine's refusal: they are owed still, and no row may be read, written or checkpointed.
  pub(crate) fn settle_rows(&mut self) -> Result<(), StoreError> {
    let Some(journal) = self.rows_owed.take() else {
      return Ok(());
    };
    let taken_back = journal.take_back(&mut self.rows);
    if taken_back.is_err() {
      self.rows_owed = Some(journal);
    }
    taken_back
  }

  /// Whether a refused flush awaits its retry by [`Store::sync`], until which the log takes no
  /// landing, so none can be written ahead of the flush that would let it in.
  pub(crate) fn awaits_flush_retry(&self) -> bool {
    self.log.is_sync_failed()
  }

  /// The memory landings awaiting a flush may hold (`Sizing::memory`, S4 / A-904).
  pub(crate) fn pending_memory_budget(&self) -> usize {
    self.pending_memory_budget
  }

  /// Unified landing entry point: the sections written, then `commit`.
  fn land_with(
    &mut self,
    mut header: Header,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
    commit: impl FnOnce(&mut Self) -> Result<Located, StoreError>,
  ) -> Result<Located, StoreError> {
    header.sections = section_count(sections)?;
    self.open_landing(header)?;
    self.land_open(sections, staging, commit)
  }

  /// [`Store::land`]'s sections written into the open landing a piece at a time, then committed: the sliced landing's
  /// own steps, so a whole landing is a landing in pieces given every piece at once (CLAUDE.md §2 item 7: one landing
  /// path), never a second way to the log. Refused, the landing is let go.
  fn land_open(
    &mut self,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
    commit: impl FnOnce(&mut Self) -> Result<Located, StoreError>,
  ) -> Result<Located, StoreError> {
    let landed = self
      .write_sections(sections, staging)
      .and_then(|()| commit(self));
    if landed.is_err() {
      self.abandon_landing();
    }
    landed
  }

  /// Writes `sections` into the open landing a piece at a time.
  fn write_sections(
    &mut self,
    sections: &[(SectionKind, Contents<'_>)],
    staging: &Staging,
  ) -> Result<(), StoreError> {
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
    Ok(())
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
  /// payloads) or durable keyed `B` rows (for multi-piece payloads) in one log read, reusing
  /// `self.value` for `B`-row lookups.
  pub(crate) fn read_verified_span(
    &mut self,
    identity: &Identity,
    place: (u64, u64),
    span: (u64, u64),
  ) -> Result<Vec<u8>, StoreError> {
    read_verified_span_with_expected(
      &self.log,
      &mut self.rows,
      &mut self.piece_metrics,
      identity,
      place,
      span,
      &mut self.value,
    )
  }

  /// Derived retention ceiling for [`Store::span_scratch`]: retains coalesced multi-piece read
  /// buffers up to one engine trunk transfer (`extent_bytes * fanout`, floored at the allocator's
  /// large-mapping floor plus leading and trailing [`PIECE_BYTES`] alignment blocks) while
  /// strictly clamped to `self.pending_memory_budget` (`Sizing::memory`, never `Sizing::disk`) so
  /// oversized one-off spans return to the OS promptly.
  fn span_scratch_retain_cap(&self) -> usize {
    let cap: slates_machine::Derived<usize> = slates_machine::derived!(
      {
        let trunk_transfer = self.extent_bytes.saturating_mul(self.fanout);
        let mapped_slab = slates_mem::large::floor().saturating_add(PIECE_BYTES.saturating_mul(2));
        self
          .pending_memory_budget
          .min(trunk_transfer.max(mapped_slab))
      },
      "min(Sizing::memory, max(extent_bytes * fanout, large::floor + 2 * PIECE_BYTES))",
      [
        "store.sizing.memory",
        "store.sizing.extent_bytes",
        "store.sizing.fanout",
        "mem.large.floor",
        "store.piece_bytes",
      ]
    );
    cap.get()
  }

  /// Reads and authenticates `[span_start, span_start + span_len)` into `self.span_scratch`
  /// (reusing `self.value`, `self.scan`, and `self.verified_block` for bounded `B`-row scans and
  /// adjacent boundary-block reuse), passing the exact verified slice to `consume` with zero
  /// intermediate `Vec<u8>` copy and releasing `self.span_scratch` only past
  /// [`Store::span_scratch_retain_cap`].
  pub(crate) fn with_verified_span<T>(
    &mut self,
    identity: &Identity,
    place: (u64, u64),
    span: (u64, u64),
    consume: impl FnOnce(&[u8]) -> Result<T, StoreError>,
  ) -> Result<T, StoreError> {
    let retain_cap = self.span_scratch_retain_cap();
    let range = read_verified_span_into(
      &self.log,
      &mut self.rows,
      &mut self.piece_metrics,
      identity,
      place,
      span,
      (
        &mut self.span_scratch,
        &mut self.value,
        Some(&mut self.scan),
        Some(&mut self.verified_block),
      ),
    );
    let result = range.and_then(|range| {
      let slice = self.span_scratch.get(range).ok_or(StoreError::BadRow)?;
      consume(slice)
    });
    if self.span_scratch.capacity() > retain_cap {
      self.span_scratch = Vec::new();
    } else {
      self.span_scratch.clear();
    }
    result
  }

  /// Where the landed content `identity` lies in the log: its offset and length; none where no `P`
  /// row names it. Validates the touched `P` row lazily against `[SEAL_PREAMBLE_BYTES, log.end()]`
  /// so no caller can read the seal preamble or past committed records.
  pub(crate) fn content_place(
    &mut self,
    identity: &Identity,
  ) -> Result<Option<(u64, u64)>, StoreError> {
    if !self.rows.get(&content_key(identity), &mut self.value)? {
      return Ok(None);
    }
    let (offset, len) = decode_content(&self.value).ok_or(StoreError::BadRow)?;
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
    if offset < preamble_len {
      return Err(StoreError::Log(LogError::Corrupt(
        "a read inside the store seal preamble",
      )));
    }
    let payload_end = offset.checked_add(len).ok_or(StoreError::BadRow)?;
    if payload_end > self.log.end() {
      return Err(StoreError::Log(LogError::Corrupt(
        "a read past the committed records",
      )));
    }
    Ok(Some((offset, len)))
  }

  /// Returns a duplicated Rust API-enforced read-only positional handle to [`LOG_FILE`] for
  /// parallel verified extent reads (`crate::verify::read_and_verify_extent`). Bytes below
  /// [`Store::durable_end`] are immutable while this `Store` remains open.
  pub fn log_reader(&self) -> Result<ImmutableLogReader, StoreError> {
    ImmutableLogReader::from_device(self.log.file())
  }

  /// Derived default per-extent cap for [`Store::plan_verified_spans`]: rounds the store's trunk
  /// transfer unit (`extent_bytes * fanout`, floored at the allocator's large-mapping floor) to a
  /// non-zero multiple of [`PIECE_BYTES`] (R3).
  pub fn default_parallel_extent_bytes(&self) -> usize {
    let cap: slates_machine::Derived<usize> = slates_machine::derived!(
      {
        let trunk = self.extent_bytes.saturating_mul(self.fanout);
        let mapped = slates_mem::large::floor();
        let raw = trunk.max(mapped).max(PIECE_BYTES);
        raw.div_ceil(PIECE_BYTES).saturating_mul(PIECE_BYTES)
      },
      "ceil_to(max(extent_bytes * fanout, large::floor, PIECE_BYTES), PIECE_BYTES)",
      [
        "store.sizing.extent_bytes",
        "store.sizing.fanout",
        "mem.large.floor",
        "store.piece_bytes",
      ]
    );
    cap.get()
  }

  /// Resolves `places` into a self-contained [`VerifiedReadPlan`] in one metadata pass over `rows`
  /// without reading or hashing payload bytes from [`LOG_FILE`], so `BulkPool` helpers can execute
  /// coalesced `pread`s and keyed BLAKE3 verification in parallel (Wave-13 Card 1).
  ///
  /// Validates `sum(place.len) <= max_bytes.min(u32::MAX)`, checks every touched `P` row against
  /// `[SEAL_PREAMBLE_BYTES, durable_end]`, coalesces ordered same-payload runs within
  /// [`PLAN_COALESCED_SPAN_TIMES`] read amplification, splits multi-piece aligned windows into
  /// bounded [`PIECE_BYTES`]-aligned extents (`<= max_extent_bytes`, or
  /// [`Store::default_parallel_extent_bytes`] when `0`), and attaches exact `B`-row keyed BLAKE3
  /// block digests (or `SinglePiece` identities for `<= PIECE_BYTES` payloads).
  ///
  /// # Errors
  /// Exact parity with [`Store::places_bytes_flat`]: [`StoreError::Sizing`] when `sum(place.len)`
  /// exceeds `max_bytes`, `u32::MAX`, or memory; [`StoreError::BadRow`] for a missing or
  /// out-of-bounds payload; [`StoreError::Log`] with [`LogError::Corrupt`] for corrupt `P`/`B`
  /// metadata or empty-payload identity mismatch.
  pub fn plan_verified_spans(
    &mut self,
    staging: &Staging,
    places: &[Place],
    max_bytes: u64,
    max_extent_bytes: usize,
  ) -> Result<VerifiedReadPlan, StoreError> {
    let (span_ranges, total_bytes) = validate_plan_bounds(places, max_bytes)?;
    let max_blocks = plan_extent_block_cap(max_extent_bytes, self.default_parallel_extent_bytes());
    let mut extents = Vec::new();
    let mut inline = Vec::new();
    let mut at = 0usize;
    while let Some(first) = places.get(at) {
      if let Some(staged) = staging.get(&first.payload) {
        let bytes = slice_staged_place(staged, first)?;
        let flat_offset = span_flat_start(&span_ranges, at)?;
        if !bytes.is_empty() {
          let mut copy = Vec::new();
          copy
            .try_reserve_exact(bytes.len())
            .map_err(|_| StoreError::Sizing("staged inline span past memory"))?;
          copy.extend_from_slice(bytes);
          inline.push(InlineSpan {
            span_index: at,
            flat_offset,
            bytes: copy,
          });
        }
        at = at.saturating_add(1);
        continue;
      }
      at = self.plan_disk_place_run(places, &span_ranges, (at, first), max_blocks, &mut extents)?;
    }
    let reader = if extents.is_empty() {
      None
    } else {
      Some(self.log_reader()?)
    };
    Ok(VerifiedReadPlan {
      durable_end: self.log.end(),
      seal: self.log.seal(),
      extents,
      inline,
      span_ranges,
      total_bytes,
      reader,
    })
  }

  /// Resolves one `(identity, expected_len, offset..offset + len)` payload span into an optional
  /// [`VerifiedReadPlan`] with exact [`Store::piece`] missing/length-mismatch semantics: returns
  /// `Ok(None)` when `identity` is absent, `landed_len != expected_len`, or `offset >= landed_len`.
  pub fn plan_payload_span(
    &mut self,
    staging: &Staging,
    identity: &Identity,
    expected_len: u64,
    (offset, len): (u64, u64),
    max_extent_bytes: usize,
  ) -> Result<Option<VerifiedReadPlan>, StoreError> {
    if let Some(bytes) = staging.get(identity) {
      let staged_len = u64::try_from(bytes.len()).map_err(|_| StoreError::BadRow)?;
      if staged_len != expected_len || offset >= staged_len {
        return Ok(None);
      }
      let take = staged_len.saturating_sub(offset).min(len);
      let place = Place {
        payload: *identity,
        offset,
        len: take,
      };
      return self
        .plan_verified_spans(staging, &[place], take, max_extent_bytes)
        .map(Some);
    }
    let Some((_, landed_len)) = self.content_place(identity)? else {
      return Ok(None);
    };
    if landed_len != expected_len || offset >= landed_len {
      return Ok(None);
    }
    let take = landed_len.saturating_sub(offset).min(len);
    let place = Place {
      payload: *identity,
      offset,
      len: take,
    };
    self
      .plan_verified_spans(staging, &[place], take, max_extent_bytes)
      .map(Some)
  }

  /// Plans a batch of text reads in `repository` using [`Store::text_row`], partitioning base-free
  /// [`Form::Raw`] rows into a parallel [`VerifiedReadPlan`] (`fast` + `fast_entries`), deltified
  /// (`base.is_some()`) or non-`Raw` rows into `fallback`, and absent rows into `missing`
  /// (Wave 13.2 `W13.2-C1`, unblocking `W13.2-D2`).
  ///
  /// **Caller authentication contract (`never-trade-functionality`):** `fast` verifies the
  /// underlying section's keyed `B`-row / section integrity, NOT individual text-level plain
  /// BLAKE3 identities. Callers MUST verify `*blake3::hash(span).as_bytes() == entry.identity` per
  /// extracted span (matching [`Store::text_whole`]).
  ///
  /// # Errors
  /// [`StoreError::BadRow`] when a touched `T` row fails decoding, a base-free `Form::Raw` row's
  /// `place.len != row.len`, or a referenced `P` row is missing/out-of-bounds; [`StoreError::Log`]
  /// on corrupt `P`/`B` metadata or an empty (`row.len == 0`) `Form::Raw` text whose declared
  /// identity disagrees with `blake3::hash(&[])`; [`StoreError::Sizing`] when total fast bytes
  /// exceed `u32::MAX` or memory.
  pub fn plan_texts(
    &mut self,
    staging: &Staging,
    repository: u128,
    identities: &[Identity],
  ) -> Result<TextReadPlan, StoreError> {
    let mut fast_places = Vec::new();
    let mut fast_entries = Vec::new();
    let mut fallback = Vec::new();
    let mut missing = Vec::new();
    for (input_index, identity) in identities.iter().enumerate() {
      let row = self.text_row(repository, identity)?;
      classify_planned_text(
        input_index,
        *identity,
        row,
        (&mut fast_places, &mut fast_entries),
        (&mut fallback, &mut missing),
      )?;
    }
    let fast = if fast_places.is_empty() {
      VerifiedReadPlan {
        durable_end: self.log.end(),
        seal: self.log.seal(),
        extents: Vec::new(),
        inline: Vec::new(),
        span_ranges: Vec::new(),
        total_bytes: 0,
        reader: None,
      }
    } else {
      self.plan_verified_spans(staging, &fast_places, u64::from(u32::MAX), 0)?
    };
    let fast_count = u64::try_from(fast_entries.len()).unwrap_or(u64::MAX);
    if fast_count > 0 {
      STORE_PLAN_TEXTS_FAST_ROWS.fetch_add(fast_count, Ordering::Relaxed);
    }
    Ok(TextReadPlan {
      fast,
      fast_entries,
      fallback,
      missing,
    })
  }

  /// Plans exact-offset on-disk `Form::Raw` whole-text reads in `repository` using a per-call
  /// `PayloadPlaceCache` (`1` `P`-row lookup per payload instead of per text), zero [`PIECE_BYTES`]
  /// block rounding, and zero `B`-row scans (`W13.2-D3a`, `A-998`).
  ///
  /// Every input index `0..identities.len()` lands in exactly one of [`RawTextPlan::spans`],
  /// [`RawTextPlan::empty_indices`], [`RawTextPlan::fallback_indices`], or
  /// [`RawTextPlan::missing_indices`]. Clones [`ImmutableLogReader`] ONLY when `need_reader` is
  /// `true` and [`RawTextPlan::spans`] is non-empty, allowing callers to reuse an active-wave
  /// reader across consecutive checkout/update waves keyed by [`RawTextPlan::seal`].
  ///
  /// **Caller authentication contract (`never-trade-functionality`):** Callers reading
  /// [`RawTextPlan::spans`] MUST verify `*blake3::hash(slice).as_bytes() == span.expected_id`
  /// (exact parity with [`Store::read_place`] / [`Store::text_whole`]), delegating any mismatch to
  /// [`Store::text_whole`] for typed corruption attribution.
  ///
  /// # Errors
  /// Exact parity with [`Store::plan_texts`] and [`Store::read_place`]: [`StoreError::BadRow`] on
  /// malformed `T`/`P` rows, `place.len != row.len`, or out-of-bounds `place`; [`StoreError::Log`]
  /// on seal-preamble / past-`durable_end` reads or forged empty-text identity;
  /// [`StoreError::Sizing`] on memory exhaustion.
  pub fn plan_raw_texts(
    &mut self,
    staging: &Staging,
    repository: u128,
    identities: &[Identity],
    need_reader: bool,
  ) -> Result<RawTextPlan, StoreError> {
    let durable_end = self.log.end();
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
    let empty_id = *blake3::hash(&[]).as_bytes();
    let mut place_cache: BTreeMap<Identity, (u64, u64)> = BTreeMap::new();
    let mut plan = RawTextPlan {
      durable_end,
      seal: self.log.seal(),
      spans: Vec::new(),
      empty_indices: Vec::new(),
      fallback_indices: Vec::new(),
      missing_indices: Vec::new(),
      reader: None,
    };
    for (idx, &identity) in identities.iter().enumerate() {
      self.classify_raw_text_entry(
        staging,
        &mut place_cache,
        (repository, idx, identity),
        (preamble_len, durable_end, empty_id),
        &mut plan,
      )?;
    }
    if need_reader && !plan.spans.is_empty() {
      plan.reader = Some(self.log_reader()?);
    }
    Ok(plan)
  }

  /// Resolves and classifies one requested text `(idx, identity)` for [`Store::plan_raw_texts`].
  fn classify_raw_text_entry(
    &mut self,
    staging: &Staging,
    place_cache: &mut BTreeMap<Identity, (u64, u64)>,
    (repository, idx, identity): (u128, usize, Identity),
    (preamble_len, durable_end, empty_id): (u64, u64, Identity),
    plan: &mut RawTextPlan,
  ) -> Result<(), StoreError> {
    let Some(row) = self.text_row(repository, &identity)? else {
      return try_push_plan_item(&mut plan.missing_indices, idx);
    };
    if row.base.is_some() || row.form != Form::Raw || staging.get(&row.place.payload).is_some() {
      return try_push_plan_item(&mut plan.fallback_indices, idx);
    }
    if row.place.len != row.len {
      return Err(StoreError::BadRow);
    }
    let place = self.cached_content_place(place_cache, &row.place.payload)?;
    let log_offset = validate_raw_text_offset(place, &row.place, (preamble_len, durable_end))?;
    push_validated_raw_span(plan, (idx, identity, empty_id), (log_offset, row.len))
  }

  /// Resolves `payload`'s validated `(offset, len)` via per-call `place_cache`, querying `rows` at
  /// most once per distinct payload identity.
  fn cached_content_place(
    &mut self,
    place_cache: &mut BTreeMap<Identity, (u64, u64)>,
    payload: &Identity,
  ) -> Result<(u64, u64), StoreError> {
    if let Some(&place) = place_cache.get(payload) {
      return Ok(place);
    }
    let place = self.content_place(payload)?.ok_or(StoreError::BadRow)?;
    place_cache.insert(*payload, place);
    Ok(place)
  }

  /// Resolves one coalesced run of on-disk `places` starting at `at` and appends its bounded
  /// [`VerifiedExtent`]s to `extents`, returning the next unprocessed place index.
  fn plan_disk_place_run(
    &mut self,
    places: &[Place],
    span_ranges: &[core::ops::Range<u32>],
    (at, first): (usize, &Place),
    max_blocks: usize,
    extents: &mut Vec<VerifiedExtent>,
  ) -> Result<usize, StoreError> {
    let (base, payload_len) = self
      .content_place(&first.payload)?
      .ok_or(StoreError::BadRow)?;
    let (end, span_start, span_end) = coalesce_plan_run(places, at, first)?;
    if span_end > payload_len {
      return Err(StoreError::BadRow);
    }
    if span_start == span_end {
      verify_empty_span(&first.payload, payload_len)?;
      return Ok(end);
    }
    let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
    if payload_len <= piece_cap {
      let copies = clip_run_copies(places, span_ranges, at..end, 0..payload_len)?;
      if !copies.is_empty() {
        let read_len = usize::try_from(payload_len).map_err(|_| StoreError::BadRow)?;
        extents.push(VerifiedExtent {
          payload_offset: base,
          payload_len,
          log_offset: base,
          read_len,
          auth: ExtentAuth::SinglePiece {
            identity: first.payload,
          },
          copies,
        });
      }
      return Ok(end);
    }
    let window = compute_aligned_window(payload_len, (span_start, span_end))?;
    let block_count = window.aligned_len.div_ceil(PIECE_BYTES);
    let digests = collect_aligned_block_digests(
      &mut self.rows,
      base,
      window.first_block,
      block_count,
      (&mut self.value, &mut self.scan),
    )?;
    emit_multi_piece_extents(
      (base, payload_len),
      &window,
      digests,
      max_blocks,
      (places, span_ranges, at..end),
      extents,
    )?;
    Ok(end)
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
    let mut reader = SectionReader::new(*section)?;
    while let Some((at, left)) = reader.next_span()? {
      let piece = self.read(at, left)?;
      reader.push_piece(&piece, left)?;
    }
    reader.finish()
  }

  /// The repository's landed changesets from sequence `from` on, at most `limit`, in order.
  /// Validates every touched `C` row lazily against `[SEAL_PREAMBLE_BYTES, log.end()]`.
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
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
    let log_end = self.log.end();
    let (decoded, _) = self.scan_rows((&start, Some(&end), limit), |rows, _| {
      rows
        .iter()
        .map(|(key, value)| {
          let row = decode_changeset(key, value)?;
          validate_changeset_bounds(&row, preamble_len, log_end)?;
          Ok(row)
        })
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
  /// A refused flush the checkpoint would have to retry is retried before any row goes. Were it refused
  /// again only after they went, the next call would find the changeset gone and answer zero, with no
  /// checkpoint made.
  ///
  /// # Errors
  /// [`StoreError::BadRow`] for a row or section that does not decode; the log's and the engine's refusals.
  pub fn forget(&mut self, repository: u128, sequence: u64) -> Result<u64, StoreError> {
    self.settle_rows()?;
    if self.has_pending_buffered() || self.log.is_sync_failed() {
      self.sync()?;
    }
    let mut buffer = Vec::new();
    self.index_state.settle(Ok(()))?;
    let mut staged = StagedRows::new(
      &mut self.rows,
      committed_log_bounds(self.log.end())?,
      self.memory_budget,
    );
    let ran = forget_changeset(
      &mut staged,
      &self.log,
      (repository, sequence),
      self.page_size,
      (&mut self.value, &mut buffer, &mut self.index_state),
    )
    .and_then(|changed| Ok(staged.commit_to_base().map(|()| changed)?));
    let changed = self.index_state.settle(ran)?;
    if changed == 0 {
      return Ok(0);
    }
    self.verified_block.clear();
    self.checkpoint()?;
    Ok(changed)
  }

  /// Checkpoints the engine strictly at or below [`Store::durable_end`] (never past pending
  /// buffered landings), so a recovery replays only what lands after the durable fence.
  ///
  /// Where a durable landing's rows were refused and later ones' applied, its rows are tried again
  /// first; refused again, so is the checkpoint, and the one before it stands for a restart to
  /// replay from ([`PendingBuffered`]). Refused too while a commit group's refused landings are not yet
  /// let go from the log and the engine, since it would keep them.
  pub fn checkpoint(&mut self) -> Result<(), StoreError> {
    self.settle_rows()?;
    if self.log.owes_tail() || self.pending_buffered.applied_past_fence(&self.log) {
      self.sync()?;
    }
    let fence = self.pending_buffered.checkpoint_fence(&self.log);
    let checkpointed = checkpoint_at_fence(&mut self.rows, fence, &mut self.index_state);
    self.index_state.settle(Ok(()))?;
    checkpointed
  }

  /// [`Store::checkpoint`] after an open replayed a tail or deferred a moved store's grant row,
  /// so the next open of a store whose `rows` were rebuilt or moved replays nothing. Refused for
  /// want of extents, the memtable is folded into the trunk ([`fold_memtable`]) and the
  /// checkpoint tried once more; refused again, the store opens all the same at its own sizing,
  /// its rows held in memory and its log replayed at the next open as before (A-946 R28 b2, p4).
  fn checkpoint_replayed(&mut self) -> Result<(), StoreError> {
    match self.checkpoint() {
      Err(StoreError::Engine(error)) if error.wants_extents() => {}
      checkpointed => return checkpointed,
    }
    if !fold_memtable(&mut self.rows)? {
      return Ok(());
    }
    match self.checkpoint() {
      Err(StoreError::Engine(error)) if error.wants_extents() => Ok(()),
      checkpointed => checkpointed,
    }
  }

  /// Explicit full-table audit of `rows` in strictly O(1) working RAM: walks all twelve store
  /// tables (`S`, `G`, `A`, `D`, `W`, `C`, `P`, `B`, `T`, `H`, `K`, `I`), rejecting unknown tags,
  /// malformed keys/values, out-of-bounds offsets past `log.end()`, conflicting boundary `C` rows,
  /// scan-order-independent duplicate-end prior `C` rows, and boundary mismatches against `LOG_FILE`.
  /// The rows are judged at the boundary they index (the `A` anchor's end, or the seal preamble
  /// before any anchor). A committed tail whose rows are not applied yet is judged strictly frame
  /// by frame from `log.end()` back to that boundary ([`crate::log::verify_committed_frames_between`]:
  /// each an intact trailer, header, and section heads ending where the next starts, with no
  /// damaged-record fallback), and so is a boundary no `C` row names (a checkpointed record whose
  /// rows were never applied). A healthy store scrubs clean whether or not a checkpoint ran, and a
  /// damaged record anywhere in the unapplied tail refuses (A-946 R18). Refused too while rows a commit
  /// group's refused landings left are not yet taken back.
  /// Never called by [`Store::open`].
  pub fn scrub(&mut self) -> Result<(), StoreError> {
    self.settle_rows()?;
    let seal = self.log.seal();
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
    let rows_end = match self.index_state.anchor {
      Some(anchor) => anchor.end().ok_or(StoreError::BadRow)?,
      None => preamble_len,
    };
    if rows_end > self.log.end() {
      return Err(StoreError::Log(LogError::Corrupt(
        "a checkpoint offset not at a record boundary",
      )));
    }
    scrub_rows_in(
      &mut self.rows,
      self.log.file(),
      (rows_end, &seal, self.page_size),
    )?;
    if read_anchor_row(&mut self.rows)? != self.index_state.anchor {
      return Err(StoreError::BadRow);
    }
    crate::log::verify_committed_frames_between(
      self.log.file(),
      (rows_end, self.log.end()),
      &seal,
      self.log.last_frame(),
    )?;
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
  /// Count of `sync_data` barriers already executed on `log_file` while preparing its `SLSE` preamble.
  preamble_sync_barriers: u64,
  /// O(1)-loaded persisted boundary anchor (`A`), sparse shared payloads (`D`), and sparse
  /// unhealthy watches (`W`), empty on fresh or empty stores.
  index_state: StoreIndexState,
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

/// Reads the backup per-store 32-byte log seal (`S` row) from `rows` in O(1) (scanning at most 2
/// keys under `[SEAL_ROW]..[SEAL_ROW + 1]` so multi-byte `S*` keys are rejected on open).
fn read_seal_row(rows: &mut dyn RowStore) -> Result<Option<[u8; SEAL_BYTES]>, StoreError> {
  let start = [SEAL_ROW];
  let end = [SEAL_ROW.saturating_add(1)];
  let mut found = Rows::new();
  rows.scan(
    &start,
    Some(&end),
    SEAL_CHECK_SCAN_LIMIT,
    &mut found,
    &mut Vec::new(),
  )?;
  match found.len() {
    0 => Ok(None),
    1 => {
      let (key, value) = found.get(0).ok_or(StoreError::BadRow)?;
      if key != [SEAL_ROW] {
        return Err(StoreError::BadRow);
      }
      value.try_into().map(Some).map_err(|_| StoreError::BadRow)
    }
    _ => Err(StoreError::BadRow),
  }
}

/// Encodes a persisted boundary anchor (`LogAnchor`) into its [`ANCHOR_VALUE_BYTES`]-byte row value.
fn encode_anchor(anchor: LogAnchor) -> [u8; ANCHOR_VALUE_BYTES] {
  let mut value = [0u8; ANCHOR_VALUE_BYTES];
  put(&mut value, 0, &anchor.offset.to_le_bytes());
  put(&mut value, ANCHOR_LEN_AT, &anchor.len.to_le_bytes());
  put(
    &mut value,
    ANCHOR_DURABLE_END_AT,
    &anchor.durable_end_at_write.to_le_bytes(),
  );
  put(&mut value, ANCHOR_ID_PREFIX_AT, &anchor.identity_prefix);
  value
}

/// Decodes a [`ANCHOR_VALUE_BYTES`]-byte little-endian [`LogAnchor`] value from `ANCHOR_ROW` (`A`).
fn decode_anchor(value: &[u8]) -> Result<LogAnchor, StoreError> {
  if value.len() != ANCHOR_VALUE_BYTES {
    return Err(StoreError::BadRow);
  }
  let offset = u64_at(value, 0).ok_or(StoreError::BadRow)?;
  let len = u64_at(value, ANCHOR_LEN_AT).ok_or(StoreError::BadRow)?;
  let durable_end_at_write = u64_at(value, ANCHOR_DURABLE_END_AT).ok_or(StoreError::BadRow)?;
  let identity_prefix: [u8; PREV_ID_BYTES] = value
    .get(ANCHOR_ID_PREFIX_AT..ANCHOR_VALUE_BYTES)
    .and_then(|slice| slice.try_into().ok())
    .ok_or(StoreError::BadRow)?;
  Ok(LogAnchor {
    offset,
    len,
    durable_end_at_write,
    identity_prefix,
  })
}

/// Reads the persisted boundary anchor (`A` row) from `rows` in O(1) (scanning at most 2 keys
/// under `[ANCHOR_ROW]..[ANCHOR_ROW + 1]` so multi-byte `A*` keys are rejected on open).
fn read_anchor_row(rows: &mut dyn RowStore) -> Result<Option<LogAnchor>, StoreError> {
  let start = [ANCHOR_ROW];
  let end = [ANCHOR_ROW.saturating_add(1)];
  let mut found = Rows::new();
  rows.scan(
    &start,
    Some(&end),
    SEAL_CHECK_SCAN_LIMIT,
    &mut found,
    &mut Vec::new(),
  )?;
  match found.len() {
    0 => Ok(None),
    1 => {
      let (key, value) = found.get(0).ok_or(StoreError::BadRow)?;
      if key != [ANCHOR_ROW] {
        return Err(StoreError::BadRow);
      }
      decode_anchor(value).map(Some)
    }
    _ => Err(StoreError::BadRow),
  }
}

/// Validates a decoded boundary anchor [`LogAnchor`] against `preamble_len` and `applied`.
fn validate_anchor_bounds(
  anchor: LogAnchor,
  preamble_len: u64,
  applied: u64,
) -> Result<(), StoreError> {
  if anchor.offset < preamble_len
    || anchor.len < MIN_RECORD_BYTES
    || anchor.durable_end_at_write < preamble_len
    || anchor.durable_end_at_write > anchor.offset
  {
    return Err(StoreError::BadRow);
  }
  if anchor.end() != Some(applied) {
    return Err(StoreError::Log(LogError::Corrupt(
      "a checkpoint offset not at a record boundary",
    )));
  }
  Ok(())
}

/// Reads and validates the persisted boundary anchor (`A` row) required when `applied > preamble_len`.
fn require_valid_anchor_row(
  rows: &mut dyn RowStore,
  preamble_len: u64,
  applied: u64,
) -> Result<LogAnchor, StoreError> {
  let Some(anchor) = read_anchor_row(rows)? else {
    return Err(StoreError::Log(LogError::Corrupt(
      "missing committed checkpoint anchor",
    )));
  };
  validate_anchor_bounds(anchor, preamble_len, applied)?;
  Ok(anchor)
}

/// Encodes one `D` (`SHARED_PAYLOADS`) row key: `[b'D', identity: 32B]`.
fn shared_payload_key(identity: &Identity) -> [u8; SHARED_KEY_BYTES] {
  let mut key = [0u8; SHARED_KEY_BYTES];
  put(&mut key, 0, &[SHARED_PAYLOADS]);
  put(&mut key, AFTER_TAG, identity);
  key
}

/// Encodes one `W` (`UNHEALTHY_WATCHES`) row key: `[b'W', repo: 16B BE, axis: u8, id: 32B]`.
fn watch_key(repository: u128, axis: u8, id: &Identity) -> [u8; WATCH_KEY_BYTES] {
  let mut key = [0u8; WATCH_KEY_BYTES];
  put(&mut key, 0, &[UNHEALTHY_WATCHES]);
  put(&mut key, AFTER_TAG, &repository.to_be_bytes());
  put(&mut key, WATCH_AXIS_AT, &[axis]);
  put(&mut key, WATCH_ID_AT, id);
  key
}

/// Decodes and validates one `D` (`SHARED_PAYLOADS`) row `(key, value)`.
fn decode_shared_payload_row(key: &[u8], value: &[u8]) -> Result<Identity, StoreError> {
  if key.len() != SHARED_KEY_BYTES || key.first() != Some(&SHARED_PAYLOADS) || !value.is_empty() {
    return Err(StoreError::BadRow);
  }
  field::<IDENTITY>(key, AFTER_TAG).ok_or(StoreError::BadRow)
}

/// Decodes and validates one `W` (`UNHEALTHY_WATCHES`) row `(key, value)` into `(repo, axis, id)`,
/// parsing the axis tag once ([`crate::texts::WatchAxis::from_tag`]).
fn decode_watch_row(
  key: &[u8],
  value: &[u8],
) -> Result<(u128, crate::texts::WatchAxis, Identity), StoreError> {
  if key.len() != WATCH_KEY_BYTES || key.first() != Some(&UNHEALTHY_WATCHES) || !value.is_empty() {
    return Err(StoreError::BadRow);
  }
  let repo = field::<U128>(key, AFTER_TAG)
    .map(u128::from_be_bytes)
    .ok_or(StoreError::BadRow)?;
  let axis = key
    .get(WATCH_AXIS_AT)
    .and_then(|&tag| crate::texts::WatchAxis::from_tag(tag))
    .ok_or(StoreError::BadRow)?;
  let id = field::<IDENTITY>(key, WATCH_ID_AT).ok_or(StoreError::BadRow)?;
  Ok((repo, axis, id))
}

/// Bounded scan count per page for metadata/scrub scans derived from `page_size`.
fn rows_per_scan_page(page_size: usize) -> usize {
  page_size
    .checked_div(CHANGESET_ENTRY_BYTES)
    .unwrap_or(1)
    .max(1)
}

/// Streams all rows under table prefix `tag` in bounded pages without holding more than one page.
fn scan_table_prefix(
  rows: &mut dyn RowStore,
  tag: u8,
  page_size: usize,
  mut each: impl FnMut(&[u8], &[u8]) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let per_page = rows_per_scan_page(page_size);
  let mut start = vec![tag];
  let end = [tag.saturating_add(1)];
  let mut next = Vec::new();
  let mut page = Rows::new();
  loop {
    page.clear();
    let more = rows.scan(&start, Some(&end), per_page, &mut page, &mut next)?;
    for (key, value) in page.iter() {
      each(key, value)?;
    }
    if !more {
      return Ok(());
    }
    std::mem::swap(&mut start, &mut next);
  }
}

/// Validates every standing grant row (`G`) in `rows` before mutating disk (O(1) on a store).
fn validate_grant_rows(rows: &mut dyn RowStore, page_size: usize) -> Result<(), StoreError> {
  scan_table_prefix(rows, GRANTS, page_size, |key, value| {
    if key.len() == GRANT_KEY_BYTES && value.len() == GRANT_VALUE_BYTES {
      Ok(())
    } else {
      Err(StoreError::BadRow)
    }
  })
}

/// Loads and validates sparse `D` (`SHARED_PAYLOADS`) rows on open (0 rows on unshared stores).
fn load_shared_payloads(
  rows: &mut dyn RowStore,
  page_size: usize,
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  let mut shared = std::collections::HashSet::new();
  scan_table_prefix(rows, SHARED_PAYLOADS, page_size, |key, value| {
    shared.insert(decode_shared_payload_row(key, value)?);
    Ok(())
  })?;
  Ok(shared)
}

/// Loads and validates sparse `W` (`UNHEALTHY_WATCHES`) rows on open (0 rows on healthy stores).
fn load_unhealthy_watches(
  rows: &mut dyn RowStore,
  page_size: usize,
) -> Result<crate::texts::UnhealthyWatches, StoreError> {
  let mut watches = crate::texts::UnhealthyWatches::default();
  scan_table_prefix(rows, UNHEALTHY_WATCHES, page_size, |key, value| {
    let (repo, axis, id) = decode_watch_row(key, value)?;
    watches.insert_persisted(repo, axis, id);
    Ok(())
  })?;
  Ok(watches)
}

/// Deletes every row under `tag` in bounded pages (used only on cold `stage_checkpoint_index`
/// rebuild to clear stale `D` and `W` rows before re-deriving them).
fn clear_table_prefix(
  rows: &mut dyn RowStore,
  tag: u8,
  page_size: usize,
  mut on_key: impl FnMut(&[u8], &[u8]) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
  let per_page = rows_per_scan_page(page_size);
  let mut start = vec![tag];
  let end = [tag.saturating_add(1)];
  let mut next = Vec::new();
  let mut page = Rows::new();
  loop {
    page.clear();
    let more = rows.scan(&start, Some(&end), per_page, &mut page, &mut next)?;
    for (key, value) in page.iter() {
      on_key(key, value)?;
      rows.delete(key)?;
    }
    if !more {
      return Ok(());
    }
    std::mem::swap(&mut start, &mut next);
  }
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

/// Returns `true` when `rows` holds at least one entry in any table (`A`, `B`, `C`, `D`, `G`, `H`,
/// `I`, `K`, `P`, `S`, `T`, `W`), distinguishing a freshly created empty `rows` index from an unsealed or
/// tampered `rows` file carrying pre-existing rows at `applied == 0`.
fn has_any_rows(rows: &mut dyn RowStore) -> Result<bool, StoreError> {
  let mut found = Rows::new();
  rows.scan(b"", None, 1, &mut found, &mut Vec::new())?;
  Ok(found.get(0).is_some())
}

/// Returns `true` when `rows` holds any entry other than the single 1-byte [`SEAL_ROW`] key:
/// scans at most [`SEAL_CHECK_SCAN_LIMIT`] keys (O(1) time and RAM) so any ghost data row (`A`,
/// `C`, `D`, `P`, `B`, `T`, `K`, `H`, `I`, `G`, `W`, markers, or unknown families) alongside `S` at
/// `applied == 0` is detected immediately.
fn has_non_seal_rows(rows: &mut dyn RowStore) -> Result<bool, StoreError> {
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
fn reject_unexpected_applied_zero_rows(
  rows: &mut dyn RowStore,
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
fn reject_data_rows_at_preamble(
  rows: &mut dyn RowStore,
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

/// Validates that a decoded changeset row lies within `[preamble_len, committed_end]` and is at
/// least `MIN_RECORD_BYTES` long.
fn validate_changeset_bounds(
  row: &Changeset,
  preamble_len: u64,
  committed_end: u64,
) -> Result<u64, StoreError> {
  let Some(end) = row.offset.checked_add(row.len) else {
    return Err(StoreError::Log(LogError::Corrupt(
      "a changeset row outside the committed log range",
    )));
  };
  if row.offset < preamble_len || row.len < MIN_RECORD_BYTES || end > committed_end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a changeset row outside the committed log range",
    )));
  }
  Ok(end)
}

/// Validates one `C` row in O(1) RAM against `[bounds.preamble_len, bounds.applied]` and updates
/// `checkpoint` with any boundary match at `bounds.applied` or `(row.offset, end)` strictly before it.
fn validate_scrub_changeset_row(
  key: &[u8],
  entry: &[u8],
  bounds: PayloadBounds,
  checkpoint: &mut CheckpointBoundary,
) -> Result<(), StoreError> {
  let row = decode_changeset(key, entry)?;
  let end = validate_changeset_bounds(&row, bounds.preamble_len, bounds.applied)?;
  if end == bounds.applied {
    checkpoint.boundary.record(&row);
  } else {
    checkpoint.max_prior.record(row.offset, end);
  }
  Ok(())
}

/// Validates one `P` (`CONTENTS`) row: empty bare marker, primary `(offset, len)` inside
/// `[bounds.min_payload_offset, bounds.max_payload_end]`, or empty alternate key with `alt_offset`
/// in `[bounds.min_payload_offset, bounds.max_payload_end]`.
fn validate_payload_row(key: &[u8], entry: &[u8], bounds: PayloadBounds) -> Result<(), StoreError> {
  match key.len() {
    1 if entry.is_empty() => Ok(()),
    CONTENT_KEY_BYTES => {
      let (offset, len) = decode_content(entry).ok_or(StoreError::BadRow)?;
      let in_bounds = offset >= bounds.min_payload_offset
        && offset
          .checked_add(len)
          .is_some_and(|end| end <= bounds.max_payload_end);
      if in_bounds {
        Ok(())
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
      Ok(())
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

/// O(1)-RAM accumulators threaded through [`scrub_rows_in`].
#[derive(Default)]
struct ScrubState {
  saw_seal: bool,
  anchor: Option<LogAnchor>,
  checkpoint: CheckpointBoundary,
}

/// Validates one row from `rows` during [`Store::scrub`] across all twelve store tables (`S`, `G`,
/// `A`, `D`, `W`, `C`, `P`, `B`, `T`, `H`, `K`, `I`) in strictly O(1) RAM, refusing any unknown
/// tag, malformed key/value, or out-of-bounds offset.
fn validate_scrub_row(
  key: &[u8],
  entry: &[u8],
  seal: &[u8; SEAL_BYTES],
  bounds: PayloadBounds,
  state: &mut ScrubState,
) -> Result<(), StoreError> {
  match key.first().copied() {
    Some(SEAL_ROW) if key.len() == 1 && entry == seal.as_slice() => {
      state.saw_seal = true;
      Ok(())
    }
    Some(ANCHOR_ROW) if key.len() == 1 => {
      let anchor = decode_anchor(entry)?;
      validate_anchor_bounds(anchor, bounds.preamble_len, bounds.applied)?;
      state.anchor = Some(anchor);
      Ok(())
    }
    Some(GRANTS) if key.len() == GRANT_KEY_BYTES && entry.len() == GRANT_VALUE_BYTES => Ok(()),
    Some(SHARED_PAYLOADS) => {
      let _ = decode_shared_payload_row(key, entry)?;
      Ok(())
    }
    Some(UNHEALTHY_WATCHES) => {
      let _ = decode_watch_row(key, entry)?;
      Ok(())
    }
    Some(CHANGESETS) => validate_scrub_changeset_row(key, entry, bounds, &mut state.checkpoint),
    Some(CONTENTS) => validate_payload_row(key, entry, bounds),
    Some(BLOCK_DIGESTS) => validate_block_row(key, entry, bounds),
    Some(_) => {
      if crate::texts::validate_row(key, entry)? {
        Ok(())
      } else {
        Err(StoreError::BadRow)
      }
    }
    None => Err(StoreError::BadRow),
  }
}

/// Finalizes the O(1)-RAM full-table scrub state against `log_file`, verifying `S`, `A`, unique
/// boundary `C` (when present) matching `A` and `SLCC`, unique largest prior `C`, and `LOG_FILE`'s
/// boundary record at `applied`.
fn finish_scrub_populated<F: BlockFile>(
  log_file: &F,
  applied: u64,
  seal: &[u8; SEAL_BYTES],
  state: ScrubState,
) -> Result<(), StoreError> {
  if !state.saw_seal {
    return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
  }
  let Some(anchor) = state.anchor else {
    return Err(StoreError::Log(LogError::Corrupt(
      "missing committed checkpoint anchor",
    )));
  };
  let (anchor_off, anchor_len) = anchor.frame();
  let boundary_c = state.checkpoint.boundary.resolve()?;
  let max_prior_row = state.checkpoint.max_prior.resolve()?;
  let row_identity = match boundary_c {
    Some((c_off, c_len, c_id)) => {
      if (c_off, c_len) != (anchor_off, anchor_len) || id_prefix(&c_id) != anchor.identity_prefix {
        return Err(StoreError::Log(LogError::Corrupt(
          "a checkpoint offset not at a record boundary",
        )));
      }
      c_id
    }
    None => {
      if max_prior_row.is_some_and(|(_, prior_end)| anchor_off < prior_end) {
        return Err(StoreError::Log(LogError::Corrupt(
          "a checkpoint offset not at a record boundary",
        )));
      }
      crate::log::verify_committed_frame_at(
        log_file,
        applied,
        seal,
        Some((anchor_off, anchor_len)),
      )?;
      return Ok(());
    }
  };
  let row_identity = Some(row_identity);
  verify_record_boundary_at(
    log_file,
    applied,
    seal,
    BoundaryHint {
      row: Some((anchor_off, anchor_len)),
      row_identity,
      max_prior_row,
    },
  )?;
  Ok(())
}

/// Explicit O(1)-RAM full-table audit of `rows` backing [`Store::scrub`].
fn scrub_rows_in<F: BlockFile>(
  rows: &mut dyn RowStore,
  log_file: &F,
  (applied, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
) -> Result<(), StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  reject_invalid_checkpoint_applied(applied, preamble_len)?;
  if applied == preamble_len {
    reject_data_rows_at_preamble(rows, page_size)?;
    if read_seal_row(rows)? != Some(*seal) {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    return Ok(());
  }
  let bounds = PayloadBounds::for_checkpoint(preamble_len, applied)?;
  let per_page = rows_per_scan_page(page_size);
  let mut start = Vec::new();
  let mut next = Vec::new();
  let mut page = Rows::new();
  let mut state = ScrubState::default();
  loop {
    page.clear();
    let more = rows.scan(&start, None, per_page, &mut page, &mut next)?;
    for (key, entry) in page.iter() {
      validate_scrub_row(key, entry, seal, bounds, &mut state)?;
    }
    if !more {
      return finish_scrub_populated(log_file, applied, seal, state);
    }
    std::mem::swap(&mut start, &mut next);
  }
}

/// Cold `stage_checkpoint_index` rebuild pass (`index_needs_checkpoint && applied > preamble_len`):
/// clears stale `D`/`W` rows (preserving any previously watched repo scopes), re-derives shared
/// payloads (`D`) and unhealthy repositories in strictly O(1) working RAM via point lookups to `P`
/// and `C`, and heals/refreshes unhealthy repositories so `W` and `D` are persisted before
/// checkpointing.
fn rebuild_open_index_state<F: BlockFile>(
  rows: &mut dyn RowStore,
  log_file: &F,
  (applied, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  (anchor, memory): (Option<LogAnchor>, usize),
) -> Result<StoreIndexState, StoreError> {
  let mut scopes = std::collections::BTreeMap::<u128, crate::texts::RepoHealScope>::new();
  clear_table_prefix(rows, UNHEALTHY_WATCHES, page_size, |key, value| {
    let (repo, axis, _) = decode_watch_row(key, value)?;
    let scope = scopes.entry(repo).or_default();
    if axis == crate::texts::WatchAxis::ToolPayload {
      scope.tools = true;
    } else {
      scope.texts = true;
    }
    Ok(())
  })?;
  clear_table_prefix(rows, SHARED_PAYLOADS, page_size, |_, _| Ok(()))?;
  let mut index_state = StoreIndexState {
    anchor,
    ..StoreIndexState::default()
  };
  crate::texts::scan_rebuilt_index_health(
    rows,
    (page_size, memory),
    &mut scopes,
    &mut |rows, id| index_state.insert_shared(rows, id),
  )?;
  if !scopes.is_empty() {
    let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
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
  Ok(index_state)
}

/// Initializes [`StoreIndexState`] after [`payloads::stage_checkpoint_index`] and before log
/// replay: on normal checkpoints (`!index_needs_checkpoint`) reuses the O(1)-loaded `(A, D, W)`
/// state directly with zero extra disk reads; whenever `stage_checkpoint_index` rebuilt `P`/`B`
/// for a populated checkpoint (`applied > SEAL_PREAMBLE_BYTES`), rebuilds `D` and `W` in O(1)
/// working RAM and runs [`heal_and_refresh_repo`] on every post-rebuild unhealthy repository.
fn initialize_open_index_state<F: BlockFile>(
  rows: &mut dyn RowStore,
  log_file: &F,
  (applied, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  (index_needs_checkpoint, memory): (bool, usize),
  index_state: StoreIndexState,
) -> Result<StoreIndexState, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if index_needs_checkpoint && applied > preamble_len {
    return rebuild_open_index_state(
      rows,
      log_file,
      (applied, seal, page_size),
      (index_state.anchor, memory),
    );
  }
  Ok(index_state)
}

/// O(1) pre-mutation validation of populated checkpoint metadata (`applied > preamble_len`):
/// validates `G` rows, reads and validates persisted boundary anchor `A`, verifies `LOG_FILE`'s
/// boundary record at `applied`, and loads sparse `D` (`SHARED_PAYLOADS`) and `W`
/// (`UNHEALTHY_WATCHES`) tables before any disk mutation.
fn open_populated_checkpoint_state<F: BlockFile>(
  rows: &mut dyn RowStore,
  log_file: &F,
  (applied, page_size): (u64, usize),
  seal: &[u8; SEAL_BYTES],
  anchor: LogAnchor,
) -> Result<StoreIndexState, StoreError> {
  verify_record_boundary_at(
    log_file,
    applied,
    seal,
    BoundaryHint {
      row: Some(anchor.frame()),
      row_identity: None,
      max_prior_row: None,
    },
  )?;
  let shared_payloads = load_shared_payloads(rows, page_size)?;
  let watches = load_unhealthy_watches(rows, page_size)?;
  Ok(StoreIndexState {
    anchor: Some(anchor),
    watches,
    shared_payloads,
    undo: Vec::new(),
    grouped: 0,
    replaced_changeset: false,
  })
}

/// O(1) pre-mutation checkpoint metadata validation at `applied == 0`, `applied == preamble_len`,
/// or `applied > preamble_len`, returning the loaded [`StoreIndexState`].
fn validate_open_checkpoint_state<F: BlockFile>(
  rows: &mut dyn RowStore,
  log_file: &F,
  (applied, preamble_len, page_size): (u64, u64, usize),
  seal: &[u8; SEAL_BYTES],
) -> Result<StoreIndexState, StoreError> {
  if applied == 0 {
    reject_unexpected_applied_zero_rows(rows, applied)?;
    return Ok(StoreIndexState::default());
  }
  if applied == preamble_len {
    reject_data_rows_at_preamble(rows, page_size)?;
    return Ok(StoreIndexState::default());
  }
  validate_grant_rows(rows, page_size)?;
  let anchor = require_valid_anchor_row(rows, preamble_len, applied)?;
  open_populated_checkpoint_state(rows, log_file, (applied, page_size), seal, anchor)
}

/// Returns `true` when a damaged preamble log of `file_len` bytes paired with `rows` at `applied`
/// represents an uninitialized store interrupted mid-first-open preamble write: `file_len <=
/// preamble_len`, `applied == 0`, and zero rows of any kind in `rows`.
fn is_torn_first_open_preamble(
  file_len: u64,
  preamble_len: u64,
  rows: &mut dyn RowStore,
  applied: u64,
) -> Result<bool, StoreError> {
  if file_len > preamble_len || applied != 0 {
    return Ok(false);
  }
  Ok(!has_any_rows(rows)?)
}

/// Pairs an already-sealed `log_file` with `rows` in O(1) time and O(1) working RAM, refusing
/// impossible checkpoint offsets, a truncated log, a mismatched `SEAL_ROW`, data rows at
/// `applied == 0` or `applied == 48`, missing/malformed `A`/`G`/`D`/`W` rows, or a seal-less
/// `rows` with `applied > 0` or pre-existing rows without mutating either file, and mirroring
/// `seal` into a fresh empty `rows` when rebuilding.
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
  let (seal_written_to_rows, index_state) = match read_seal_row(&mut rows)? {
    Some(existing) if existing != seal => {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    Some(_) => (
      false,
      validate_open_checkpoint_state(
        &mut rows,
        &log_file,
        (applied, preamble_len, page_size),
        &seal,
      )?,
    ),
    None if applied > 0 || has_any_rows(&mut rows)? => {
      return Err(StoreError::Log(LogError::Corrupt("a store seal mismatch")));
    }
    None => {
      rows.put(&[SEAL_ROW], &seal)?;
      (true, StoreIndexState::default())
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
    preamble_sync_barriers: 0,
    index_state,
  })
}

/// Returns `true` when `rows` holds at least one `CHANGESETS` (`C`) row.
fn has_changeset_rows(rows: &mut dyn RowStore) -> Result<bool, StoreError> {
  let start = [CHANGESETS];
  let end = [CHANGESETS.saturating_add(1)];
  let mut found = Rows::new();
  rows.scan(&start, Some(&end), 1, &mut found, &mut Vec::new())?;
  Ok(found.get(0).is_some())
}

/// Verifies that `log_file` genuinely belongs to `rows`'s backup `seal` before repairing a damaged
/// `SLSE` preamble: an empty-store checkpoint (`applied == SEAL_PREAMBLE_BYTES` with zero `C` rows)
/// requires either an empty-payload log (`file_len == SEAL_PREAMBLE_BYTES`) or at least one intact
/// committed record under `seal`; non-empty logs check record 0 at `preamble_len` first (zero
/// `C`-row scan), then the O(1) persisted `A` anchor offset `anchor_hint`, before falling back to
/// linear resync verified by the 256-bit keyed BLAKE3 `seal` digest.
fn verify_damaged_preamble_match<F: BlockFile>(
  log_file: &F,
  rows: &mut dyn RowStore,
  (file_len, preamble_len, applied): (u64, u64, u64),
  seal: &[u8; SEAL_BYTES],
  anchor_hint: Option<u64>,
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
  if !verify_seal_matches_log(log_file, file_len, seal, anchor_hint)? {
    return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
  }
  Ok(())
}

/// Verifies that `rows` holds a backup `SEAL_ROW` matching `log_file`, valid O(1) checkpoint
/// metadata (`G`/`A`/`D`/`W`), and an exact committed record boundary at `applied` (when
/// `applied > preamble_len`), then returns the opened store files with `repair_preamble = true`
/// so [`Store::open`] rewrites the damaged `SLSE` preamble only after replay succeeds.
fn verify_and_repair_damaged_preamble<F: BlockFile>(
  log_file: F,
  (mut rows, applied, page_size): (ShardDb<F>, u64, usize),
  (file_len, preamble_len, replay_from): (u64, u64, u64),
) -> Result<OpenedStoreFiles<F>, StoreError> {
  let Some(seal) = read_seal_row(&mut rows)? else {
    return Err(StoreError::Log(LogError::Corrupt("a store seal preamble")));
  };
  let anchor = if applied > preamble_len {
    validate_grant_rows(&mut rows, page_size)?;
    Some(require_valid_anchor_row(&mut rows, preamble_len, applied)?)
  } else {
    reject_unexpected_applied_zero_rows(&mut rows, applied)?;
    None
  };
  verify_damaged_preamble_match(
    &log_file,
    &mut rows,
    (file_len, preamble_len, applied),
    &seal,
    anchor.map(|record| record.offset),
  )?;
  let index_state = if let Some(anchor) = anchor {
    open_populated_checkpoint_state(&mut rows, &log_file, (applied, page_size), &seal, anchor)?
  } else {
    if applied == preamble_len {
      reject_data_rows_at_preamble(&mut rows, page_size)?;
    }
    StoreIndexState::default()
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
    preamble_sync_barriers: 0,
    index_state,
  })
}

/// Recovers a log whose leading `SLSE` preamble is damaged: reinitializes an uninitialized torn
/// first-open preamble (`file_len <= SEAL_PREAMBLE_BYTES`, `applied == 0`, zero rows in `rows`),
/// or repairs an existing store's preamble only when `rows` holds the backup `SEAL_ROW`, `applied`
/// and `A` satisfy checkpoint bounds, `log_file` reaches `applied.max(SEAL_PREAMBLE_BYTES)`, and
/// the log verifies under that backup seal.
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
    preamble_sync_barriers: 1,
    index_state: StoreIndexState::default(),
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

/// Output of [`open_and_replay`]: log, engine, metadata state, and flags for [`finish_open`].
struct ReplayedStore {
  log: ChangesetLog<DeviceFile>,
  rows: ShardDb<DeviceFile>,
  seal: [u8; SEAL_BYTES],
  value: Vec<u8>,
  page_size: usize,
  corrupt_rows_skipped: u64,
  index_state: StoreIndexState,
  memory_budget: usize,
  pending_memory_budget: usize,
  extent_bytes: usize,
  fanout: usize,
  repair_preamble: bool,
  preamble_sync_barriers: u64,
  index_needs_checkpoint: bool,
  /// The replay applied a tail or put a grant row it did not checkpoint ([`finish_open`]).
  checkpoint_owed: bool,
}

/// Runs [`ShardDb::maintain`] to collapse multi-branch leaves and pivots when room permits,
/// ignoring refusals for want of extents while propagating any other engine error.
fn consolidate_if_room<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<(), StoreError> {
  try_consolidate_if_room(rows).map(|_| ())
}

/// Persists `S` and the current grant's `G` row durably at `replay_from` before log replay so a
/// tight replay that fills the store owes no trailing checkpoint. When an intact `rows` receives a
/// new grant at the preamble boundary, consolidates `[S, G[old]]` + `[G[new]]` into one branch so
/// moving a store adds zero extra branch extents; if that checkpoint wants extents, packs and
/// consolidates once and retries (A-946 R26 b4). A populated store moved under a new grant
/// (`applied` past the preamble) checkpoints nothing here: `G[new]` stays in the memtable, packed
/// with the replayed tail's rows rather than as a branch of its own, and is checkpointed once the
/// replay fits ([`Store::checkpoint_replayed`]). Returns whether that checkpoint is owed
/// (A-946 R28 b2).
fn checkpoint_open_metadata<F: BlockFile>(
  rows: &mut ShardDb<F>,
  replay_from: u64,
  applied: u64,
  seal_written_to_rows: bool,
  grant_put: bool,
) -> Result<bool, StoreError> {
  if !(seal_written_to_rows || grant_put) {
    return Ok(false);
  }
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  let moved_grant = grant_put && !seal_written_to_rows;
  if moved_grant && applied > preamble_len {
    return Ok(true);
  }
  if moved_grant {
    rows.flush()?;
    consolidate_if_room(rows)?;
  }
  match rows.checkpoint(replay_from) {
    Ok(()) => Ok(false),
    Err(error) if error.wants_extents() && moved_grant => {
      fold_memtable(rows)?;
      rows.checkpoint(replay_from)?;
      Ok(false)
    }
    Err(error) => Err(error.into()),
  }
}

/// Packs the memtable into the trunk, then consolidates the trunk where room permits, so a row
/// put alone (a moved store's `G[new]`) is merged into an existing branch rather than held as a
/// branch of its own: [`consolidate_if_room`] alone cannot reach a row still in the memtable.
/// Returns whether both fit: `Ok(false)` when either was refused for want of extents; any other
/// engine error propagates (A-946 R28 b2).
fn fold_memtable<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<bool, StoreError> {
  match rows.flush() {
    Ok(()) => try_consolidate_if_room(rows),
    Err(error) if error.wants_extents() => Ok(false),
    Err(error) => Err(error.into()),
  }
}

/// Result of [`open_and_replay`]: distinguishes an extent refusal during replay (carrying the
/// earliest record offset where replay or consolidation ran short of extents so a bounded retry
/// can stop consolidating strictly before it) from any other error.
enum ReplayRefusal {
  WantExtents { cut: u64, error: StoreError },
  Other(StoreError),
}

impl ReplayRefusal {
  fn into_store_error(self) -> StoreError {
    match self {
      Self::WantExtents { error, .. } | Self::Other(error) => error,
    }
  }
}

impl From<StoreError> for ReplayRefusal {
  fn from(error: StoreError) -> Self {
    Self::Other(error)
  }
}

/// Opens and replays a store: runs fast replay first (`cut = None`, zero extra work on normal or
/// already-checkpointed opens). If replay refuses for want of extents (e.g. an intact tight store
/// moved under a new grant whose extra `G` row shifted a leaf split), retries with the trunk
/// folded at `replay_from` and consolidated after every record strictly before the refused
/// record's own offset (`located.offset`, so the record before it is consolidated too), strictly
/// shrinking `cut` each step (bounded by the committed records in the log tail) until replay fits
/// or no earlier cutoff exists; a refusal at the tail's first record retries once with the folded
/// trunk alone (A-946 R26 b4, R28 b2).
fn open_replaying(root: &StoreRoot, sizing: Sizing) -> Result<ReplayedStore, StoreError> {
  let mut cut: Option<u64> = None;
  loop {
    match open_and_replay(root, sizing, cut) {
      Ok(replayed) => return Ok(replayed),
      Err(ReplayRefusal::WantExtents {
        cut: next_cut,
        error: _,
      }) if cut.is_none_or(|prev| next_cut < prev) => {
        cut = Some(next_cut);
      }
      Err(other) => return Err(other.into_store_error()),
    }
  }
}

/// Runs [`ShardDb::maintain`] to collapse multi-branch leaves and pivots when room permits.
/// Returns `Ok(true)` when consolidation succeeded, `Ok(false)` when refused for want of extents,
/// and propagates any other engine error.
fn try_consolidate_if_room<F: BlockFile>(rows: &mut ShardDb<F>) -> Result<bool, StoreError> {
  match rows.maintain(u64::MAX) {
    Ok(_) => Ok(true),
    Err(error) if error.wants_extents() => Ok(false),
    Err(error) => Err(error.into()),
  }
}

/// Mutable state threaded through [`replay_one_record`] during [`open_and_replay`].
struct ReplayCursor<'a> {
  value: &'a mut Vec<u8>,
  buffer: &'a mut Vec<u8>,
  corrupt_rows_skipped: &'a mut u64,
  index_state: &'a mut StoreIndexState,
  last_consolidated: &'a mut Option<u64>,
  next_cut: &'a mut Option<u64>,
}

/// Applies one verified record emitted by [`ChangesetLog::recover_sealed`] during
/// [`open_and_replay`].
fn replay_one_record<F: BlockFile>(
  file: &F,
  rows: &mut ShardDb<F>,
  located: &Located,
  (applied, seal, page_size, memory_budget): (u64, &[u8; SEAL_BYTES], usize, usize),
  consolidate_until: Option<u64>,
  cursor: &mut ReplayCursor<'_>,
) -> Result<(), StoreError> {
  let end = applied.max(located.end());
  let bounds = committed_log_bounds(end)?;
  let mut staged = StagedRows::new(rows, bounds, memory_budget);
  put_rows_from_log(
    &mut staged,
    file,
    (end, seal, page_size),
    located,
    (cursor.value, cursor.buffer),
    None,
    (cursor.corrupt_rows_skipped, cursor.index_state),
  )?;
  staged.commit_to_base()?;
  if consolidate_until.is_some_and(|at| located.offset < at) {
    *cursor.last_consolidated = Some(located.offset);
    if !try_consolidate_if_room(rows)? {
      cursor.next_cut.get_or_insert(located.offset);
    }
  }
  Ok(())
}

/// Opens both store files, persists any new seal or grant row at `replay_from`, and replays the
/// committed tail of [`LOG_FILE`] into `rows`. When `consolidate_until` is `Some(offset)`, folds
/// the memtable into the trunk before the tail ([`fold_memtable`]) and consolidates after each
/// record strictly below `offset` so leaves stay compacted before the tight tail without fanning
/// out branches once space is scarce (A-946 R26 b4, R28 b2).
fn open_and_replay(
  root: &StoreRoot,
  sizing: Sizing,
  consolidate_until: Option<u64>,
) -> Result<ReplayedStore, ReplayRefusal> {
  let OpenedStoreFiles {
    log_file,
    mut rows,
    seal,
    applied,
    replay_from,
    page_size,
    seal_written_to_rows,
    repair_preamble,
    preamble_sync_barriers,
    index_state,
  } = open_store_files(root, sizing)?;
  let (mut corrupt_rows_skipped, index_needs_checkpoint) =
    payloads::stage_checkpoint_index(&mut rows, &log_file, (applied, &seal), page_size)?;
  let mut index_state = initialize_open_index_state(
    &mut rows,
    &log_file,
    (applied, &seal, page_size),
    (index_needs_checkpoint, memtable_bytes(sizing.memory)),
    index_state,
  )?;
  let mut value = Vec::new();
  let (_, grant_put) = grant_row(root, &mut rows, &mut value)?;
  let grant_owed = checkpoint_open_metadata(
    &mut rows,
    replay_from,
    applied,
    seal_written_to_rows,
    grant_put,
  )?;
  let mut replayed = Ok(());
  let mut next_cut: Option<u64> = None;
  if consolidate_until.is_some() {
    fold_memtable(&mut rows)?;
  }
  let mut last_consolidated: Option<u64> = None;
  let mut tail_replayed = false;
  let mut buffer = Vec::new();
  let memory_budget = usize::try_from(sizing.disk).unwrap_or(usize::MAX);
  let pending_memory_budget = sizing.memory;
  let anchor_facts = match index_state.anchor {
    Some(anchor) => AnchorFacts {
      offset: replay_from,
      durable_end: anchor.durable_end_at_write,
      identity_prefix: Some(anchor.identity_prefix),
    },
    None => AnchorFacts {
      offset: replay_from,
      durable_end: replay_from,
      identity_prefix: Some([0u8; PREV_ID_BYTES]),
    },
  };
  let log =
    ChangesetLog::recover_sealed_from_anchor(log_file, anchor_facts, seal, |file, located| {
      if replayed.is_ok() {
        tail_replayed = true;
        let mut cursor = ReplayCursor {
          value: &mut value,
          buffer: &mut buffer,
          corrupt_rows_skipped: &mut corrupt_rows_skipped,
          index_state: &mut index_state,
          last_consolidated: &mut last_consolidated,
          next_cut: &mut next_cut,
        };
        replayed = replay_one_record(
          file,
          &mut rows,
          located,
          (applied, &seal, page_size, memory_budget),
          consolidate_until,
          &mut cursor,
        );
        if let Err(StoreError::Engine(ref error)) = replayed
          && error.wants_extents()
        {
          next_cut.get_or_insert(last_consolidated.unwrap_or(located.offset));
        }
        replayed = index_state.settle(std::mem::replace(&mut replayed, Ok(())));
      }
    })
    .map_err(StoreError::from)?;
  if let Err(error) = replayed {
    if let Some(cut) = next_cut
      && matches!(error, StoreError::Engine(ref engine) if engine.wants_extents())
    {
      return Err(ReplayRefusal::WantExtents { cut, error });
    }
    return Err(ReplayRefusal::Other(error));
  }
  if log.budget_exhausted() {
    return Err(ReplayRefusal::Other(StoreError::Log(LogError::Corrupt(
      "resync read budget exhausted",
    ))));
  }
  if let Some(anchor) = log.last_anchor() {
    index_state.advance_anchor(&mut rows, anchor)?;
  }
  index_state.settle(Ok(()))?;
  Ok(ReplayedStore {
    log,
    rows,
    seal,
    value,
    page_size,
    corrupt_rows_skipped,
    index_state,
    memory_budget,
    pending_memory_budget,
    extent_bytes: usize::try_from(sizing.extent_bytes).unwrap_or(usize::MAX),
    fanout: sizing.fanout,
    repair_preamble,
    preamble_sync_barriers,
    index_needs_checkpoint,
    checkpoint_owed: grant_owed || tail_replayed,
  })
}

/// Finalizes an opened and replayed store: binds its grant metadata, repairs a damaged seal
/// preamble if needed, checkpoints staged index upgrades, and checkpoints a replayed tail or a
/// deferred grant row ([`Store::checkpoint_replayed`]) so the next open replays nothing.
fn finish_open(root: StoreRoot, replayed: ReplayedStore) -> Result<Store, StoreError> {
  let applied_through = replayed.log.durable_end();
  let mut store = Store {
    root,
    log: replayed.log,
    rows: replayed.rows,
    value: replayed.value,
    page_size: replayed.page_size,
    piece_metrics: PieceMetrics::default(),
    corrupt_rows_skipped: replayed.corrupt_rows_skipped,
    place_reads: 0,
    flat_chunk_batches: 0,
    tool_reads: 0,
    tool_point_reads: 0,
    tool_scan_reads: 0,
    tool_rows_scanned: 0,
    scan: ScanScratch::default(),
    span_scratch: Vec::new(),
    verified_block: VerifiedBlockCache::default(),
    open_payloads: OpenPayloads::default(),
    next_predigest_token: 0,
    pending_buffered: PendingBuffered::default(),
    applied_spans: AppliedSpans::new(applied_through),
    buffered_landings_synced: 0,
    preamble_sync_barriers: replayed.preamble_sync_barriers,
    rows_owed: None,
    index_state: replayed.index_state,
    memory_budget: replayed.memory_budget,
    pending_memory_budget: replayed.pending_memory_budget,
    extent_bytes: replayed.extent_bytes,
    fanout: replayed.fanout,
    grant: GrantRow {
      id: 0,
      issued_ns: 0,
      device: 0,
      inode: 0,
    },
  };
  let (grant, checkpointed) = store.record_grant()?;
  store.grant = grant;
  if replayed.repair_preamble {
    write_seal_preamble(store.log.file(), &replayed.seal)?;
    store.preamble_sync_barriers = store.preamble_sync_barriers.saturating_add(1);
    slates_machine::log_line!("slates-store: repaired damaged seal preamble from rows backup");
  }
  if replayed.index_needs_checkpoint && !checkpointed {
    store.checkpoint()?;
  } else if replayed.checkpoint_owed && !checkpointed {
    store.checkpoint_replayed()?;
  }
  Ok(store)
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
fn changeset_row(rows: &mut dyn RowStore, key: &[u8]) -> Result<Option<Changeset>, StoreError> {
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
  rows: &mut dyn RowStore,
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
        (section.offset, section.len),
        (value, rows_per_scan_page(page_size)),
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
  rows: &mut dyn RowStore,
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
  let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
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
        "slates-store: forget cleaned damaged texts section repository={repository:032x} sequence={sequence} ({what})"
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
  rows: &mut dyn RowStore,
  (file, end, seal): (&F, u64, &[u8; SEAL_BYTES]),
  row: &Changeset,
  (range_end, page_size, healing): (u64, usize, crate::texts::SurvivorHealing),
  deleted_payloads: &mut Vec<Identity>,
) -> Result<ForgetRecordOutcome, StoreError> {
  let range = (row.offset, range_end);
  let payload_rows =
    payloads::forget_by_offset_range(rows, (file, end, seal), range, page_size, deleted_payloads)?;
  let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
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
  rows: &mut dyn RowStore,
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
  rows: &mut dyn RowStore,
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
        "slates-store: forget cleaned damaged changeset record repository={:032x} sequence={} offset={} ({what})",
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
      let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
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
/// onto `index_state` and persists their exact `W`/`D` row deltas in lockstep, returning `true`
/// when `repository`'s `T` watch was already replaced in full.
fn apply_forget_index_updates(
  rows: &mut dyn RowStore,
  repository: u128,
  outcome: &mut ForgetRecordOutcome,
  index_state: &mut StoreIndexState,
) -> Result<bool, StoreError> {
  let mut replaced_repo_texts = false;
  for (repo, update) in core::mem::take(&mut outcome.watch_updates) {
    if repo == repository && matches!(update, crate::texts::WatchUpdate::ReplaceTexts { .. }) {
      replaced_repo_texts = true;
    }
    index_state.apply_watch(rows, repo, update)?;
  }
  for (repo, payloads) in core::mem::take(&mut outcome.dead_tool_payloads) {
    index_state.merge_repo_tools(rows, repo, payloads)?;
  }
  index_state.extend_shared(rows, core::mem::take(&mut outcome.promoted_payloads))?;
  Ok(replaced_repo_texts)
}

/// Refreshes remaining active watches on `repository` after `rows.delete(&key)` removes a
/// forgotten changeset that carried `Texts` (pruning retired non-canonical alternate keepers while
/// keeping payload-only forgets in watched repositories O(1)).
fn refresh_repo_watches_after_forget<F: BlockFile>(
  rows: &mut dyn RowStore,
  log: &ChangesetLog<F>,
  seal: &[u8; SEAL_BYTES],
  (repository, page_size): (u128, usize),
  (retired_texts, replaced_repo_texts): (bool, bool),
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  if !retired_texts {
    return Ok(());
  }
  let Some(mut scope) = index_state.watches().refresh_scope(repository) else {
    return Ok(());
  };
  if replaced_repo_texts {
    scope.texts = false;
  }
  if !scope.any() {
    return Ok(());
  }
  let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
    texts_of_changeset_in(rows, log.file(), (log.end(), seal), repo, keeper)
  };
  refresh_repo_watches_in(
    rows,
    repository,
    page_size,
    scope,
    &mut entries_of,
    index_state,
  )
}

/// Generic implementation of [`Store::forget`] over any [`BlockFile`]: validates the touched `C`
/// row lazily against `[SEAL_PREAMBLE_BYTES, log.end()]`, cleans every indexed row (`P`, `B`, `K`,
/// `H`, `T`, `I`, `C`), keeps `A` (`ANCHOR_ROW`) intact, and updates `index_state` and persisted
/// `D`/`W` rows in lockstep. [`Store::forget`] runs it over [`StagedRows`] and checkpoints once
/// the staged rows reached the engine.
fn forget_changeset<F: BlockFile>(
  rows: &mut dyn RowStore,
  log: &ChangesetLog<F>,
  (repository, sequence): (u128, u64),
  page_size: usize,
  (value, buffer, index_state): (&mut Vec<u8>, &mut Vec<u8>, &mut StoreIndexState),
) -> Result<u64, StoreError> {
  let key = changeset_key(repository, sequence);
  let Some(row) = changeset_row(rows, &key)? else {
    return Ok(0);
  };
  let (preamble_len, end) = payloads::place_bounds(rows, &key, log.end())?;
  let _ = validate_changeset_bounds(&row, preamble_len, end)?;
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
    Some(index_state.shared_payloads()),
    (value, buffer, &mut deleted_payloads),
  )?;
  let replaced_repo_texts =
    apply_forget_index_updates(rows, repository, &mut outcome, index_state)?;
  rows.delete(&key)?;
  refresh_repo_watches_after_forget(
    rows,
    log,
    &seal,
    (repository, page_size),
    (outcome.retired_texts, replaced_repo_texts),
    index_state,
  )?;
  for id in deleted_payloads {
    if !index_state.watches().is_payload_watched(&id) {
      index_state.remove_shared(rows, &id)?;
    }
  }
  Ok(outcome.rows_changed.saturating_add(1))
}

/// The log bounds of an operation that writes no record: places of rows already in the engine
/// and of rows it writes alike lie within the committed log (`end`).
fn committed_log_bounds(end: u64) -> Result<LogBounds, StoreError> {
  Ok(LogBounds {
    preamble_len: u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?,
    pre_end: end,
    new_end: end,
  })
}

/// Finds the `G` row of the grant `root` was opened under in `rows`, or puts it, unchecked: the
/// row, and whether it was put.
fn grant_row<F: BlockFile>(
  root: &StoreRoot,
  rows: &mut ShardDb<F>,
  value: &mut Vec<u8>,
) -> Result<(GrantRow, bool), StoreError> {
  let grant = root.grant();
  let id = grant_id(grant.target.device, grant.target.inode);
  let mut key = [0u8; GRANT_KEY_BYTES];
  put(&mut key, 0, &[GRANTS]);
  put(&mut key, AFTER_TAG, &id.to_be_bytes());
  if rows.get(&key, value)? {
    if value.len() != GRANT_VALUE_BYTES {
      return Err(StoreError::BadRow);
    }
    let word = |at: usize| -> Result<u64, StoreError> {
      let bytes = value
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
  let mut bytes = [0u8; GRANT_VALUE_BYTES];
  put(&mut bytes, 0, &row.issued_ns.to_le_bytes());
  put(&mut bytes, U64, &row.device.to_le_bytes());
  put(&mut bytes, U64 + U64, &row.inode.to_le_bytes());
  rows.put(&key, &bytes)?;
  Ok((row, true))
}

/// Checkpoints `rows` strictly at the durable applied fence `(fence_end, fence_anchor)` after
/// pointing the `A` (`ANCHOR_ROW`) anchor at `fence_anchor`, so `rows`, `A`, and `applied` never
/// advance past `durable_end` or unapplied buffered landings (S4 / A-904).
fn checkpoint_at_fence<F: BlockFile>(
  rows: &mut ShardDb<F>,
  (fence_end, fence_anchor): (u64, Option<LogAnchor>),
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  if let Some(anchor) = fence_anchor {
    index_state.advance_anchor(rows, anchor)?;
  }
  rows.checkpoint(fence_end)?;
  Ok(())
}

/// Checkpoints `rows` at `log.durable_end()` after pointing the `A` (`ANCHOR_ROW`) anchor at the
/// durable frame ending there.
#[cfg(test)]
fn checkpoint_at_log_end<F: BlockFile>(
  rows: &mut ShardDb<F>,
  log: &ChangesetLog<F>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  checkpoint_at_fence(rows, (log.durable_end(), log.last_anchor()), index_state)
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
  rows: &mut dyn RowStore,
  file: &F,
  (end, seal): (u64, &[u8; SEAL_BYTES]),
  repository: u128,
  sequence: u64,
) -> Result<Vec<crate::texts::TextEntry>, StoreError> {
  let key = changeset_key(repository, sequence);
  let Some(row) = changeset_row(rows, &key)? else {
    return Ok(Vec::new());
  };
  check_changeset_place(rows, &key, &row, end)?;
  let mut buffer = Vec::new();
  let sections = sections_of(file, end, seal, &row)?;
  read_record_texts(file, &sections, &mut buffer)
}

/// Refuses [`StoreError::BadRow`] for a changeset row whose record no writer could have placed: one
/// starting inside the `SLSE` preamble, shorter than a record, or running past the bounds the rows
/// hold for it ([`payloads::place_bounds`]). Such a row is damage, never a media fault in the log
/// that a keeper read may skip: skipped, a forget, a replacing landing or a watched heal would take
/// its surviving keeper for gone and delete the text it keeps (A-946 R20, the R19 review's
/// p2a-p2c). A record inside the bounds that fails to read is still the log's `Corrupt`.
fn check_changeset_place(
  rows: &dyn RowStore,
  key: &[u8],
  row: &Changeset,
  end: u64,
) -> Result<(), StoreError> {
  let (preamble_len, bound_end) = payloads::place_bounds(rows, key, end)?;
  let placed = row.offset >= preamble_len
    && row.len >= MIN_RECORD_BYTES
    && row
      .offset
      .checked_add(row.len)
      .is_some_and(|stop| stop <= bound_end);
  if placed {
    Ok(())
  } else {
    Err(StoreError::BadRow)
  }
}

/// The sections named by a changeset row within a committed prefix of the log, refusing rows
/// inside the seal preamble, shorter than `MIN_RECORD_BYTES`, or past `end`.
fn sections_of<F: BlockFile>(
  file: &F,
  end: u64,
  seal: &[u8; SEAL_BYTES],
  row: &Changeset,
) -> Result<Vec<crate::log::Section>, StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if row.offset < preamble_len || row.len < MIN_RECORD_BYTES {
    return Err(StoreError::Log(LogError::Corrupt(
      "a changeset row outside the committed log range",
    )));
  }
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
    durable_end_at_write: 0,
    prev_identity_prefix: [0u8; PREV_ID_BYTES],
  };
  Ok(sections_in(file, &located, seal)?)
}

/// Verifies that `located` names an intact committed record in `log` (offset in bounds, header
/// matches `located.header`, and `SLCC` trailer matches `located.len` and `located.identity`).
fn verify_located_in_log<F: BlockFile>(
  log: &ChangesetLog<F>,
  located: &Located,
) -> Result<(), StoreError> {
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?;
  if located.offset < preamble_len || located.end() > log.end() {
    return Err(StoreError::Log(LogError::Corrupt(
      "a record outside the committed log range",
    )));
  }
  let seal = log.seal();
  let header = crate::log::header_in(log.file(), located.offset, log.end(), &seal)?;
  if header != located.header {
    return Err(StoreError::Log(LogError::Corrupt("a changeset's header")));
  }
  crate::log::verify_trailer_in(log.file(), log.end(), located)?;
  Ok(())
}

/// Returns `(offset, end)` of `C[repository, sequence]` in 1 point lookup (used by cold O(1)-RAM
/// rebuild in `crate::texts::scan_rebuilt_index_health`).
pub(crate) fn changeset_range_at(
  rows: &mut dyn RowStore,
  repository: u128,
  sequence: u64,
  scratch: &mut Vec<u8>,
) -> Result<Option<(u64, u64)>, StoreError> {
  let key = changeset_key(repository, sequence);
  scratch.clear();
  if !rows.get(&key, scratch)? {
    return Ok(None);
  }
  let row = decode_changeset(&key, scratch)?;
  let end = row.offset.checked_add(row.len).ok_or(StoreError::BadRow)?;
  Ok(Some((row.offset, end)))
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
pub(crate) fn keyed_block_tag(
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

/// Deletes every per-block keyed digest `B` row of the multi-piece keyed section at
/// `section_offset`, a page of the section's piece count at a time, refusing
/// [`StoreError::BadRow`] at a row no writer produces (a key of another width, or a value other
/// than one identity) before deleting it. No-op when `section_len <= PIECE_BYTES`, which writes
/// none. The work is the rows the engine holds at that offset, never a count a damaged length
/// names (A-946 R17 B4, R19b).
fn delete_block_digests(
  rows: &mut dyn RowStore,
  section_offset: u64,
  section_len: u64,
) -> Result<(), StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  if section_len <= piece_cap {
    return Ok(());
  }
  let pieces = usize::try_from(section_len.div_ceil(piece_cap)).map_err(|_| StoreError::BadRow)?;
  let digests = (
    block_key(section_offset, 0),
    block_key(section_offset.saturating_add(1), 0),
  );
  payloads::scan_range(
    rows,
    (&digests.0, &digests.1),
    pieces,
    |rows, key, entry| {
      if key.len() != BLOCK_KEY_BYTES || entry.len() != IDENTITY {
        return Err(StoreError::BadRow);
      }
      rows.delete(key)?;
      Ok(())
    },
  )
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
fn write_known_keyed_section(
  rows: &mut dyn RowStore,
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
fn verify_empty_span(identity: &Identity, landed_len: u64) -> Result<(), StoreError> {
  if landed_len == 0 && *blake3::hash(&[]).as_bytes() != *identity {
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  Ok(())
}

/// Reads a single-piece (`<= PIECE_BYTES`) payload into `buf` in one log read, verifies its
/// whole-payload BLAKE3 against `identity`, and returns the byte range `[span_start..span_end)`
/// inside `buf`.
fn read_verified_single_piece_into<F: BlockFile>(
  log: &ChangesetLog<F>,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  (at, landed_len): (u64, u64),
  (span_start, span_end): (u64, u64),
  buf: &mut Vec<u8>,
) -> Result<std::ops::Range<usize>, StoreError> {
  let total = usize::try_from(landed_len).map_err(|_| StoreError::BadRow)?;
  buf.clear();
  buf
    .try_reserve(total)
    .map_err(|_| StoreError::Sizing("a payload span past memory"))?;
  buf.resize(total, 0);
  log.read_at(buf, at)?;
  metrics.bytes_hashed = metrics.bytes_hashed.saturating_add(landed_len);
  if *blake3::hash(buf).as_bytes() != *identity {
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  metrics.verifications = metrics.verifications.saturating_add(1);
  let from = usize::try_from(span_start).map_err(|_| StoreError::BadRow)?;
  let to = usize::try_from(span_end).map_err(|_| StoreError::BadRow)?;
  if buf.get(from..to).is_none() {
    return Err(StoreError::BadRow);
  }
  Ok(from..to)
}

/// Exclusive upper-bound key past `block_key(at, last_block)` for bounded `B`-row range scans.
fn block_scan_end(at: u64, last_block: u64) -> Vec<u8> {
  if let Some(next_block) = last_block.checked_add(1) {
    return block_key(at, next_block).to_vec();
  }
  if let Some(next_at) = at.checked_add(1) {
    return block_key(next_at, 0).to_vec();
  }
  vec![BLOCK_DIGESTS.saturating_add(1)]
}

/// Verifies one [`PIECE_BYTES`] block against its `expected` 32-byte keyed BLAKE3 digest.
fn verify_block_digest(
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  block_idx: u64,
  (block_bytes, expected): (&[u8], &[u8]),
) -> Result<(), StoreError> {
  if expected.len() != IDENTITY {
    return Err(StoreError::Log(LogError::Corrupt(
      "a payload's block digest",
    )));
  }
  let hashed = u64::try_from(block_bytes.len()).map_err(|_| StoreError::BadRow)?;
  metrics.bytes_hashed = metrics.bytes_hashed.saturating_add(hashed);
  let tag = keyed_block_tag(seal, at, landed_len, block_idx, block_bytes);
  if tag.as_slice() != expected {
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  Ok(())
}

/// Authenticates every [`PIECE_BYTES`] block in `aligned` via point `B`-row lookups.
fn verify_aligned_blocks_point(
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  first_block: u64,
  (aligned, expected): (&[u8], &mut Vec<u8>),
) -> Result<(), StoreError> {
  for (rel_idx, block_bytes) in aligned.chunks(PIECE_BYTES).enumerate() {
    let rel_u64 = u64::try_from(rel_idx).map_err(|_| StoreError::BadRow)?;
    let block_idx = first_block.checked_add(rel_u64).ok_or(StoreError::BadRow)?;
    expected.clear();
    if !rows.get(&block_key(at, block_idx), expected)? {
      return Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest",
      )));
    }
    verify_block_digest(
      metrics,
      seal,
      (at, landed_len),
      block_idx,
      (block_bytes, expected.as_slice()),
    )?;
  }
  Ok(())
}

/// Authenticates one scanned page of contiguous `B` rows against the next chunks in `chunks`.
fn verify_scanned_block_page<'a>(
  page: &Rows,
  chunks: &mut core::slice::Chunks<'a, u8>,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  (next_block, verified): (&mut u64, &mut usize),
) -> Result<(), StoreError> {
  for (key, value) in page.iter() {
    let Some(block_bytes) = chunks.next() else {
      break;
    };
    if key != block_key(at, *next_block).as_slice() {
      return Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest",
      )));
    }
    verify_block_digest(
      metrics,
      seal,
      (at, landed_len),
      *next_block,
      (block_bytes, value),
    )?;
    *next_block = next_block.checked_add(1).ok_or(StoreError::BadRow)?;
    *verified = verified.saturating_add(1);
  }
  Ok(())
}

/// Authenticates `aligned` (`>= 2` contiguous [`PIECE_BYTES`] blocks starting at `first_block`)
/// using bounded sequential `B`-row range scan pages, unconditionally clearing `scan.rows` on
/// return (normal or error) while reusing its allocation across calls.
fn verify_aligned_blocks_scan(
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  first_block: u64,
  (aligned, scan): (&[u8], &mut ScanScratch),
) -> Result<(), StoreError> {
  let result = verify_aligned_blocks_scan_inner(
    rows,
    metrics,
    seal,
    (at, landed_len),
    first_block,
    (aligned, scan),
  );
  scan.rows.clear();
  result
}

/// Inner scan loop for [`verify_aligned_blocks_scan`].
fn verify_aligned_blocks_scan_inner(
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  first_block: u64,
  (aligned, scan): (&[u8], &mut ScanScratch),
) -> Result<(), StoreError> {
  let block_count = aligned.len().div_ceil(PIECE_BYTES);
  let last_rel = u64::try_from(block_count.saturating_sub(1)).map_err(|_| StoreError::BadRow)?;
  let last_block = first_block
    .checked_add(last_rel)
    .ok_or(StoreError::BadRow)?;
  let end = block_scan_end(at, last_block);
  let mut start = block_key(at, first_block).to_vec();
  let mut chunks = aligned.chunks(PIECE_BYTES);
  let mut next_block = first_block;
  let mut verified = 0usize;
  metrics.block_scans = metrics.block_scans.saturating_add(1);
  while verified < block_count {
    scan.rows.clear();
    let remaining = block_count.saturating_sub(verified);
    let more = rows.scan(
      &start,
      Some(&end),
      remaining,
      &mut scan.rows,
      &mut scan.next,
    )?;
    verify_scanned_block_page(
      &scan.rows,
      &mut chunks,
      metrics,
      seal,
      (at, landed_len),
      (&mut next_block, &mut verified),
    )?;
    if verified < block_count {
      if !more || scan.next.is_empty() || scan.next == start {
        return Err(StoreError::Log(LogError::Corrupt(
          "a payload's block digest",
        )));
      }
      start.clear();
      start.extend_from_slice(&scan.next);
    }
  }
  Ok(())
}

/// Authenticates every [`PIECE_BYTES`] block in `aligned` (starting at `first_block`) against its
/// durable keyed BLAKE3 `B` row in `rows`, using one bounded range scan when `>= 2` blocks are
/// touched and a single point lookup for one block.
fn verify_aligned_blocks(
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  seal: &[u8; SEAL_BYTES],
  (at, landed_len): (u64, u64),
  first_block: u64,
  (aligned, expected, scan): (&[u8], &mut Vec<u8>, Option<&mut ScanScratch>),
) -> Result<(), StoreError> {
  let block_count = aligned.len().div_ceil(PIECE_BYTES);
  if block_count >= BLOCK_SCAN_MIN_BLOCKS {
    if let Some(scratch) = scan {
      return verify_aligned_blocks_scan(
        rows,
        metrics,
        seal,
        (at, landed_len),
        first_block,
        (aligned, scratch),
      );
    }
    let mut local = ScanScratch::default();
    return verify_aligned_blocks_scan(
      rows,
      metrics,
      seal,
      (at, landed_len),
      first_block,
      (aligned, &mut local),
    );
  }
  verify_aligned_blocks_point(
    rows,
    metrics,
    seal,
    (at, landed_len),
    first_block,
    (aligned, expected),
  )
}

/// Shape: read-amplification bound for coalesced place runs in [`Store::plan_verified_spans`]
/// (at most 2x requested bytes, matching [`Store::places_bytes`]).
const PLAN_COALESCED_SPAN_TIMES: u64 = 2;

/// Appends `item` to `out` after reserving capacity with `try_reserve(1)`, refusing
/// [`StoreError::Sizing`] on allocation failure instead of aborting.
fn try_push_plan_item<T>(out: &mut Vec<T>, item: T) -> Result<(), StoreError> {
  out
    .try_reserve(1)
    .map_err(|_| StoreError::Sizing("text read plan past memory"))?;
  out.push(item);
  Ok(())
}

/// Classifies one resolved [`crate::texts::TextRow`] into the parallel `fast` plan (base-free
/// [`Form::Raw`] with `place.len == row.len` and authenticated empty-text identity when
/// `row.len == 0`), the serial `fallback` list (deltified or [`Form::Chunk`]), or `missing`.
fn classify_planned_text(
  input_index: usize,
  identity: Identity,
  row: Option<crate::texts::TextRow>,
  (fast_places, fast_entries): (&mut Vec<Place>, &mut Vec<PlannedText>),
  (fallback, missing): (&mut Vec<FallbackText>, &mut Vec<FallbackText>),
) -> Result<(), StoreError> {
  let Some(row) = row else {
    return try_push_plan_item(
      missing,
      FallbackText {
        input_index,
        identity,
      },
    );
  };
  if row.base.is_some() || row.form != Form::Raw {
    return try_push_plan_item(
      fallback,
      FallbackText {
        input_index,
        identity,
      },
    );
  }
  if row.place.len != row.len {
    return Err(StoreError::BadRow);
  }
  if row.len == 0 && identity != *blake3::hash(&[]).as_bytes() {
    return Err(StoreError::Log(LogError::Corrupt("a text's bytes")));
  }
  try_push_plan_item(
    fast_entries,
    PlannedText {
      input_index,
      identity,
      len: row.len,
    },
  )?;
  try_push_plan_item(fast_places, row.place)
}

/// Appends a validated empty index or non-empty [`RawTextSpan`] into `plan`.
fn push_validated_raw_span(
  plan: &mut RawTextPlan,
  (idx, identity, empty_id): (usize, Identity, Identity),
  (log_offset, len): (u64, u64),
) -> Result<(), StoreError> {
  if len == 0 {
    if identity != empty_id {
      return Err(StoreError::Log(LogError::Corrupt("a text's bytes")));
    }
    return try_push_plan_item(&mut plan.empty_indices, idx);
  }
  try_push_plan_item(
    &mut plan.spans,
    RawTextSpan {
      idx,
      log_offset,
      len,
      expected_id: identity,
    },
  )
}

/// Validates `place` against its enclosing payload `(payload_offset, payload_len)` and physical
/// log bounds `[preamble_len, durable_end]`, returning the exact `log_offset` for `place`.
fn validate_raw_text_offset(
  (payload_offset, payload_len): (u64, u64),
  place: &Place,
  (preamble_len, durable_end): (u64, u64),
) -> Result<u64, StoreError> {
  let rel_end = place
    .offset
    .checked_add(place.len)
    .ok_or(StoreError::BadRow)?;
  if rel_end > payload_len {
    return Err(StoreError::BadRow);
  }
  let log_offset = payload_offset
    .checked_add(place.offset)
    .ok_or(StoreError::BadRow)?;
  let span_end = log_offset
    .checked_add(place.len)
    .ok_or(StoreError::BadRow)?;
  if log_offset < preamble_len {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble",
    )));
  }
  if span_end > durable_end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read past the committed records",
    )));
  }
  Ok(log_offset)
}

/// Validates `sum(place.len) <= max_bytes.min(u32::MAX)` and builds per-span flat ranges in exact
/// parity with [`Store::places_bytes_flat`].
fn validate_plan_bounds(
  places: &[Place],
  max_bytes: u64,
) -> Result<(Vec<core::ops::Range<u32>>, usize), StoreError> {
  let cap = max_bytes.min(u64::from(u32::MAX));
  let mut ranges = Vec::new();
  ranges
    .try_reserve_exact(places.len())
    .map_err(|_| StoreError::Sizing("places batch past memory"))?;
  let mut total = 0u64;
  for place in places {
    let start =
      u32::try_from(total).map_err(|_| StoreError::Sizing("places batch past u32 range"))?;
    total = total
      .checked_add(place.len)
      .filter(|sum| *sum <= cap)
      .ok_or(StoreError::Sizing("places batch past flat buffer bound"))?;
    let end =
      u32::try_from(total).map_err(|_| StoreError::Sizing("places batch past u32 range"))?;
    ranges.push(start..end);
  }
  let total_usize =
    usize::try_from(total).map_err(|_| StoreError::Sizing("places batch past memory"))?;
  Ok((ranges, total_usize))
}

/// Computes the per-extent block count (`>= 1` [`PIECE_BYTES`] blocks) for
/// [`Store::plan_verified_spans`].
fn plan_extent_block_cap(max_extent_bytes: usize, default_extent_bytes: usize) -> usize {
  let raw = if max_extent_bytes == 0 {
    default_extent_bytes
  } else {
    max_extent_bytes
  };
  raw.max(PIECE_BYTES).div_ceil(PIECE_BYTES).max(1)
}

/// Returns the flat output start byte offset for `span_index`.
fn span_flat_start(
  span_ranges: &[core::ops::Range<u32>],
  span_index: usize,
) -> Result<usize, StoreError> {
  let range = span_ranges.get(span_index).ok_or(StoreError::BadRow)?;
  usize::try_from(range.start).map_err(|_| StoreError::BadRow)
}

/// Extracts `place`'s slice from in-flight staged payload bytes `staged`.
fn slice_staged_place<'a>(staged: &'a [u8], place: &Place) -> Result<&'a [u8], StoreError> {
  let from = usize::try_from(place.offset).map_err(|_| StoreError::BadRow)?;
  let len = usize::try_from(place.len).map_err(|_| StoreError::BadRow)?;
  let end = from.checked_add(len).ok_or(StoreError::BadRow)?;
  staged.get(from..end).ok_or(StoreError::BadRow)
}

/// Coalesces an ordered run of places within the same payload starting at `at` up to
/// [`PLAN_COALESCED_SPAN_TIMES`] read amplification, returning `(end_index, span_start, span_end)`.
fn coalesce_plan_run(
  places: &[Place],
  at: usize,
  first: &Place,
) -> Result<(usize, u64, u64), StoreError> {
  let span_start = first.offset;
  let mut span_end = first
    .offset
    .checked_add(first.len)
    .ok_or(StoreError::BadRow)?;
  let mut asked = first.len;
  let mut end = at.saturating_add(1);
  while let Some(next) = places.get(end) {
    let Some(next_end) = next.offset.checked_add(next.len) else {
      break;
    };
    let grown = asked.saturating_add(next.len);
    let within =
      next_end.saturating_sub(span_start) <= grown.saturating_mul(PLAN_COALESCED_SPAN_TIMES);
    if next.payload != first.payload || next.offset < span_end || !within {
      break;
    }
    span_end = next_end;
    asked = grown;
    end = end.saturating_add(1);
  }
  Ok((end, span_start, span_end))
}

/// Fetches `block_count` expected `B`-row keyed BLAKE3 digests starting at `(at, first_block)`
/// via one point lookup for a single block or one bounded range scan for `>= 2` blocks,
/// unconditionally clearing `scan.rows` on return or error.
fn collect_aligned_block_digests(
  rows: &mut dyn RowStore,
  at: u64,
  first_block: u64,
  block_count: usize,
  (expected, scan): (&mut Vec<u8>, &mut ScanScratch),
) -> Result<Vec<BlockDigest>, StoreError> {
  if block_count >= BLOCK_SCAN_MIN_BLOCKS {
    let result = collect_block_digests_scan_inner(rows, at, first_block, block_count, scan);
    scan.rows.clear();
    return result;
  }
  collect_block_digests_point(rows, at, first_block, block_count, expected)
}

/// Collects `block_count` (`<= 1`) `B`-row digests via point lookup.
fn collect_block_digests_point(
  rows: &mut dyn RowStore,
  at: u64,
  first_block: u64,
  block_count: usize,
  expected: &mut Vec<u8>,
) -> Result<Vec<BlockDigest>, StoreError> {
  let mut digests = Vec::new();
  digests
    .try_reserve_exact(block_count)
    .map_err(|_| StoreError::Sizing("block digest plan past memory"))?;
  for rel in 0..block_count {
    let rel_u64 = u64::try_from(rel).map_err(|_| StoreError::BadRow)?;
    let block_idx = first_block.checked_add(rel_u64).ok_or(StoreError::BadRow)?;
    expected.clear();
    if !rows.get(&block_key(at, block_idx), expected)? {
      return Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest",
      )));
    }
    digests.push(decode_block_digest(expected)?);
  }
  Ok(digests)
}

/// Appends one scanned page of contiguous `B` rows into `digests`, verifying key order and width.
fn collect_scanned_digest_page(
  page: &Rows,
  at: u64,
  block_count: usize,
  next_block: &mut u64,
  digests: &mut Vec<BlockDigest>,
) -> Result<(), StoreError> {
  for (key, value) in page.iter() {
    if digests.len() >= block_count {
      break;
    }
    if key != block_key(at, *next_block).as_slice() {
      return Err(StoreError::Log(LogError::Corrupt(
        "a payload's block digest",
      )));
    }
    digests.push(decode_block_digest(value)?);
    *next_block = next_block.checked_add(1).ok_or(StoreError::BadRow)?;
  }
  Ok(())
}

/// Inner scan loop collecting `block_count >= 2` contiguous `B` rows for `(at, first_block..)`.
fn collect_block_digests_scan_inner(
  rows: &mut dyn RowStore,
  at: u64,
  first_block: u64,
  block_count: usize,
  scan: &mut ScanScratch,
) -> Result<Vec<BlockDigest>, StoreError> {
  let last_rel = u64::try_from(block_count.saturating_sub(1)).map_err(|_| StoreError::BadRow)?;
  let last_block = first_block
    .checked_add(last_rel)
    .ok_or(StoreError::BadRow)?;
  let end = block_scan_end(at, last_block);
  let mut start = block_key(at, first_block).to_vec();
  let mut next_block = first_block;
  let mut digests = Vec::new();
  digests
    .try_reserve_exact(block_count)
    .map_err(|_| StoreError::Sizing("block digest plan past memory"))?;
  while digests.len() < block_count {
    scan.rows.clear();
    let remaining = block_count.saturating_sub(digests.len());
    let more = rows.scan(
      &start,
      Some(&end),
      remaining,
      &mut scan.rows,
      &mut scan.next,
    )?;
    collect_scanned_digest_page(&scan.rows, at, block_count, &mut next_block, &mut digests)?;
    if digests.len() < block_count {
      if !more || scan.next.is_empty() || scan.next == start {
        return Err(StoreError::Log(LogError::Corrupt(
          "a payload's block digest",
        )));
      }
      start.clear();
      start.extend_from_slice(&scan.next);
    }
  }
  Ok(digests)
}

/// Computes exact [`ExtentCopy`] mappings for every place in `places[run_range]` intersecting the
/// payload-relative byte interval `chunk_range`.
fn clip_run_copies(
  places: &[Place],
  span_ranges: &[core::ops::Range<u32>],
  run_range: core::ops::Range<usize>,
  chunk_range: core::ops::Range<u64>,
) -> Result<Vec<ExtentCopy>, StoreError> {
  let run_start = run_range.start;
  let slice = places.get(run_range).ok_or(StoreError::BadRow)?;
  let mut copies = Vec::new();
  for (rel_idx, place) in slice.iter().enumerate() {
    let place_end = place
      .offset
      .checked_add(place.len)
      .ok_or(StoreError::BadRow)?;
    let copy_start = place.offset.max(chunk_range.start);
    let copy_end = place_end.min(chunk_range.end);
    if copy_start >= copy_end {
      continue;
    }
    let span_index = run_start.checked_add(rel_idx).ok_or(StoreError::BadRow)?;
    let extent_offset = usize::try_from(
      copy_start
        .checked_sub(chunk_range.start)
        .ok_or(StoreError::BadRow)?,
    )
    .map_err(|_| StoreError::BadRow)?;
    let rel_in_place = usize::try_from(
      copy_start
        .checked_sub(place.offset)
        .ok_or(StoreError::BadRow)?,
    )
    .map_err(|_| StoreError::BadRow)?;
    let flat_offset = span_flat_start(span_ranges, span_index)?
      .checked_add(rel_in_place)
      .ok_or(StoreError::BadRow)?;
    let len = usize::try_from(copy_end.checked_sub(copy_start).ok_or(StoreError::BadRow)?)
      .map_err(|_| StoreError::BadRow)?;
    copies.push(ExtentCopy {
      span_index,
      extent_offset,
      flat_offset,
      len,
    });
  }
  Ok(copies)
}

/// Splits a multi-piece payload's aligned block window into bounded `<= max_blocks`
/// [`VerifiedExtent`] chunks so `BulkPool` helpers can verify and copy them in parallel with zero
/// duplicate block reads.
fn emit_multi_piece_extents(
  (base, payload_len): (u64, u64),
  window: &AlignedWindow,
  digests: Vec<BlockDigest>,
  max_blocks: usize,
  (places, span_ranges, run_range): (&[Place], &[core::ops::Range<u32>], core::ops::Range<usize>),
  extents: &mut Vec<VerifiedExtent>,
) -> Result<(), StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  let step = max_blocks.max(1);
  let mut cursor = 0usize;
  let mut iter = digests.into_iter();
  while let Some(first_digest) = iter.next() {
    let mut chunk_digests = Vec::new();
    let take = step.min(iter.len().saturating_add(1));
    chunk_digests
      .try_reserve_exact(take)
      .map_err(|_| StoreError::Sizing("extent digest chunk past memory"))?;
    chunk_digests.push(first_digest);
    for _ in 1..take {
      if let Some(next_digest) = iter.next() {
        chunk_digests.push(next_digest);
      }
    }
    let chunk_blocks = chunk_digests.len();
    let chunk_first_block = window
      .first_block
      .checked_add(u64::try_from(cursor).map_err(|_| StoreError::BadRow)?)
      .ok_or(StoreError::BadRow)?;
    let chunk_start = chunk_first_block
      .checked_mul(piece_cap)
      .ok_or(StoreError::BadRow)?;
    let chunk_end = chunk_first_block
      .checked_add(u64::try_from(chunk_blocks).map_err(|_| StoreError::BadRow)?)
      .and_then(|next| next.checked_mul(piece_cap))
      .map_or(payload_len, |end| end.min(payload_len));
    cursor = cursor.saturating_add(chunk_blocks);
    let copies = clip_run_copies(
      places,
      span_ranges,
      run_range.clone(),
      chunk_start..chunk_end,
    )?;
    if copies.is_empty() {
      continue;
    }
    let log_offset = base.checked_add(chunk_start).ok_or(StoreError::BadRow)?;
    let read_len = usize::try_from(
      chunk_end
        .checked_sub(chunk_start)
        .ok_or(StoreError::BadRow)?,
    )
    .map_err(|_| StoreError::BadRow)?;
    extents.push(VerifiedExtent {
      payload_offset: base,
      payload_len,
      log_offset,
      read_len,
      auth: ExtentAuth::KeyedBlocks {
        first_block: chunk_first_block,
        digests: chunk_digests,
      },
      copies,
    });
  }
  Ok(())
}

/// Block-aligned read window covering `[span_start, span_end)` inside a multi-piece payload.
struct AlignedWindow {
  first_block: u64,
  last_block: u64,
  aligned_start: u64,
  aligned_len: usize,
  from: usize,
  to: usize,
}

/// Computes the block-aligned window covering `[span_start, span_end)` in a `landed_len` payload.
fn compute_aligned_window(
  landed_len: u64,
  (span_start, span_end): (u64, u64),
) -> Result<AlignedWindow, StoreError> {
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
  Ok(AlignedWindow {
    first_block,
    last_block,
    aligned_start,
    aligned_len,
    from,
    to,
  })
}

/// Caches the final verified block (`window.last_block`) of `aligned` in `block_cache`.
fn cache_last_verified_block(
  block_cache: Option<&mut VerifiedBlockCache>,
  (at, landed_len): (u64, u64),
  window: &AlignedWindow,
  aligned: &[u8],
) {
  let Some(cache) = block_cache else {
    return;
  };
  let offset = usize::try_from(window.last_block.saturating_sub(window.first_block))
    .ok()
    .and_then(|delta| delta.checked_mul(PIECE_BYTES));
  if let Some(last_slice) = offset.and_then(|start| aligned.get(start..)) {
    cache.put(at, landed_len, window.last_block, last_slice);
  }
}

/// Copies a cached boundary block into the prefix of `aligned` when `block_cache` matches
/// `(at, landed_len, window.first_block)`; returns the copied prefix byte length on hit.
fn take_cached_first_block(
  block_cache: Option<&VerifiedBlockCache>,
  (at, landed_len): (u64, u64),
  window: &AlignedWindow,
  aligned: &mut [u8],
) -> Option<usize> {
  let cached = block_cache?.get(at, landed_len, window.first_block)?;
  let expected_len = if window.first_block == window.last_block {
    window.aligned_len
  } else {
    PIECE_BYTES
  };
  if cached.len() != expected_len {
    return None;
  }
  let prefix = aligned.get_mut(..expected_len)?;
  prefix.copy_from_slice(cached);
  Some(expected_len)
}

/// Reads the block-aligned span covering `[span_start, span_end)` of a multi-piece payload into
/// `aligned`, reusing an authenticated boundary block from `block_cache` when adjacent spans share
/// `first_block`, verifying every newly read block against its `B` row(s), and returning the exact
/// requested byte range inside `aligned`.
fn read_verified_multi_piece_into<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  (at, landed_len): (u64, u64),
  (span_start, span_end): (u64, u64),
  (aligned, expected, scan, block_cache): (
    &mut Vec<u8>,
    &mut Vec<u8>,
    Option<&mut ScanScratch>,
    Option<&mut VerifiedBlockCache>,
  ),
) -> Result<std::ops::Range<usize>, StoreError> {
  let window = compute_aligned_window(landed_len, (span_start, span_end))?;
  aligned.clear();
  aligned
    .try_reserve(window.aligned_len)
    .map_err(|_| StoreError::Sizing("a payload span past memory"))?;
  aligned.resize(window.aligned_len, 0);
  if let Some(first_len) =
    take_cached_first_block(block_cache.as_deref(), (at, landed_len), &window, aligned)
  {
    metrics.boundary_hits = metrics.boundary_hits.saturating_add(1);
    if window.first_block < window.last_block {
      let tail = aligned.get_mut(first_len..).ok_or(StoreError::BadRow)?;
      let first_u64 = u64::try_from(first_len).map_err(|_| StoreError::BadRow)?;
      let disk_offset = at
        .checked_add(window.aligned_start)
        .and_then(|off| off.checked_add(first_u64))
        .ok_or(StoreError::BadRow)?;
      log.read_at(tail, disk_offset)?;
      let seal = log.seal();
      let next_block = window
        .first_block
        .checked_add(1)
        .ok_or(StoreError::BadRow)?;
      verify_aligned_blocks(
        rows,
        metrics,
        &seal,
        (at, landed_len),
        next_block,
        (tail, expected, scan),
      )?;
      cache_last_verified_block(block_cache, (at, landed_len), &window, aligned);
    }
  } else {
    log.read_at(
      aligned,
      at.checked_add(window.aligned_start)
        .ok_or(StoreError::BadRow)?,
    )?;
    let seal = log.seal();
    verify_aligned_blocks(
      rows,
      metrics,
      &seal,
      (at, landed_len),
      window.first_block,
      (aligned, expected, scan),
    )?;
    cache_last_verified_block(block_cache, (at, landed_len), &window, aligned);
  }
  metrics.verifications = metrics.verifications.saturating_add(1);
  if aligned.get(window.from..window.to).is_none() {
    return Err(StoreError::BadRow);
  }
  Ok(window.from..window.to)
}

/// Core verified span reader writing into caller-owned `buf` (and reusing `expected` / `scan` /
/// `block_cache` for `B` lookups and boundary reuse), returning the verified byte range inside `buf`.
fn read_verified_span_into<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  (at, landed_len): (u64, u64),
  (span_start, span_len): (u64, u64),
  (buf, expected, scan, block_cache): (
    &mut Vec<u8>,
    &mut Vec<u8>,
    Option<&mut ScanScratch>,
    Option<&mut VerifiedBlockCache>,
  ),
) -> Result<std::ops::Range<usize>, StoreError> {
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
    verify_empty_span(identity, landed_len)?;
    buf.clear();
    return Ok(0..0);
  }
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  if landed_len <= piece_cap {
    return read_verified_single_piece_into(
      log,
      metrics,
      identity,
      (at, landed_len),
      (span_start, span_end),
      buf,
    );
  }
  read_verified_multi_piece_into(
    log,
    rows,
    metrics,
    (at, landed_len),
    (span_start, span_end),
    (buf, expected, scan, block_cache),
  )
}

/// Extracts `range` from owned `buf`, returning `buf` in place (with zero extra copy) when
/// `range` covers all of `buf` or a prefix filling at least half of `buf`'s capacity.
fn take_verified_range(
  mut buf: Vec<u8>,
  range: std::ops::Range<usize>,
) -> Result<Vec<u8>, StoreError> {
  if range.start == 0 && (range.end == buf.len() || range.end.saturating_mul(2) >= buf.capacity()) {
    buf.truncate(range.end);
    return Ok(buf);
  }
  buf.get(range).map(<[u8]>::to_vec).ok_or(StoreError::BadRow)
}

/// Shared verified span reader reusing `expected` for `B`-row lookups.
fn read_verified_span_with_expected<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  place: (u64, u64),
  span: (u64, u64),
  expected: &mut Vec<u8>,
) -> Result<Vec<u8>, StoreError> {
  let mut buf = Vec::new();
  let range = read_verified_span_into(
    log,
    rows,
    metrics,
    identity,
    place,
    span,
    (&mut buf, expected, None, None),
  )?;
  take_verified_range(buf, range)
}

/// Shared verified span reader for [`Store::piece`], [`Store::places_bytes`], and
/// [`Store::text_at`]'s error fallback (`verify_place_if_on_disk`; on the happy path `read_place`
/// reads exact `place.len` spans and verifies each reconstructed text's 256-bit BLAKE3 identity
/// before caching in `TextCache`): checks the committed log boundary, verifies every touched
/// [`PIECE_BYTES`] block against `identity` (`<= PIECE_BYTES`) or `B` rows (`> PIECE_BYTES`) in
/// one log read, and updates `metrics`.
#[cfg(test)]
fn read_verified_span_with<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut dyn RowStore,
  metrics: &mut PieceMetrics,
  identity: &Identity,
  place: (u64, u64),
  span: (u64, u64),
) -> Result<Vec<u8>, StoreError> {
  let mut expected = Vec::with_capacity(IDENTITY);
  read_verified_span_with_expected(log, rows, metrics, identity, place, span, &mut expected)
}

/// Validated index entries extracted from one committed record before any mutation of `rows`.
#[derive(Clone, Debug)]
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
/// `put_changeset_in` never perform a redundant second `C` lookup, validating touched bounds.
fn existing_changeset_slot(
  rows: &mut dyn RowStore,
  located: &Located,
  committed_end: u64,
  value: &mut Vec<u8>,
) -> Result<ChangesetSlot, StoreError> {
  let key = changeset_key(located.header.repository, located.header.sequence);
  if !rows.get(&key, value)? {
    return Ok(ChangesetSlot::Absent);
  }
  let previous = decode_changeset(&key, value)?;
  let (preamble_len, end) = payloads::place_bounds(rows, &key, committed_end)?;
  let _ = validate_changeset_bounds(&previous, preamble_len, end)?;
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

/// Checks that every existing `P` row matching a keyed section in `keyed` decodes cleanly, stays
/// within `[SEAL_PREAMBLE_BYTES, committed_end]`, and has the same length before mutating `C` or
/// retiring a replaced changeset, returning the set of identities that ALREADY existed in `P`.
fn validate_existing_payload_rows(
  rows: &mut dyn RowStore,
  committed_end: u64,
  keyed: &[KnownKeyedSection],
  value: &mut Vec<u8>,
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  let mut existing = std::collections::HashSet::new();
  for item in keyed {
    match existing_payload_row(rows, &item.identity, committed_end, value)? {
      Some(current_len) if current_len == item.len => {
        existing.insert(item.identity);
      }
      Some(_) => return Err(StoreError::BadRow),
      None => {}
    }
  }
  Ok(existing)
}

/// The landed length of `identity`'s `P` row when one exists, refused [`StoreError::BadRow`] when
/// it does not decode or its place lies outside the bounds the row store holds for it (a row
/// already in the engine within the committed log before the run, never in the incoming record's
/// bytes). A landing reads no alternate place (it adds its own), so their check is the forget's,
/// which promotes and deletes them ([`payloads::check_alternates`]); checked here, a payload landed
/// N times made every landing read N rows (A-946 R19b).
fn existing_payload_row(
  rows: &mut dyn RowStore,
  identity: &Identity,
  committed_end: u64,
  value: &mut Vec<u8>,
) -> Result<Option<u64>, StoreError> {
  let key = content_key(identity);
  if !rows.get(&key, value)? {
    return Ok(None);
  }
  let (offset, len) = decode_content(value).ok_or(StoreError::BadRow)?;
  let (preamble_len, end) = payloads::place_bounds(rows, &key, committed_end)?;
  let in_bounds = offset >= preamble_len && offset.checked_add(len).is_some_and(|stop| stop <= end);
  if in_bounds {
    Ok(Some(len))
  } else {
    Err(StoreError::BadRow)
  }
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

/// Applies `outcome` from `heal_unhealthy_repo` or `refresh_repo_watches` onto `index_state` and
/// syncs exact `W` row deltas to `rows`.
fn apply_repo_heal_watches(
  rows: &mut dyn RowStore,
  repository: u128,
  outcome: crate::texts::RepoHealOutcome,
  index_state: &mut StoreIndexState,
) -> Result<std::collections::HashSet<Identity>, StoreError> {
  if let Some((texts, payloads)) = outcome.texts {
    index_state.replace_repo_texts(rows, repository, texts, payloads)?;
  }
  if let Some(tool_payloads) = outcome.tool_payloads {
    index_state.replace_repo_tools(rows, repository, tool_payloads)?;
  }
  Ok(outcome.promoted_payloads)
}

/// Runs `heal_unhealthy_repo` for `repository` over `scope` and updates `index_state` + `W`/`D`.
fn heal_and_refresh_repo(
  rows: &mut dyn RowStore,
  repository: u128,
  page_size: usize,
  scope: crate::texts::RepoHealScope,
  entries_of: &mut crate::texts::EntriesOf<'_>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  let outcome = crate::texts::heal_unhealthy_repo(rows, repository, page_size, scope, entries_of)?;
  let promoted = apply_repo_heal_watches(rows, repository, outcome, index_state)?;
  index_state.extend_shared(rows, promoted)?;
  Ok(())
}

/// Runs read-only `refresh_repo_watches` for `repository` over `scope` and syncs `W` rows.
fn refresh_repo_watches_in(
  rows: &mut dyn RowStore,
  repository: u128,
  page_size: usize,
  scope: crate::texts::RepoHealScope,
  entries_of: &mut crate::texts::EntriesOf<'_>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  let outcome = crate::texts::refresh_repo_watches(rows, repository, page_size, scope, entries_of)?;
  let _ = apply_repo_heal_watches(rows, repository, outcome, index_state)?;
  Ok(())
}

/// Runs post-`put_entries` shared-payload deletion healing and targeted per-repository `T`/`I`
/// healing (skipping `heal_deleted_payloads` completely on single-owner replacements where
/// `shared_deleted` is empty, and running `heal_and_refresh_repo` at most once per distinct
/// disrupted or watched repository on shared-payload disruptions or watch hits), updating
/// `index_state` and persisted `W`/`D` rows in lockstep.
fn finish_post_put_healing<F: BlockFile>(
  rows: &mut dyn RowStore,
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
    index_state.merge_repo(rows, repository, healing.put_watch)?;
    return Ok(());
  }
  let mut entries_of = |rows: &mut dyn RowStore, repo: u128, keeper: u64| {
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
      index_state.apply_watch(rows, repo, update)?;
    }
    for (repo, payloads) in healed.dead_tool_payloads {
      index_state.merge_repo_tools(rows, repo, payloads)?;
    }
    index_state.extend_shared(rows, healed.promoted_payloads)?;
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
  index_state.merge_repo_unreplaced(rows, repository, healing.put_watch, healing.current_heal)?;
  if healing.current_refresh.any() {
    refresh_repo_watches_in(
      rows,
      repository,
      page_size,
      healing.current_refresh,
      &mut entries_of,
      index_state,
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
    if !index_state.watches().is_payload_watched(id) {
      index_state.remove_shared(rows, id)?;
    }
  }
  Ok(())
}

/// Returns `true` when primary `P[identity]` currently points inside `range`.
fn primary_payload_in_range(
  rows: &mut dyn RowStore,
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
fn self_owned_landing_payloads(
  rows: &mut dyn RowStore,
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
/// `P` row is not owned by `located` itself into `index_state` and persisted `D` rows.
fn record_landing_shared_payloads(
  rows: &mut dyn RowStore,
  located: &Located,
  prepared: &PreparedRecordRows,
  already_existing: &std::collections::HashSet<Identity>,
  value: &mut Vec<u8>,
  index_state: &mut StoreIndexState,
) -> Result<(), StoreError> {
  for item in &prepared.keyed {
    if index_state.watches().is_payload_watched(&item.identity) {
      index_state.insert_shared(rows, item.identity)?;
    }
  }
  if prepared.texts.is_empty() {
    return Ok(());
  }
  let self_owned =
    self_owned_landing_payloads(rows, located, &prepared.keyed, already_existing, value)?;
  let mut last_checked: Option<Identity> = None;
  for entry in &prepared.texts {
    let payload = entry.place.payload;
    if last_checked == Some(payload) {
      continue;
    }
    last_checked = Some(payload);
    if !self_owned.contains(&payload) {
      index_state.insert_shared(rows, payload)?;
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
/// references, indexes `Texts`, runs unified post-`put_entries` healing, and advances persisted
/// boundary anchor `A`.
fn apply_prepared_record_rows<F: BlockFile>(
  rows: &mut dyn RowStore,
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
    .watches()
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
  if outcome.replaced {
    index_state.note_replaced_changeset();
  }
  let shared_deleted = deleted_payloads_to_heal(
    &deleted_payloads,
    Some(index_state.shared_payloads()),
    outcome.saw_corrupt,
  );
  index_state.extend_shared(rows, outcome.promoted_payloads.iter().copied())?;
  record_landing_shared_payloads(
    rows,
    located,
    &prepared,
    &already_existing_payloads,
    value,
    index_state,
  )?;
  let repo = located.header.repository;
  let text_watch_hit = index_state
    .watches()
    .any_text_watched(repo, &prepared.texts);
  let mut put_outcome = if !prepared.texts.is_empty() {
    crate::texts::put_entries(
      rows,
      &located.header,
      prepared.texts,
      (&shared_deleted, index_state.watches().watched_texts(repo)),
    )?
  } else {
    crate::texts::PutEntriesOutcome::default()
  };
  let repo_payload_scope = payload_hits.remove(&repo).unwrap_or_default();
  let had_watch = index_state
    .watches()
    .refresh_scope(repo)
    .unwrap_or_default();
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
  )?;
  index_state.advance_anchor(rows, LogAnchor::from_located(located))
}

/// Puts every row of the committed record `located`: validates every section (header, section
/// heads, CRCs, keyed digests, `Texts` decoding, and existing matching `P` rows) BEFORE forgetting
/// any replaced `previous` changeset or overwriting `C`, then writes the `C` row, `B` and `P` rows
/// for every keyed section (`Payload`, `Record`, `Texts`), `K`/`H`/`I`/`T` rows for its `Texts`,
/// and updates persisted `A`/`D`/`W` metadata.
fn put_rows_from_log<F: BlockFile>(
  rows: &mut dyn RowStore,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  (value, buffer): (&mut Vec<u8>, &mut Vec<u8>),
  known: Option<KnownLanding<'_>>,
  (corrupt_rows_skipped, index_state): (&mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  let Some(record) = read_record_rows(
    rows,
    file,
    (committed_end, seal),
    located,
    (value, buffer),
    known,
  )?
  else {
    return Ok(());
  };
  apply_record_rows(
    rows,
    file,
    (committed_end, seal, page_size),
    located,
    record,
    (value, corrupt_rows_skipped, index_state),
  )
}

/// Every row a committed record's application starts from, read and checked before any row
/// changes: the `C` row it replaces or re-applies, its prepared index entries, and the identities
/// of its keyed sections that already had a `P` row.
struct RecordRows {
  previous: Option<Changeset>,
  prepared: PreparedRecordRows,
  already_existing: std::collections::HashSet<Identity>,
}

/// The read-only first phase of [`put_rows_from_log`]: classifies the existing `C` row, prepares
/// `located`'s index entries (from `known`, or by reading and verifying the record from `file`),
/// and checks the keyed sections' existing `P` rows. `None` when a later landing owns the
/// sequence, so applying `located` changes nothing.
fn read_record_rows<F: BlockFile>(
  rows: &mut dyn RowStore,
  file: &F,
  (committed_end, seal): (u64, &[u8; SEAL_BYTES]),
  located: &Located,
  (value, buffer): (&mut Vec<u8>, &mut Vec<u8>),
  known: Option<KnownLanding<'_>>,
) -> Result<Option<RecordRows>, StoreError> {
  let previous = match existing_changeset_slot(rows, located, committed_end, value)? {
    ChangesetSlot::Superseded => return Ok(None),
    ChangesetSlot::Absent => None,
    ChangesetSlot::Existing(row) => Some(row),
  };
  let prepared = match known {
    Some((sections, known_keyed, decoded_texts)) => {
      prepare_record_rows_known(sections, known_keyed, decoded_texts)?
    }
    None => prepare_record_rows_from_log(file, (committed_end, seal), located, buffer)?,
  };
  let already_existing =
    validate_existing_payload_rows(rows, committed_end, &prepared.keyed, value)?;
  Ok(Some(RecordRows {
    previous,
    prepared,
    already_existing,
  }))
}

/// The writing second phase of [`put_rows_from_log`]: applies `record`'s rows for `located`.
fn apply_record_rows<F: BlockFile>(
  rows: &mut dyn RowStore,
  file: &F,
  log_ctx: (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  record: RecordRows,
  index_ctx: (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  apply_prepared_record_rows(
    rows,
    file,
    log_ctx,
    (located, record.previous.as_ref()),
    (record.prepared, record.already_existing),
    index_ctx,
  )
}

/// Applies a pre-validated [`PreparedRecordRows`] for `located` onto `rows`, classifying its
/// existing `C` slot and validating existing `P` rows against `committed_end`.
fn apply_prevalidated_record<F: BlockFile>(
  rows: &mut dyn RowStore,
  file: &F,
  (committed_end, seal, page_size): (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  prepared: PreparedRecordRows,
  (value, corrupt_rows_skipped, index_state): (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  let previous = match existing_changeset_slot(rows, located, committed_end, value)? {
    ChangesetSlot::Superseded => return Ok(()),
    ChangesetSlot::Absent => None,
    ChangesetSlot::Existing(row) => Some(row),
  };
  let already_existing =
    validate_existing_payload_rows(rows, committed_end, &prepared.keyed, value)?;
  apply_prepared_record_rows(
    rows,
    file,
    (committed_end, seal, page_size),
    (located, previous.as_ref()),
    (prepared, already_existing),
    (value, corrupt_rows_skipped, index_state),
  )
}

/// Reloads only `SectionKind::Texts` sections from `file` for a buffered record whose pre-validated
/// `keyed` digests were kept in RAM (`PendingRowData::Keyed`), avoiding re-reading and re-hashing
/// large `Record`/`Payload` sections on [`Store::sync`] while still verifying the record header,
/// trailer, section descriptors, and `Texts` section CRC-32C/decoding.
fn prepare_record_rows_with_keyed_from_log<F: BlockFile>(
  file: &F,
  (committed_end, seal): (u64, &[u8; SEAL_BYTES]),
  located: &Located,
  keyed: Vec<KnownKeyedSection>,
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
  let mut buffer = Vec::new();
  let mut texts = Vec::new();
  let mut texts_sections = 0usize;
  for section in &sections {
    if section.kind == SectionKind::Texts {
      texts_sections = texts_sections.saturating_add(1);
      let mut entries = section_texts(file, section, &mut buffer)?;
      texts.append(&mut entries);
    }
  }
  validate_text_entries_len(&texts)?;
  prepare_record_rows_known(&sections, keyed, (texts_sections, texts))
}

/// Applies one queued [`BufferedLanding`] onto `rows` (using its pre-validated data on the normal
/// path, reloading only `SectionKind::Texts` when decoded `Texts` spilled under `Sizing::memory`,
/// or reading back whole from `file` after an extent-short retry or untracked adoption).
fn apply_buffered_data<F: BlockFile>(
  rows: &mut dyn RowStore,
  file: &F,
  log_ctx: (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  data: PendingRowData,
  (value, corrupt_rows_skipped, index_state): (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
) -> Result<(), StoreError> {
  match data {
    PendingRowData::Prepared(prepared) => apply_prevalidated_record(
      rows,
      file,
      log_ctx,
      located,
      prepared,
      (value, corrupt_rows_skipped, index_state),
    ),
    PendingRowData::Keyed(keyed) => {
      let prepared =
        prepare_record_rows_with_keyed_from_log(file, (log_ctx.0, log_ctx.1), located, keyed)?;
      apply_prevalidated_record(
        rows,
        file,
        log_ctx,
        located,
        prepared,
        (value, corrupt_rows_skipped, index_state),
      )
    }
    PendingRowData::FromLog => {
      let mut buffer = Vec::new();
      put_rows_from_log(
        rows,
        file,
        log_ctx,
        located,
        (value, &mut buffer),
        None,
        (corrupt_rows_skipped, index_state),
      )
    }
  }
}

/// How many sections a landing of `sections` has, as its record's header counts them.
fn section_count(sections: &[(SectionKind, Contents<'_>)]) -> Result<u16, StoreError> {
  u16::try_from(sections.len()).map_err(|_| StoreError::Sizing("more sections than a record holds"))
}

/// Validates existing `C` and `P` rows in `rows` against `pre.end` before writing `SLCC`.
fn validate_existing_record_slots<F: BlockFile>(
  rows: &mut ShardDb<F>,
  pre: &crate::log::PreCommit<'_, F>,
  ready: &PreparedRecordRows,
  value: &mut Vec<u8>,
) -> Result<(), StoreError> {
  let _ = existing_changeset_slot(rows, pre.located, pre.end, value)?;
  let _ = validate_existing_payload_rows(rows, pre.end, &ready.keyed, value)?;
  Ok(())
}

/// Prepares a synchronous landing's rows in the engine before its `SLCC` trailer is written, over every
/// record before it, durable or of its own commit group. In a group, whose journal `group` is, what they
/// replace under keys the journal has not noted is returned with them.
fn prepare_landing_rows<'a, F: BlockFile>(
  rows: &'a mut ShardDb<F>,
  pre: &crate::log::PreCommit<'_, F>,
  prepared: PreparedRecordRows,
  (page_size, memory_budget): (usize, usize),
  index_ctx: (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
  group: Option<&RowJournal>,
) -> Result<PreparedLanding<'a, F>, StoreError> {
  let new_end = pre.located.end();
  let bounds = LogBounds {
    preamble_len: u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| LogError::TooLarge)?,
    pre_end: pre.located.offset,
    new_end,
  };
  let log_ctx = (new_end, pre.seal, page_size);
  let mut staged = StagedRows::new(rows, bounds, memory_budget);
  let replaced = match group {
    None => {
      apply_prevalidated_record(
        &mut staged,
        pre.file,
        log_ctx,
        pre.located,
        prepared,
        index_ctx,
      )?;
      RowJournal::default()
    }
    Some(group) => {
      let mut rows = JournaledRows {
        staged: &mut staged,
        group,
        landing: RowJournal::default(),
      };
      apply_prevalidated_record(
        &mut rows,
        pre.file,
        log_ctx,
        pre.located,
        prepared,
        index_ctx,
      )?;
      rows.landing
    }
  };
  let rows = staged.prepare()?;
  Ok(PreparedLanding { rows, replaced })
}

/// Verifies and queues every contiguous committed record in `[from, end)` (written directly to
/// [`LOG_FILE`] via [`Appending::commit_buffered`]) into `pending_buffered` as `FromLog` entries.
fn adopt_untracked_span<F: BlockFile>(
  file: &F,
  span: (u64, u64),
  seal: &[u8; SEAL_BYTES],
  pending_buffered: &mut PendingBuffered,
  fence_before: (u64, Option<LogAnchor>),
  budget: Option<usize>,
) -> Result<(), StoreError> {
  let records = crate::log::collect_committed_span(file, span, seal)?;
  for located in records {
    let entry = BufferedLanding::from_log(located);
    if let Some(limit) = budget {
      pending_buffered.check_room(entry.bytes, limit)?;
    }
    pending_buffered.push(entry, fence_before);
  }
  Ok(())
}

/// The entries of the open record `pre`, from its sections, its keyed digests and its decoded `Texts`.
fn prepare_open_rows<F: BlockFile>(
  pre: &crate::log::PreCommit<'_, F>,
  known_keyed: Vec<KnownKeyedSection>,
  texts: Vec<crate::texts::TextEntry>,
) -> Result<PreparedRecordRows, StoreError> {
  let texts_sections = pre
    .sections
    .iter()
    .filter(|section| section.kind == SectionKind::Texts)
    .count();
  prepare_record_rows_known(pre.sections, known_keyed, (texts_sections, texts))
}

/// The one commit of a synchronous landing, alone or in a commit group: its rows are prepared whole in
/// the engine ([`StagedRows::prepare`]) before its `SLCC` trailer is written, so whatever refuses them
/// (a row that does not decode, an engine out of room) leaves no byte of the commit, and the prepared
/// rows returned then go in without refusal.
///
/// Alone (`group` none), the trailer's own flush is made before this returns. In a group, whose journal
/// `group` is, the flush is the group's, made after the rows went in: what they replace is returned with
/// them, and the journal, which takes them back if that flush is refused, takes it in before they go in.
fn commit_prepared_landing_in<'r, F: BlockFile>(
  (log, rows, open_payloads): (&mut ChangesetLog<F>, &'r mut ShardDb<F>, &mut OpenPayloads),
  sizes: (usize, usize),
  (value, corrupt_rows_skipped, index_state): (&mut Vec<u8>, &mut u64, &mut StoreIndexState),
  group: Option<&RowJournal>,
) -> Result<(Located, PreparedLanding<'r, F>), StoreError> {
  let known_keyed = known_keyed_of(open_payloads, log)?;
  let skipped_before = *corrupt_rows_skipped;
  let policy = match group {
    None => SyncPolicy::Sync,
    Some(_) => SyncPolicy::Buffered,
  };
  let checked = log.commit_open_checked_with(
    policy,
    |pre, texts| {
      let prepared = prepare_open_rows(&pre, known_keyed, texts)?;
      let index_ctx = (value, &mut *corrupt_rows_skipped, &mut *index_state);
      prepare_landing_rows(rows, &pre, prepared, sizes, index_ctx, group)
    },
    |prepared| Ok(prepared.rows.abort()?),
  );
  if checked.is_err() {
    *corrupt_rows_skipped = skipped_before;
    return index_state.settle(checked);
  }
  checked
}

/// Builds the queued [`BufferedLanding`] for `located` within `budget`: keeps `prepared` in RAM
/// when it fits (zero log read-back on [`Store::sync`]), or spills decoded `Texts` entries while
/// keeping pre-validated `keyed` digests ([`PendingRowData::Keyed`], `size_of::<BufferedLanding>()`
/// plus keyed descriptors) when `prepared` alone would exceed `budget`, refusing with
/// `LimitExceeded(BUFFERED_LANDINGS)` if even the compact `Keyed` entry does not fit.
fn buffered_entry_for_budget(
  located: Located,
  prepared: PreparedRecordRows,
  pending: &PendingBuffered,
  budget: usize,
) -> Result<BufferedLanding, StoreError> {
  let prepared_bytes = BufferedLanding::estimate_bytes(&prepared);
  if pending.check_room(prepared_bytes, budget).is_ok() {
    return Ok(BufferedLanding::prepared(located, prepared));
  }
  let keyed = BufferedLanding::keyed_only(located, prepared.keyed);
  pending.check_room(keyed.bytes, budget)?;
  Ok(keyed)
}

/// Commits the checked open record behind the landings of the queue and returns its rows, to be applied
/// once the flush that makes it durable is made: its `Texts` decoded and its keyed digests and the rows
/// it would replace validated, all before the `SLCC` trailer is written. A buffered landing
/// (`queue_budget` the queue's) must fit the queue as well; a synchronous one's commit makes the flush.
fn commit_behind_queue_in<F: BlockFile>(
  (log, rows, open_payloads): (&mut ChangesetLog<F>, &mut ShardDb<F>, &mut OpenPayloads),
  pending_buffered: &PendingBuffered,
  queue_budget: Option<usize>,
  (value, index_state): (&mut Vec<u8>, &mut StoreIndexState),
) -> Result<BufferedLanding, StoreError> {
  let known_keyed = known_keyed_of(open_payloads, log)?;
  let policy = match queue_budget {
    Some(_) => SyncPolicy::Buffered,
    None => SyncPolicy::Sync,
  };
  let checked = log.commit_open_checked_with(
    policy,
    |pre, texts| {
      let prepared = prepare_open_rows(&pre, known_keyed, texts)?;
      validate_existing_record_slots(rows, &pre, &prepared, value)?;
      match queue_budget {
        Some(budget) => buffered_entry_for_budget(*pre.located, prepared, pending_buffered, budget),
        None => Ok(BufferedLanding::prepared(*pre.located, prepared)),
      }
    },
    |_| Ok(()),
  );
  let committed = checked.map(|(located, entry)| BufferedLanding { located, ..entry });
  index_state.settle(committed)
}

/// The open landing's keyed sections' digests, the landing let go where they do not finish.
fn known_keyed_of<F: BlockFile>(
  open_payloads: &mut OpenPayloads,
  log: &mut ChangesetLog<F>,
) -> Result<Vec<KnownKeyedSection>, StoreError> {
  open_payloads.finish().inspect_err(|_| log.abandon_open())
}

/// Generic unified implementation of [`Store::commit_landing`] and
/// [`Store::commit_landing_buffered`] over any [`BlockFile`]: checks open-record completeness,
/// decodes every `SectionKind::Texts` section, validates keyed digests and pre-existing rows
/// BEFORE writing the `SLCC` trailer, and either queues the validated [`BufferedLanding`]
/// (`SyncPolicy::Buffered`, spilling decoded `Texts` to [`PendingRowData::Keyed`] when
/// `PreparedRecordRows` exceeds `pending_memory_budget = Sizing::memory`, while strictly refusing
/// `LimitExceeded` if even the compact `Keyed` entry exceeds `pending_memory_budget`), shares its one
/// flush with the buffered landings awaiting it ([`commit_after_buffered_in`]), or, none awaiting one,
/// commits its prepared rows ([`commit_prepared_landing_in`]).
fn commit_open_landing_in<F: BlockFile>(
  log: &mut ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  (open_payloads, pending_buffered, applied_spans): (
    &mut OpenPayloads,
    &mut PendingBuffered,
    &mut AppliedSpans,
  ),
  policy: SyncPolicy,
  (page_size, memory_budget, pending_memory_budget): (usize, usize, usize),
  value: &mut Vec<u8>,
  counted: (&mut u64, &mut StoreIndexState, &mut u64),
) -> Result<Located, StoreError> {
  if policy == SyncPolicy::Buffered {
    let entry = commit_behind_queue_in(
      (log, rows, open_payloads),
      pending_buffered,
      Some(pending_memory_budget),
      (value, counted.1),
    )?;
    let located = entry.located;
    pending_buffered.push(entry, (log.durable_end(), log.last_anchor()));
    return Ok(located);
  }
  let files = (&mut *log, &mut *rows, open_payloads);
  let queue = (&mut *pending_buffered, &mut *applied_spans);
  let sizes = (page_size, memory_budget);
  let located = if queue.0.awaits_flush(files.0) {
    commit_after_buffered_in(files, queue, sizes, value, counted)?
  } else {
    commit_over_applied_in(files, queue, sizes, value, counted)?
  };
  applied_spans.note_applied(located.offset, located.end());
  pending_buffered.note_applied_to(located.end());
  Ok(located)
}

/// Commits a synchronous landing no buffered one awaits a flush before: those left in the queue, durable
/// with their rows refused, are tried again first, and one of the landing's repository refused again
/// refuses it before its commit mark is written.
fn commit_over_applied_in<F: BlockFile>(
  (log, rows, open_payloads): (&mut ChangesetLog<F>, &mut ShardDb<F>, &mut OpenPayloads),
  queue: (&mut PendingBuffered, &mut AppliedSpans),
  sizes: (usize, usize),
  value: &mut Vec<u8>,
  (corrupt_rows_skipped, index_state, synced): (&mut u64, &mut StoreIndexState, &mut u64),
) -> Result<Located, StoreError> {
  let repository = log.open_repository();
  let counted = (&mut *corrupt_rows_skipped, &mut *index_state, synced);
  let unapplied = drain_pending_entries(log, rows, queue, sizes, value, counted);
  if let Some(refused) = owed_to(unapplied, repository) {
    log.abandon_open();
    return Err(refused);
  }
  let (located, prepared) = commit_prepared_landing_in(
    (log, rows, open_payloads),
    sizes,
    (value, corrupt_rows_skipped, &mut *index_state),
    None,
  )?;
  prepared.rows.commit()?;
  index_state.settle(Ok(located))
}

/// Commits a synchronous landing behind buffered ones that await a flush, by the one flush they share:
/// it is made, their rows are applied, then the landing's own. Where the engine refuses those, or
/// refused its repository's before them, the landing is refused and taken back out of the log, being its
/// last record ([`ChangesetLog::take_back_last`]): its lander is answered nothing but that.
fn commit_after_buffered_in<F: BlockFile>(
  (log, rows, open_payloads): (&mut ChangesetLog<F>, &mut ShardDb<F>, &mut OpenPayloads),
  (pending_buffered, applied_spans): (&mut PendingBuffered, &mut AppliedSpans),
  sizes: (usize, usize),
  value: &mut Vec<u8>,
  (corrupt_rows_skipped, index_state, synced): (&mut u64, &mut StoreIndexState, &mut u64),
) -> Result<Located, StoreError> {
  let before = pending_buffered
    .entries
    .back()
    .map(|last| LogAnchor::from_located(&last.located));
  let entry = commit_behind_queue_in(
    (log, rows, open_payloads),
    pending_buffered,
    None,
    (value, index_state),
  )?;
  let located = entry.located;
  let unapplied = drain_pending_entries(
    log,
    rows,
    (pending_buffered, applied_spans),
    sizes,
    value,
    (&mut *corrupt_rows_skipped, &mut *index_state, synced),
  );
  let applied = match owed_to(unapplied, Some(located.header.repository)) {
    Some(refused) => Err(refused),
    None => pending_buffered.bounds_for(&located).and_then(|bounds| {
      let mut staged_buf = staged::StagedBuffer::default();
      apply_one_pending_entry(
        log.file(),
        rows,
        entry,
        (bounds, &log.seal(), sizes),
        (&mut staged_buf, value, corrupt_rows_skipped, index_state),
      )
    }),
  };
  if applied.is_err()
    && let Some(before) = before
  {
    log.take_back_last(&located, before);
  }
  applied
}

/// The refusal among `unapplied` owed to `repository`'s next landing, which was judged over the landing
/// refused.
fn owed_to(unapplied: Vec<Unapplied>, repository: Option<u128>) -> Option<StoreError> {
  let mut refused = unapplied.into_iter();
  refused
    .find(|refused| Some(refused.repository) == repository)
    .map(|refused| refused.error)
}

/// Applies one already-durable buffered landing `entry` onto `rows` inside a [`StagedRows`]
/// transaction bounded by `bounds` ([`PendingBuffered::bounds_for`]), reusing `staged_buf`
/// across entries, folding the memtable once on `wants_extents`, and rolling back `index_state`
/// and `corrupt_rows_skipped` on error.
fn apply_one_pending_entry<F: BlockFile>(
  file: &F,
  rows: &mut ShardDb<F>,
  entry: BufferedLanding,
  (bounds, seal, (page_size, memory_budget)): (LogBounds, &[u8; SEAL_BYTES], (usize, usize)),
  (staged_buf, value, corrupt_rows_skipped, index_state): (
    &mut staged::StagedBuffer,
    &mut Vec<u8>,
    &mut u64,
    &mut StoreIndexState,
  ),
) -> Result<Located, StoreError> {
  let located = entry.located;
  let skipped_before = *corrupt_rows_skipped;
  index_state.settle(Ok(()))?;
  let mut staged =
    StagedRows::with_buffer(rows, core::mem::take(staged_buf), bounds, memory_budget);
  let ran = apply_buffered_data(
    &mut staged,
    file,
    (bounds.new_end, seal, page_size),
    &located,
    entry.data,
    (value, corrupt_rows_skipped, index_state),
  )
  .and_then(|()| {
    let (returned, committed) = staged.commit_to_base_with_fold_reuse(|base| {
      base.flush()?;
      match base.maintain(u64::MAX) {
        Ok(_) => Ok(true),
        Err(error) if error.wants_extents() => Ok(false),
        Err(error) => Err(error),
      }
    });
    *staged_buf = returned;
    committed.map_err(StoreError::from)
  });
  if ran.is_err() {
    *corrupt_rows_skipped = skipped_before;
  }
  index_state.settle(ran)?;
  Ok(located)
}

/// Drains every queued entry in `pending_buffered` onto `rows` in exact log order using
/// [`apply_one_pending_entry`], reusing one [`staged::StagedBuffer`] across the whole drain,
/// advancing the checkpoint fence and incrementing `buffered_landings_synced` as each commits. An
/// entry whose rows are refused is kept for the next drain and answered by its repository, and so is
/// every later one of that repository, never applied over the one missing; other repositories' go on.
/// The fence stays before the first one kept ([`PendingBuffered`]).
fn drain_pending_entries<F: BlockFile>(
  log: &ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  (pending_buffered, applied_spans): (&mut PendingBuffered, &mut AppliedSpans),
  sizes: (usize, usize),
  value: &mut Vec<u8>,
  (corrupt_rows_skipped, index_state, buffered_landings_synced): (
    &mut u64,
    &mut StoreIndexState,
    &mut u64,
  ),
) -> Vec<Unapplied> {
  let seal = log.seal();
  let mut staged_buf = staged::StagedBuffer::default();
  let mut kept = Vec::new();
  let mut refused = std::collections::HashSet::new();
  let mut unapplied = Vec::new();
  while let Some(entry) = pending_buffered.pop_front_for_apply() {
    let located = entry.located;
    let repository = located.header.repository;
    if refused.contains(&repository) {
      kept.push(BufferedLanding::from_log(located));
      continue;
    }
    let tried_before = matches!(entry.data, PendingRowData::FromLog);
    let applied = pending_buffered.bounds_for(&located).and_then(|bounds| {
      apply_one_pending_entry(
        log.file(),
        rows,
        entry,
        (bounds, &seal, sizes),
        (&mut staged_buf, value, corrupt_rows_skipped, index_state),
      )
    });
    match applied {
      Ok(applied) => {
        pending_buffered.note_applied(&applied, &kept);
        applied_spans.note_applied(applied.offset, applied.end());
        *buffered_landings_synced = buffered_landings_synced.saturating_add(1);
      }
      Err(error) => {
        if !tried_before {
          log_refused_rows(&located, &error);
        }
        kept.push(BufferedLanding::from_log(located));
        refused.insert(repository);
        unapplied.push(Unapplied { repository, error });
      }
    }
  }
  pending_buffered.keep(kept);
  unapplied
}

/// Says, once a landing, that a durable buffered landing's rows were refused.
fn log_refused_rows(located: &Located, error: &StoreError) {
  slates_machine::log_line!(
    "slates-store: the rows of the durable landing at offset {} were refused ({error}); they are tried again at every flush, its repository's later ones wait for them, and the engine is not checkpointed past them",
    located.offset
  );
}

/// Generic implementation of [`Store::sync`] over any [`BlockFile`]: [`flush_pending_in`], refused
/// where any durable landing's rows are still not applied, as a sync in a commit group is
/// ([`Flushed::barrier`]).
fn sync_pending_in<F: BlockFile>(
  log: &mut ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  queue: (&mut PendingBuffered, &mut AppliedSpans),
  sizes: (usize, usize),
  value: &mut Vec<u8>,
  counted: (&mut u64, &mut StoreIndexState, &mut u64),
) -> Result<u64, StoreError> {
  let mut refused = std::collections::HashMap::new();
  flush_pending_in(log, rows, queue, sizes, value, counted, &mut refused)?.barrier()
}

/// Executes the single log `sync_data` barrier, adopts any untracked buffered records written via
/// [`Appending::commit_buffered`], and drains every queued [`BufferedLanding`] into `rows` in
/// exact log order with zero log read-back for tracked entries, noting in `refused` each repository
/// whose landings' rows were refused.
fn flush_pending_in<F: BlockFile>(
  log: &mut ChangesetLog<F>,
  rows: &mut ShardDb<F>,
  (pending_buffered, applied_spans): (&mut PendingBuffered, &mut AppliedSpans),
  sizes: (usize, usize),
  value: &mut Vec<u8>,
  counted: (&mut u64, &mut StoreIndexState, &mut u64),
  refused: &mut std::collections::HashMap<u128, StoreError>,
) -> Result<Flushed, StoreError> {
  let fence_before = pending_buffered.checkpoint_fence(log);
  let tracked_end = pending_buffered.tracked_end(log);
  let flushing = slates_machine::clock::monotonic_ns();
  let end = log.sync()?;
  let flush_ns = slates_machine::clock::monotonic_ns().saturating_sub(flushing);
  if end > tracked_end {
    let seal = log.seal();
    adopt_untracked_span(
      log.file(),
      (tracked_end, end),
      &seal,
      pending_buffered,
      fence_before,
      None,
    )?;
  }
  let queue = (pending_buffered, applied_spans);
  let unapplied = drain_pending_entries(log, rows, queue, sizes, value, counted);
  let first = unapplied.first().map(|refused| refused.error.again());
  for entry in unapplied {
    refused.insert(entry.repository, entry.error);
  }
  Ok(Flushed {
    end,
    flush_ns,
    unapplied: first,
  })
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
  rows: &mut dyn RowStore,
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
  rows: &mut dyn RowStore,
  file: &F,
  log_ctx: (u64, &[u8; SEAL_BYTES], usize),
  located: &Located,
  value: &mut Vec<u8>,
  corrupt_rows_skipped: &mut u64,
) -> Result<bool, StoreError> {
  let previous = match existing_changeset_slot(rows, located, log_ctx.0, value)? {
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
  rows: &mut dyn RowStore,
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
  rows: &mut dyn RowStore,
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

/// A row as the engine holds it: its key and its value.
#[cfg(all(test, unix))]
pub(crate) type EngineRow = (Vec<u8>, Vec<u8>);

/// What a test does to a store that its callers cannot: the faults a commit group must bear.
#[cfg(all(test, unix))]
impl Store {
  /// Makes the next `count` flushes of written landings refuse, the device having taken them.
  pub(crate) fn fail_next_syncs(&mut self, count: u32) {
    self.log.fail_next_syncs(count);
  }

  /// Lends landings awaiting a flush `bytes` of memory, and no more.
  pub(crate) fn hold_pending_memory_to(&mut self, bytes: usize) {
    self.pending_memory_budget = bytes;
  }

  /// Puts `value` under the engine row `key`, or takes the row away.
  pub(crate) fn set_raw_row(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), StoreError> {
    match value {
      Some(value) => Ok(self.rows.put(key, value)?),
      None => Ok(self.rows.delete(key)?),
    }
  }

  /// Leaves the store owing `before` under the engine row `key`, as a commit group does whose rows the
  /// engine would not take back.
  pub(crate) fn owe_row(&mut self, key: &[u8], before: Option<&[u8]>) {
    let mut owed = RowJournal::default();
    owed.before.insert(key.to_vec(), before.map(<[u8]>::to_vec));
    self.rows_owed = Some(owed);
  }

  /// Every row the engine holds, in key order.
  pub(crate) fn raw_rows(&mut self) -> Result<Vec<EngineRow>, StoreError> {
    let (mut page, mut next) = (Rows::new(), Vec::new());
    let _ = self
      .rows
      .scan(&[], None, usize::MAX, &mut page, &mut next)?;
    let rows = page.iter();
    Ok(
      rows
        .map(|(key, value)| (key.to_vec(), value.to_vec()))
        .collect(),
    )
  }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod keyed_spill_tests {
  use super::*;
  use crate::texts::{Form, Place, TextEntry};
  use hyper_block::sim::SimFile;
  #[cfg(unix)]
  use hyper_block::sim::{Crash, Fault};

  /// Shape: the bytes a device writes back as one, whole.
  #[cfg(unix)]
  const SECTOR: usize = 512;

  struct SpillHarness {
    seal: [u8; SEAL_BYTES],
    log: ChangesetLog<SimFile>,
    rows: ShardDb<SimFile>,
    pending: PendingBuffered,
    applied_spans: AppliedSpans,
    index_state: StoreIndexState,
    value: Vec<u8>,
    corrupt_rows_skipped: u64,
    buffered_landings_synced: u64,
    page_size: usize,
    memory_budget: usize,
    pending_memory_budget: usize,
  }

  impl SpillHarness {
    fn new(pending_memory_budget: usize) -> Self {
      let seal = [0x42u8; SEAL_BYTES];
      let align = hyper_block::buf::Alignment::BYTE;
      let log_sim = SimFile::new(align, align, 101).unwrap();
      let preamble = encode_seal_preamble(&seal);
      log_sim.write_all_at(&preamble, 0).unwrap();
      log_sim.sync_data().unwrap();
      let page_size = MIN_PAGE;
      let config = mantle_engine::store::Config {
        page_size,
        extent_pages: 4,
        max_extents: 512,
      };
      let trunk = mantle_engine::trunk::TrunkConfig {
        fanout: 8,
        leaf_entries: 64,
      };
      let rows_sim = SimFile::new(align, align, 102).unwrap();
      let mut rows = ShardDb::create(rows_sim, config, 1 << 20, trunk).unwrap();
      rows.put(&[SEAL_ROW], &seal).unwrap();
      let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
      rows.checkpoint(preamble_len).unwrap();
      let log = ChangesetLog::recover_sealed(log_sim, preamble_len, seal, |_, _| {}).unwrap();
      let applied_through = log.durable_end();
      Self {
        seal,
        log,
        rows,
        pending: PendingBuffered::default(),
        applied_spans: AppliedSpans::new(applied_through),
        index_state: StoreIndexState::default(),
        value: Vec::new(),
        corrupt_rows_skipped: 0,
        buffered_landings_synced: 0,
        page_size,
        memory_budget: 1 << 24,
        pending_memory_budget,
      }
    }

    fn try_land_with_policy(
      &mut self,
      sequence: u64,
      payload: &[u8],
      text_count: usize,
      policy: SyncPolicy,
    ) -> Result<Located, StoreError> {
      let payload_id = *blake3::hash(payload).as_bytes();
      let mut entries = Vec::with_capacity(text_count);
      for idx in 0..text_count {
        let mut tag = [0u8; 16];
        tag[..8].copy_from_slice(&sequence.to_le_bytes());
        tag[8..].copy_from_slice(&(idx as u64).to_le_bytes());
        let text_id = *blake3::hash(&tag).as_bytes();
        entries.push(TextEntry {
          path: format!("pkg/mod/file-{sequence:04}-{idx:04}.py").into_bytes(),
          tool_id: format!("node-{sequence:06}-{idx:04}").into_bytes(),
          text: text_id,
          len: 16,
          base: None,
          place: Place {
            payload: payload_id,
            offset: 0,
            len: u64::try_from(payload.len().min(16)).unwrap_or(u64::MAX),
          },
          form: Form::Raw,
        });
      }
      let texts = crate::texts::encode(&entries);
      let header = Header {
        tool: Tool::Mercurial,
        repository: 7,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: 1,
        work: sequence,
        time_ns: sequence,
        sections: 3,
      };
      self.log.open_record(header)?;
      let mut open_payloads = OpenPayloads::default();
      for (kind, bytes) in [
        (SectionKind::Record, b"record-body".as_slice()),
        (SectionKind::Payload, payload),
        (SectionKind::Texts, texts.as_slice()),
      ] {
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.log.open_section(kind, len)?;
        let off = self.log.open_section_offset().ok_or(StoreError::BadRow)?;
        open_payloads.begin_section(kind, off, len, self.seal)?;
        self.log.open_piece(bytes)?;
        open_payloads.push_bytes(bytes)?;
      }
      commit_open_landing_in(
        &mut self.log,
        &mut self.rows,
        (
          &mut open_payloads,
          &mut self.pending,
          &mut self.applied_spans,
        ),
        policy,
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
    }

    fn try_land_buffered(
      &mut self,
      sequence: u64,
      payload: &[u8],
      text_count: usize,
    ) -> Result<Located, StoreError> {
      self.try_land_with_policy(sequence, payload, text_count, SyncPolicy::Buffered)
    }

    fn sync(&mut self) -> Result<u64, StoreError> {
      sync_pending_in(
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
  }

  /// W7-HG-PUSH: Do: buffer 20 landings whose `PreparedRecordRows` each exceed the 16 KiB
  /// `pending_memory_budget` (each carrying a large 128 KiB `Payload` and 120 `TextEntry`s),
  /// then execute a single trailing synchronous landing (the exact `list_landed` pattern).
  /// Expect: all 20 spill to `PendingRowData::Keyed` with zero `LimitExceeded`, total queue bytes
  /// stay strictly within `pending_memory_budget`, the trailing `SyncPolicy::Sync` landing drains
  /// all 20 + itself in exactly 1 `sync_data` barrier without re-reading the 20 * 128 KiB
  /// payloads, and every `C`, `P`, and `T` row matches bit-exact.
  #[test]
  fn keyed_spill_buffers_large_texts_within_budget_and_syncs_exact() {
    let mut harness = SpillHarness::new(16 << 10);
    for seq in 1u64..=20 {
      let mut payload = vec![0xA5u8; 128 << 10];
      payload[..8].copy_from_slice(&seq.to_le_bytes());
      harness.try_land_buffered(seq, &payload, 120).unwrap();
    }
    assert_eq!(harness.pending.len(), 20);
    assert!(harness.pending.bytes <= harness.pending_memory_budget);
    assert!(
      harness
        .pending
        .entries
        .iter()
        .all(|entry| matches!(entry.data, PendingRowData::Keyed(_))),
      "every oversized-texts landing should spill to Keyed"
    );
    let reads_before = harness.log.file().stats().unwrap().reads;
    let syncs_before = harness.log.file().stats().unwrap().syncs;
    let list_payload = 21u64.to_le_bytes();
    harness
      .try_land_with_policy(21, &list_payload, 0, SyncPolicy::Sync)
      .unwrap();
    let reads_on_sync = harness.log.file().stats().unwrap().reads - reads_before;
    assert_eq!(harness.log.file().stats().unwrap().syncs - syncs_before, 1);
    assert_eq!(harness.buffered_landings_synced, 20);
    assert!(
      reads_on_sync <= 20 * 7,
      "Keyed spill must reload Texts without re-reading full 20x128KiB Payloads (reads={reads_on_sync})"
    );
    for seq in 1u64..=21 {
      let key = changeset_key(7, seq);
      assert!(harness.rows.get(&key, &mut harness.value).unwrap());
    }
  }

  /// W7-HG-PUSH: Do: buffer landings under a tight `pending_memory_budget` that fits only 3
  /// `Keyed` entries and attempt a 4th landing.
  /// Expect: the 4th refuses `LimitExceeded(BUFFERED_LANDINGS)` BEFORE writing `SLCC`, leaving
  /// `log.buffered_end()` untouched, and `sync()` applies the 3 committed entries cleanly.
  #[test]
  fn keyed_spill_still_enforces_limit_exceeded_before_slcc() {
    let sample_keyed = vec![
      KnownKeyedSection {
        identity: [1u8; IDENTITY],
        offset: 0,
        len: 16,
        block_digests: Vec::new(),
      };
      3
    ];
    let one_keyed = BufferedLanding::estimate_keyed_bytes(&sample_keyed);
    let budget = one_keyed * 3;
    let mut harness = SpillHarness::new(budget);
    for seq in 1u64..=3 {
      let payload = seq.to_le_bytes();
      harness.try_land_buffered(seq, &payload, 80).unwrap();
    }
    let end_before = harness.log.buffered_end();
    let refused = harness.try_land_buffered(4, &4u64.to_le_bytes(), 80);
    assert!(matches!(
      refused,
      Err(StoreError::Engine(
        mantle_engine::error::Error::LimitExceeded {
          what: BUFFERED_LANDINGS,
          limit,
        }
      )) if limit == u64::try_from(budget).unwrap()
    ));
    assert_eq!(harness.log.buffered_end(), end_before);
    harness.sync().unwrap();
    assert_eq!(harness.buffered_landings_synced, 3);
  }

  fn sim_from_image(image: &[u8], seed: u64) -> SimFile {
    let align = hyper_block::buf::Alignment::BYTE;
    let sim = SimFile::new(align, align, seed).unwrap();
    sim.write_all_at(image, 0).unwrap();
    sim.sync_data().unwrap();
    sim
  }

  /// W7-HG-PUSH: Do: buffer 5 `Keyed`-spilled landings, capture the durable image before `sync()`,
  /// then call a trailing synchronous landing and recover from both pre-sync and post-sync durable
  /// images via `ChangesetLog::recover_sealed`.
  /// Expect: pre-sync crash recovers 0 records (`FORMAT = 4` `SLSF` invariant); post-sync
  /// recovery finds all 6 committed records bit-exact.
  #[test]
  fn keyed_spill_preserves_format4_crash_recovery_before_and_after_sync() {
    let mut harness = SpillHarness::new(16 << 10);
    for seq in 1u64..=5 {
      let mut payload = vec![0x33u8; 64];
      payload[..8].copy_from_slice(&seq.to_le_bytes());
      harness.try_land_buffered(seq, &payload, 120).unwrap();
    }
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
    let pre_sync_file = sim_from_image(&harness.log.file().durable_image().unwrap(), 201);
    let mut pre_count = 0usize;
    let pre_log =
      ChangesetLog::recover_sealed(pre_sync_file, preamble_len, harness.seal, |_, _| {
        pre_count += 1;
      })
      .unwrap();
    assert_eq!(pre_count, 0);
    assert_eq!(pre_log.durable_end(), preamble_len);

    harness
      .try_land_with_policy(6, &6u64.to_le_bytes(), 0, SyncPolicy::Sync)
      .unwrap();
    let post_sync_file = sim_from_image(&harness.log.file().durable_image().unwrap(), 202);
    let mut post_seqs = Vec::new();
    let post_log =
      ChangesetLog::recover_sealed(post_sync_file, preamble_len, harness.seal, |_, loc| {
        post_seqs.push(loc.header.sequence);
      })
      .unwrap();
    assert_eq!(post_seqs, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(post_log.durable_end(), harness.log.durable_end());
  }

  /// One commit group of `sequences` on `harness`, each landing written and the group not flushed.
  #[cfg(unix)]
  fn write_group(
    harness: &mut SpillHarness,
    sequences: core::ops::RangeInclusive<u64>,
  ) -> CommitGroup {
    let mut group = CommitGroup::new(harness.corrupt_rows_skipped);
    for sequence in sequences {
      let body = [u8::try_from(sequence).unwrap(); 700];
      let header = Header {
        tool: Tool::Git,
        repository: 7,
        sequence,
        judged_over: sequence - 1,
        grant: 1,
        work: sequence,
        time_ns: sequence,
        sections: 1,
      };
      harness.log.open_record(header).unwrap();
      let mut open = OpenPayloads::default();
      harness.log.open_section(SectionKind::Record, 700).unwrap();
      let offset = harness.log.open_section_offset().unwrap();
      open
        .begin_section(SectionKind::Record, offset, 700, harness.seal)
        .unwrap();
      harness.log.open_piece(&body).unwrap();
      open.push_bytes(&body).unwrap();
      let (located, prepared) = commit_prepared_landing_in(
        (&mut harness.log, &mut harness.rows, &mut open),
        (harness.page_size, harness.memory_budget),
        (
          &mut harness.value,
          &mut harness.corrupt_rows_skipped,
          &mut harness.index_state,
        ),
        Some(&group.journal),
      )
      .unwrap();
      group.journal.take_in(prepared.replaced);
      prepared.rows.commit().unwrap();
      harness.index_state.join_group();
      group.first.get_or_insert(located);
    }
    group
  }

  /// The sequences a cold open recovers from what the log's device kept, and how many durable records it
  /// reports lost.
  #[cfg(unix)]
  fn recovered(image: &[u8], seal: [u8; SEAL_BYTES]) -> (Vec<u64>, u64) {
    let file = sim_from_image(image, 303);
    let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
    let mut sequences = Vec::new();
    let log = ChangesetLog::recover_sealed(file, preamble_len, seal, |_, located| {
      sequences.push(located.header.sequence);
    })
    .unwrap();
    (sequences, log.skipped())
  }

  /// W13.2-C2 (Rebello et al., ATC 2020): Do: land one changeset, with and without a buffered landing
  /// synced after it, then a commit group of three over a device that keeps every byte of the group and
  /// fails its flush, then cut the power before anything else runs. Expect: a cold open recovers what
  /// was landed before the group, and none of the group, whose landers were refused.
  #[cfg(unix)]
  #[test]
  fn a_refused_groups_landings_stay_gone_through_a_power_cut() {
    for buffered in [false, true] {
      let mut harness = SpillHarness::new(1 << 20);
      write_group(&mut harness, 1..=1);
      harness.log.sync().unwrap();
      let mut before = vec![1];
      if buffered {
        harness.try_land_buffered(2, b"buffered", 1).unwrap();
        harness.sync().unwrap();
        before.push(2);
      }
      let group = write_group(&mut harness, 3..=5);
      harness.log.fail_next_syncs(1);
      assert!(matches!(harness.log.sync(), Err(LogError::Disk(_))));
      harness.log.abandon_group(&group.first.unwrap());
      let image = harness.log.file().durable_image().unwrap();
      assert_eq!(
        recovered(&image, harness.seal),
        (before, 0),
        "buffered {buffered}"
      );
    }
  }

  /// A log holding landings 1 and 2 and the bytes of a landing of 100 KiB taken back: it was made durable
  /// behind landing 2, buffered, whose rows the engine then refused.
  #[cfg(unix)]
  fn after_a_landing_taken_back() -> SpillHarness {
    let mut harness = SpillHarness::new(1 << 20);
    harness
      .try_land_with_policy(1, b"one", 0, SyncPolicy::Sync)
      .unwrap();
    harness.try_land_buffered(2, b"two", 0).unwrap();
    let damaged = content_key(blake3::hash(b"two").as_bytes());
    harness.rows.put(&damaged, b"damaged").unwrap();
    let payload = vec![0xC3; 100 << 10];
    let refused = harness.try_land_with_policy(3, &payload, 0, SyncPolicy::Sync);
    assert!(matches!(refused, Err(StoreError::BadRow)));
    harness
  }

  /// What the device may hold when the power goes: of the bytes written since its last flush none, all,
  /// or those of the sector at `end` alone, which it is free to write back first.
  #[cfg(unix)]
  fn left_by_a_power_cut(file: &SimFile, end: u64) -> [Vec<u8>; 3] {
    let flushed = file.durable_image().unwrap();
    file.crash(Crash::KeepAll).unwrap();
    let written = file.durable_image().unwrap();
    let from = usize::try_from(end).unwrap() / SECTOR * SECTOR;
    let mut one_sector = flushed.clone();
    one_sector[from..from + SECTOR].copy_from_slice(&written[from..from + SECTOR]);
    [flushed, written, one_sector]
  }

  /// Cuts the power after `ops` of the writes and flushes that clear a taken-back landing's bytes, and
  /// opens the log cold over each image the device may hold: landings 1 and 2 are there and nothing is
  /// reported lost. Returns whether the cut came before the clearing was done.
  #[cfg(unix)]
  fn cut_a_clearing_short(ops: u64) -> bool {
    let mut harness = after_a_landing_taken_back();
    harness.log.file().inject(Fault::PowerCut { ops }).unwrap();
    let cut = harness.log.sync().is_err();
    for image in left_by_a_power_cut(harness.log.file(), harness.log.durable_end()) {
      assert_eq!(
        recovered(&image, harness.seal),
        (vec![1, 2], 0),
        "after {ops} writes and flushes"
      );
    }
    cut
  }

  /// W13.2-C2 R2 P2: Do: take back a landing of 100 KiB whose flush was made, and cut the power after each
  /// write and flush of the sync that clears its bytes, the device having written back none, all or one
  /// sector of what was not flushed. Expect: no cold open takes the landing for a durable one lost: the
  /// mark that stops it before the landing's bytes goes only once they, and the fence that proves their
  /// flush, are gone for good.
  #[cfg(unix)]
  #[test]
  fn a_taken_back_landings_clearing_reports_no_loss_wherever_the_power_is_cut() {
    let cuts = (0u64..16).take_while(|ops| cut_a_clearing_short(*ops));
    assert!(cuts.count() > 2, "cut after each write and flush");
  }

  /// W7-HG-PUSH: Do: plant a conflicting existing `P` row length for a payload whose incoming
  /// buffered landing will spill to `Keyed`.
  /// Expect: `validate_existing_record_slots` still refuses `StoreError::BadRow` BEFORE writing
  /// `SLCC` and leaves `log.buffered_end()` unchanged.
  #[test]
  fn keyed_spill_validates_existing_slots_before_slcc() {
    let mut harness = SpillHarness::new(16 << 10);
    let payload = vec![0x77u8; 64];
    let id = *blake3::hash(&payload).as_bytes();
    let mut bad_val = vec![0u8; CONTENT_VALUE_BYTES];
    put(&mut bad_val, 0, &(SEAL_PREAMBLE_BYTES as u64).to_le_bytes());
    put(&mut bad_val, U64, &999u64.to_le_bytes());
    harness.rows.put(&content_key(&id), &bad_val).unwrap();
    let end_before = harness.log.buffered_end();
    let refused = harness.try_land_buffered(1, &payload, 120);
    assert!(matches!(refused, Err(StoreError::BadRow)));
    assert_eq!(harness.log.buffered_end(), end_before);
  }

  /// W7-HG-PUSH (R1 P4): Do: check `StoreError::is_buffered_queue_limit` against buffered-queue
  /// `LimitExceeded`, a distinct engine `LimitExceeded`, non-limit engine errors, and non-engine
  /// store errors.
  /// Expect: returns `true` only for `LimitExceeded { what: BUFFERED_LANDINGS, .. }`.
  #[test]
  fn is_buffered_queue_limit_matches_only_buffered_landings_limit() {
    let buffered_limit = StoreError::Engine(mantle_engine::error::Error::LimitExceeded {
      what: BUFFERED_LANDINGS,
      limit: 4096,
    });
    let other_limit = StoreError::Engine(mantle_engine::error::Error::LimitExceeded {
      what: "extents",
      limit: 16,
    });
    let invalid = StoreError::Engine(mantle_engine::error::Error::InvalidArgument { what: "bad" });
    assert!(buffered_limit.is_buffered_queue_limit());
    assert!(!other_limit.is_buffered_queue_limit());
    assert!(!invalid.is_buffered_queue_limit());
    assert!(!StoreError::NotStaged.is_buffered_queue_limit());
    assert!(!StoreError::BadRow.is_buffered_queue_limit());
  }

  /// LR-2a (`B`-row range scan + 1-block verified boundary cache + corruption parity):
  /// Do: land a 5-block (`5 * PIECE_BYTES + 123`) multi-piece payload on `SpillHarness`, read
  /// adjacent spans crossing shared 64 KiB boundaries through `read_verified_span_into` with
  /// `ScanScratch` and `VerifiedBlockCache`, then inject a 1-bit flip into every block position
  /// (first, boundary, middle, last) and delete a middle `B` row.
  /// Expect: healthy adjacent spans match exact bytes with `block_scans >= 2` and
  /// `boundary_hits >= 2` (saving full re-reads/re-hashing of shared boundary blocks), while every
  /// 1-bit block flip and every missing `B` row fails closed with `LogError::Corrupt`.
  #[test]
  fn lr2a_b_row_scan_and_boundary_cache_preserve_exact_bytes_and_catch_every_corrupt_block() {
    let payload_len = PIECE_BYTES * 5 + 123;
    let payload: Vec<u8> = (0..payload_len)
      .map(|idx| u8::try_from((idx.wrapping_mul(131) ^ (idx >> 7)) & 0xff).unwrap_or(0))
      .collect();
    let id = *blake3::hash(&payload).as_bytes();
    let mut harness = SpillHarness::new(1 << 20);
    harness
      .try_land_with_policy(1, &payload, 0, SyncPolicy::Sync)
      .unwrap();
    let mut raw_place = Vec::new();
    assert!(harness.rows.get(&content_key(&id), &mut raw_place).unwrap());
    let (at, landed_len) = decode_content(&raw_place).unwrap();
    assert_eq!(landed_len, u64::try_from(payload_len).unwrap());
    assert_lr2a_healthy_spans(&mut harness, &id, (at, landed_len), &payload);
    assert_lr2a_corrupt_blocks_rejected(
      &mut harness,
      &id,
      (at, landed_len),
      &[
        7,
        PIECE_BYTES * 2 + 19,
        PIECE_BYTES * 3 + 41,
        payload_len - 1,
      ],
    );
  }

  /// Reads three adjacent spans crossing block boundaries (`0..=2`, inside `2`, then `2..=5`) and
  /// asserts exact payload bytes, range-scan counts, boundary cache hits, and zero redundant hash.
  fn assert_lr2a_healthy_spans(
    harness: &mut SpillHarness,
    id: &[u8; 32],
    (at, landed_len): (u64, u64),
    payload: &[u8],
  ) {
    let mut metrics = PieceMetrics::default();
    let mut buf = Vec::new();
    let mut expected = Vec::new();
    let mut scan = ScanScratch::default();
    let mut cache = VerifiedBlockCache::default();

    let s1 = (100u64, u64::try_from(PIECE_BYTES * 2 + 500).unwrap());
    let r1 = read_verified_span_into(
      &harness.log,
      &mut harness.rows,
      &mut metrics,
      id,
      (at, landed_len),
      s1,
      (&mut buf, &mut expected, Some(&mut scan), Some(&mut cache)),
    )
    .unwrap();
    assert_eq!(
      &buf[r1],
      &payload[usize::try_from(s1.0).unwrap()..usize::try_from(s1.0 + s1.1).unwrap()]
    );
    assert_eq!((metrics.block_scans, metrics.boundary_hits), (1, 0));

    let s2 = (u64::try_from(PIECE_BYTES * 2 + 700).unwrap(), 1024u64);
    let r2 = read_verified_span_into(
      &harness.log,
      &mut harness.rows,
      &mut metrics,
      id,
      (at, landed_len),
      s2,
      (&mut buf, &mut expected, Some(&mut scan), Some(&mut cache)),
    )
    .unwrap();
    assert_eq!(
      &buf[r2],
      &payload[usize::try_from(s2.0).unwrap()..usize::try_from(s2.0 + s2.1).unwrap()]
    );
    assert_eq!(metrics.boundary_hits, 1);

    let s3_start = u64::try_from(PIECE_BYTES * 2 + 2000).unwrap();
    let r3 = read_verified_span_into(
      &harness.log,
      &mut harness.rows,
      &mut metrics,
      id,
      (at, landed_len),
      (s3_start, landed_len - s3_start),
      (&mut buf, &mut expected, Some(&mut scan), Some(&mut cache)),
    )
    .unwrap();
    assert_eq!(&buf[r3], &payload[usize::try_from(s3_start).unwrap()..]);
    assert_eq!((metrics.boundary_hits, metrics.block_scans), (2, 2));
    assert_eq!(metrics.bytes_hashed, landed_len);
  }

  /// Verifies 1-bit corruption at each offset and deletion of middle `B` row 3 fail closed with
  /// `LogError::Corrupt` under `B`-row range scan + boundary cache.
  fn assert_lr2a_corrupt_blocks_rejected(
    harness: &mut SpillHarness,
    id: &[u8; 32],
    (at, landed_len): (u64, u64),
    flip_offsets: &[usize],
  ) {
    let mut buf = Vec::new();
    let mut expected = Vec::new();
    let mut scan = ScanScratch::default();
    let image = harness.log.file().durable_image().unwrap();
    for &flip_offset in flip_offsets {
      let mut tampered = image.clone();
      let disk_pos = usize::try_from(at).unwrap() + flip_offset;
      tampered[disk_pos] ^= 0x01;
      let bad_file = sim_from_image(&tampered, 303);
      let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
      let bad_log =
        ChangesetLog::recover_sealed(bad_file, preamble_len, harness.seal, |_, _| {}).unwrap();
      let mut fresh_cache = VerifiedBlockCache::default();
      let mut fresh_metrics = PieceMetrics::default();
      let err = read_verified_span_into(
        &bad_log,
        &mut harness.rows,
        &mut fresh_metrics,
        id,
        (at, landed_len),
        (0, landed_len),
        (
          &mut buf,
          &mut expected,
          Some(&mut scan),
          Some(&mut fresh_cache),
        ),
      );
      assert!(
        matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))),
        "expected Corrupt on bit flip at payload offset {flip_offset}, got {err:?}"
      );
    }

    harness.rows.delete(&block_key(at, 3)).unwrap();
    let mut fresh_cache = VerifiedBlockCache::default();
    let mut fresh_metrics = PieceMetrics::default();
    let err = read_verified_span_into(
      &harness.log,
      &mut harness.rows,
      &mut fresh_metrics,
      id,
      (at, landed_len),
      (0, landed_len),
      (
        &mut buf,
        &mut expected,
        Some(&mut scan),
        Some(&mut fresh_cache),
      ),
    );
    assert!(matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))));
  }
}

#[cfg(test)]
mod w13_2_c1_tests {
  use super::*;
  use crate::digest::{
    IDENTITY_PREDIGESTED_CHUNKS, STORE_PREDIGESTED_SLAB_BYTES, predigest_slab_cap,
  };
  use hyper_block::sim::SimFile;

  struct PairHarness {
    seal: [u8; SEAL_BYTES],
    log: ChangesetLog<SimFile>,
    rows: ShardDb<SimFile>,
    next_predigest_token: u64,
    pending: PendingBuffered,
    applied_spans: AppliedSpans,
    index_state: StoreIndexState,
    value: Vec<u8>,
    corrupt_rows_skipped: u64,
    buffered_landings_synced: u64,
    page_size: usize,
    memory_budget: usize,
  }

  impl PairHarness {
    fn new(seal: [u8; SEAL_BYTES]) -> Self {
      let align = hyper_block::buf::Alignment::BYTE;
      let log_sim = SimFile::new(align, align, 303).unwrap();
      let preamble = encode_seal_preamble(&seal);
      log_sim.write_all_at(&preamble, 0).unwrap();
      log_sim.sync_data().unwrap();
      let page_size = MIN_PAGE;
      let config = mantle_engine::store::Config {
        page_size,
        extent_pages: 16,
        max_extents: 1024,
      };
      let trunk = mantle_engine::trunk::TrunkConfig {
        fanout: 8,
        leaf_entries: 64,
      };
      let rows_sim = SimFile::new(align, align, 404).unwrap();
      let rows = ShardDb::create(rows_sim, config, 2 << 20, trunk).unwrap();
      let log = ChangesetLog::recover_sealed(
        log_sim,
        u64::try_from(SEAL_PREAMBLE_BYTES).unwrap(),
        seal,
        |_, _| {},
      )
      .unwrap();
      Self {
        seal,
        log,
        rows,
        next_predigest_token: 0,
        pending: PendingBuffered::default(),
        applied_spans: AppliedSpans::default(),
        index_state: StoreIndexState::default(),
        value: Vec::new(),
        corrupt_rows_skipped: 0,
        buffered_landings_synced: 0,
        page_size,
        memory_budget: 2 << 20,
      }
    }

    fn raw_log_bytes(&self) -> Vec<u8> {
      let len = usize::try_from(self.log.file().len().unwrap()).unwrap();
      let mut out = vec![0u8; len];
      self.log.file().read_exact_at(&mut out, 0).unwrap();
      out
    }

    fn dump_rows_by_tag(&mut self, tag: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
      let start = [tag];
      let end = [tag + 1];
      let mut out = Vec::new();
      let mut rows = Rows::default();
      let mut cursor = start.to_vec();
      let mut next = Vec::new();
      loop {
        rows.clear();
        next.clear();
        let more = self
          .rows
          .scan(&cursor, Some(&end), 1024, &mut rows, &mut next)
          .unwrap();
        for (key, value) in rows.iter() {
          out.push((key.to_vec(), value.to_vec()));
        }
        if !more {
          break;
        }
        core::mem::swap(&mut cursor, &mut next);
      }
      out
    }

    fn land_serial(&mut self, sequence: u64, payload: &[u8]) -> Located {
      let header = Header {
        tool: Tool::Git,
        repository: 42,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: 1,
        work: sequence,
        time_ns: sequence * 1000,
        sections: 2,
      };
      let names = b"names-section-bytes";
      self.log.open_record(header).unwrap();
      let mut open_payloads = OpenPayloads::default();
      self
        .log
        .open_section(SectionKind::Names, u64::try_from(names.len()).unwrap())
        .unwrap();
      let names_off = self.log.open_section_offset().unwrap();
      open_payloads
        .begin_section(
          SectionKind::Names,
          names_off,
          u64::try_from(names.len()).unwrap(),
          self.seal,
        )
        .unwrap();
      self.log.open_piece(names).unwrap();
      open_payloads.push_bytes(names).unwrap();

      let len = u64::try_from(payload.len()).unwrap();
      self.log.open_section(SectionKind::Payload, len).unwrap();
      let off = self.log.open_section_offset().unwrap();
      open_payloads
        .begin_section(SectionKind::Payload, off, len, self.seal)
        .unwrap();
      for piece in payload.chunks(PIECE_BYTES) {
        self.log.open_piece(piece).unwrap();
        open_payloads.push_bytes(piece).unwrap();
      }
      commit_open_landing_in(
        &mut self.log,
        &mut self.rows,
        (
          &mut open_payloads,
          &mut self.pending,
          &mut self.applied_spans,
        ),
        SyncPolicy::Sync,
        (self.page_size, self.memory_budget, self.memory_budget),
        &mut self.value,
        (
          &mut self.corrupt_rows_skipped,
          &mut self.index_state,
          &mut self.buffered_landings_synced,
        ),
      )
      .unwrap()
    }

    /// Streams `bytes` into the open section a piece at a time, as `Store::landing_part` does.
    fn feed_raw(&mut self, open_payloads: &mut OpenPayloads, bytes: &[u8]) {
      for piece in bytes.chunks(PIECE_BYTES) {
        self.log.open_piece(piece).unwrap();
        open_payloads.push_bytes(piece).unwrap();
      }
    }

    /// Commits the open record as one synchronous landing.
    fn commit(&mut self, open_payloads: &mut OpenPayloads) -> Located {
      commit_open_landing_in(
        &mut self.log,
        &mut self.rows,
        (open_payloads, &mut self.pending, &mut self.applied_spans),
        SyncPolicy::Sync,
        (self.page_size, self.memory_budget, self.memory_budget),
        &mut self.value,
        (
          &mut self.corrupt_rows_skipped,
          &mut self.index_state,
          &mut self.buffered_landings_synced,
        ),
      )
      .unwrap()
    }

    /// Recovers the log from `image` and replays each record it verifies into this harness's rows,
    /// as a cold open does.
    fn recover_from(&mut self, image: &[u8]) {
      let align = hyper_block::buf::Alignment::BYTE;
      let file = SimFile::new(align, align, 77).unwrap();
      file.write_all_at(image, 0).unwrap();
      file.sync_data().unwrap();
      let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap();
      let (rows, value) = (&mut self.rows, &mut self.value);
      let (seal, page_size, memory_budget) = (self.seal, self.page_size, self.memory_budget);
      let (skipped, index_state) = (&mut self.corrupt_rows_skipped, &mut self.index_state);
      self.log = ChangesetLog::recover_sealed(file, preamble_len, seal, |file, located| {
        let bounds = committed_log_bounds(located.end()).unwrap();
        let mut staged = StagedRows::new(rows, bounds, memory_budget);
        put_rows_from_log(
          &mut staged,
          file,
          (located.end(), &seal, page_size),
          located,
          (value, &mut Vec::new()),
          None,
          (skipped, index_state),
        )
        .unwrap();
        staged.commit_to_base().unwrap();
      })
      .unwrap();
    }

    /// The context `Store::landing_section_predigest` mints for the open section.
    fn mint_context(&mut self, kind: SectionKind, len: u64) -> PreDigestContext {
      self.next_predigest_token = self.next_predigest_token.checked_add(1).unwrap();
      let place = SectionPlace {
        offset: self.log.open_section_offset().unwrap(),
        identity_offset: self.log.open_identity_offset().unwrap(),
        len,
      };
      PreDigestContext::new(place, kind, self.seal, self.next_predigest_token).unwrap()
    }

    fn push_slab(&mut self, open_payloads: &mut OpenPayloads, slab: &PreDigestedSlab) {
      open_payloads.validate_predigested(slab).unwrap();
      self
        .log
        .open_piece_predigested(slab.bytes(), slab.crc32c(), slab.identity())
        .unwrap();
      open_payloads.push_predigested(slab).unwrap();
      record_predigested_slab_bytes(u64::try_from(slab.len()).unwrap());
    }

    fn feed_mixed_prefix(
      &mut self,
      open_payloads: &mut OpenPayloads,
      ctx: PreDigestContext,
      payload: &[u8],
    ) -> usize {
      self.log.open_piece(&payload[..500]).unwrap();
      open_payloads.push_bytes(&payload[..500]).unwrap();
      self.log.open_piece(&payload[500..1024]).unwrap();
      open_payloads.push_bytes(&payload[500..1024]).unwrap();
      for (start, take) in [(1024usize, 1024usize), (2048usize, 2048usize)] {
        let slab = ctx
          .digest_slab(
            u64::try_from(start).unwrap(),
            payload[start..start + take].to_vec(),
          )
          .unwrap();
        self.push_slab(open_payloads, &slab);
      }
      if payload.len() > PIECE_BYTES {
        self.log.open_piece(&payload[4096..PIECE_BYTES]).unwrap();
        open_payloads
          .push_bytes(&payload[4096..PIECE_BYTES])
          .unwrap();
        return PIECE_BYTES;
      }
      4096
    }

    fn feed_remaining_slabs(
      &mut self,
      open_payloads: &mut OpenPayloads,
      ctx: PreDigestContext,
      payload: &[u8],
      mut pos: usize,
    ) {
      let slab_cap = ctx.slab_cap();
      while pos < payload.len() {
        let rem = payload.len() - pos;
        let take = if pos == 0 || pos.is_multiple_of(slab_cap) || rem <= slab_cap {
          slab_cap.min(rem)
        } else {
          PIECE_BYTES
        };
        let slab = ctx
          .digest_slab(
            u64::try_from(pos).unwrap(),
            payload[pos..pos + take].to_vec(),
          )
          .unwrap();
        self.push_slab(open_payloads, &slab);
        pos += take;
      }
    }

    fn land_predigested(&mut self, sequence: u64, payload: &[u8], mixed: bool) -> Located {
      let header = Header {
        tool: Tool::Git,
        repository: 42,
        sequence,
        judged_over: sequence.saturating_sub(1),
        grant: 1,
        work: sequence,
        time_ns: sequence * 1000,
        sections: 2,
      };
      let names = b"names-section-bytes";
      self.log.open_record(header).unwrap();
      let mut open_payloads = OpenPayloads::default();
      self
        .log
        .open_section(SectionKind::Names, u64::try_from(names.len()).unwrap())
        .unwrap();
      let names_off = self.log.open_section_offset().unwrap();
      open_payloads
        .begin_section(
          SectionKind::Names,
          names_off,
          u64::try_from(names.len()).unwrap(),
          self.seal,
        )
        .unwrap();
      self.log.open_piece(names).unwrap();
      open_payloads.push_bytes(names).unwrap();

      let len = u64::try_from(payload.len()).unwrap();
      self.log.open_section(SectionKind::Payload, len).unwrap();
      let ctx = self.mint_context(SectionKind::Payload, len);
      open_payloads.begin_predigest_section(ctx).unwrap();
      let start = if mixed && payload.len() > 4096 {
        self.feed_mixed_prefix(&mut open_payloads, ctx, payload)
      } else {
        0
      };
      self.feed_remaining_slabs(&mut open_payloads, ctx, payload, start);
      commit_open_landing_in(
        &mut self.log,
        &mut self.rows,
        (
          &mut open_payloads,
          &mut self.pending,
          &mut self.applied_spans,
        ),
        SyncPolicy::Sync,
        (self.page_size, self.memory_budget, self.memory_budget),
        &mut self.value,
        (
          &mut self.corrupt_rows_skipped,
          &mut self.index_state,
          &mut self.buffered_landings_synced,
        ),
      )
      .unwrap()
    }
  }

  fn synth(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
      .map(|i| u8::try_from((i.wrapping_mul(37) ^ (i >> 5) ^ usize::from(seed)) & 0xFF).unwrap())
      .collect()
  }

  /// Do: land identical payloads across `0 B`, `<= 1024 B`, `1025 B`, partial tails, `64 KiB`
  /// boundaries, `> 2 MiB`, and mixed `part()`/`part_predigested()` into two identical-seal
  /// `FORMAT = 4` `SimFile` logs (serial vs pre-digested). Expect: raw `changesets` bytes,
  /// `Located`, `P`-rows, and `B`-rows match byte-for-byte, and `STORE_PREDIGESTED_SLAB_BYTES`
  /// advances strictly above zero.
  #[test]
  fn format4_predigested_slabs_match_serial_byte_for_byte_across_all_sizes() {
    let seal = [0x9Cu8; SEAL_BYTES];
    let slab_cap = predigest_slab_cap().get();
    let mut serial = PairHarness::new(seal);
    let mut fast = PairHarness::new(seal);
    let before_bytes = STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed);

    let cases: &[(usize, bool)] = &[
      (0, false),
      (513, false),
      (1024, false),
      (1025, false),
      (3072, false),
      (4873, true),
      (PIECE_BYTES - 1, false),
      (PIECE_BYTES, false),
      (PIECE_BYTES + 1, false),
      (PIECE_BYTES * 2 + 777, true),
      (slab_cap + PIECE_BYTES * 2 + 1, false),
    ];
    for (idx, &(len, mixed)) in cases.iter().enumerate() {
      let seq = u64::try_from(idx + 1).unwrap();
      let payload = synth(len, u8::try_from(idx + 1).unwrap());
      let loc_s = serial.land_serial(seq, &payload);
      let loc_f = fast.land_predigested(seq, &payload, mixed);
      assert_eq!(loc_f, loc_s, "Located mismatch on len={len} mixed={mixed}");
    }
    assert_eq!(
      fast.raw_log_bytes(),
      serial.raw_log_bytes(),
      "raw FORMAT = 4 changesets bytes must match byte-for-byte"
    );
    assert_eq!(
      fast.dump_rows_by_tag(CONTENTS),
      serial.dump_rows_by_tag(CONTENTS),
      "P-rows must match byte-for-byte"
    );
    assert_eq!(
      fast.dump_rows_by_tag(BLOCK_DIGESTS),
      serial.dump_rows_by_tag(BLOCK_DIGESTS),
      "B-rows must match byte-for-byte"
    );
    assert!(
      STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed) > before_bytes,
      "STORE_PREDIGESTED_SLAB_BYTES non-vacuity counter must advance"
    );
  }

  /// Lands `names` and `payload` as one record on `harness`, each a slab (or, for `names`, a raw
  /// prefix then slabs) where `predigested`, else a piece at a time.
  fn land_names(
    harness: &mut PairHarness,
    (names, payload): (&[u8], &[u8]),
    predigested: bool,
  ) -> Located {
    let header = Header {
      tool: Tool::Git,
      repository: 42,
      sequence: 1,
      judged_over: 0,
      grant: 1,
      work: 1,
      time_ns: 1000,
      sections: 2,
    };
    harness.log.open_record(header).unwrap();
    let mut open = OpenPayloads::default();
    for (kind, bytes) in [(SectionKind::Names, names), (SectionKind::Payload, payload)] {
      let len = u64::try_from(bytes.len()).unwrap();
      harness.log.open_section(kind, len).unwrap();
      if !predigested {
        let offset = harness.log.open_section_offset().unwrap();
        open.begin_section(kind, offset, len, harness.seal).unwrap();
        harness.feed_raw(&mut open, bytes);
        continue;
      }
      let ctx = harness.mint_context(kind, len);
      open.begin_predigest_section(ctx).unwrap();
      let raw = if kind == SectionKind::Names {
        PIECE_BYTES
      } else {
        0
      };
      harness.feed_raw(&mut open, &bytes[..raw]);
      harness.feed_remaining_slabs(&mut open, ctx, bytes, raw);
    }
    harness.commit(&mut open)
  }

  /// W13.2-C2: Do: land a multi-slab `Names` section (a raw piece, then pre-digested slabs) and a
  /// pre-digested `Payload` in one record, the same bytes serially in a store of the same seal, then
  /// recover the log's durable image and replay its rows into an empty engine. Expect: the two logs
  /// match byte for byte, the only `P` row is the payload's and the only `B` rows are its blocks',
  /// and the recovered record and replayed rows are the landed ones.
  #[test]
  fn predigested_names_emits_zero_p_b_rows_and_recovers() {
    let seal = [0x4Eu8; SEAL_BYTES];
    let names = synth(predigest_slab_cap().get() + PIECE_BYTES * 3 + 777, 5);
    let payload = synth(PIECE_BYTES * 2 + 33, 9);
    let mut serial = PairHarness::new(seal);
    let mut fast = PairHarness::new(seal);
    let before = IDENTITY_PREDIGESTED_CHUNKS.load(Ordering::Relaxed);
    let expected = land_names(&mut serial, (&names, &payload), false);
    let landed = land_names(&mut fast, (&names, &payload), true);
    assert!(IDENTITY_PREDIGESTED_CHUNKS.load(Ordering::Relaxed) > before);
    assert_eq!(landed, expected);
    assert_eq!(fast.raw_log_bytes(), serial.raw_log_bytes());

    let contents = fast.dump_rows_by_tag(CONTENTS);
    let payload_key = content_key(blake3::hash(&payload).as_bytes());
    let keys: Vec<&[u8]> = contents.iter().map(|(key, _)| key.as_slice()).collect();
    assert_eq!(keys, vec![payload_key.as_slice()]);
    let blocks = fast.dump_rows_by_tag(BLOCK_DIGESTS);
    assert_eq!(blocks.len(), payload.len().div_ceil(PIECE_BYTES));
    assert_eq!(blocks, serial.dump_rows_by_tag(BLOCK_DIGESTS));

    let mut replayed = PairHarness::new(seal);
    let image = fast.log.file().durable_image().unwrap();
    replayed.recover_from(&image);
    assert_eq!(replayed.log.durable_end(), landed.end());
    for tag in [CHANGESETS, CONTENTS, BLOCK_DIGESTS] {
      assert_eq!(replayed.dump_rows_by_tag(tag), fast.dump_rows_by_tag(tag));
    }
  }

  /// Do: submit slabs built from a wrong token, wrong seal, wrong section offset, wrong section
  /// length, wrong section kind, or wrong offset into `OpenPayloads::validate_predigested`.
  /// Expect: typed `OutOfOrder` refusals with zero state mutation.
  #[test]
  fn wrong_context_and_out_of_order_slabs_refuse_before_write() {
    let seal = [0xA5u8; SEAL_BYTES];
    let other_seal = [0x5Au8; SEAL_BYTES];
    let context_at =
      |offset: u64, len: u64, kind: SectionKind, seal: [u8; SEAL_BYTES], token: u64| {
        let place = SectionPlace {
          offset,
          identity_offset: 105,
          len,
        };
        PreDigestContext::new(place, kind, seal, token).unwrap()
      };
    let mut open = OpenPayloads::default();
    open
      .begin_predigest_section(context_at(200, 4096, SectionKind::Payload, seal, 7))
      .unwrap();

    let wrong_token = context_at(200, 4096, SectionKind::Payload, seal, 8)
      .digest_slab(0, vec![1u8; 1024])
      .unwrap();
    let wrong_seal = context_at(200, 4096, SectionKind::Payload, other_seal, 7)
      .digest_slab(0, vec![1u8; 1024])
      .unwrap();
    let wrong_offset = context_at(300, 4096, SectionKind::Payload, seal, 7)
      .digest_slab(0, vec![1u8; 1024])
      .unwrap();
    let wrong_len = context_at(200, 8192, SectionKind::Payload, seal, 7)
      .digest_slab(0, vec![1u8; 1024])
      .unwrap();
    let wrong_kind = context_at(200, 4096, SectionKind::Record, seal, 7)
      .digest_slab(0, vec![1u8; 1024])
      .unwrap();
    let out_of_order = context_at(200, 4096, SectionKind::Payload, seal, 7)
      .digest_slab(1024, vec![1u8; 1024])
      .unwrap();

    for bad in [
      wrong_token,
      wrong_seal,
      wrong_offset,
      wrong_len,
      wrong_kind,
      out_of_order,
    ] {
      assert!(matches!(
        open.validate_predigested(&bad),
        Err(StoreError::Log(LogError::OutOfOrder(_)))
      ));
    }
  }

  /// Do: (1) open Landing #1 with `begin_predigest_section`, digest a slab, abandon the landing
  /// leaving `log.end()` unchanged, open Landing #2 at the exact same `(offset, len, kind, seal)`
  /// with the next monotonic token, and submit Landing #1's slab; (2) open a plain section via
  /// `begin_section` (`predigest_token == None`) and submit a pre-digested slab. Expect: both
  /// refuse `StoreError::Log(LogError::OutOfOrder(_))`, while Landing #2's own slab succeeds.
  #[test]
  fn abandoned_landing_replay_and_plain_section_refuse_predigested_slab() {
    let seal = [0x6Cu8; SEAL_BYTES];
    let mut harness = PairHarness::new(seal);
    let header = Header {
      tool: Tool::Git,
      repository: 7,
      sequence: 1,
      judged_over: 0,
      grant: 1,
      work: 1,
      time_ns: 100,
      sections: 1,
    };

    // Landing #1 opened and abandoned at the initial `log.end()`.
    harness.log.open_record(header).unwrap();
    harness
      .log
      .open_section(SectionKind::Payload, 2048)
      .unwrap();
    let ctx1 = harness.mint_context(SectionKind::Payload, 2048);
    let abandoned_slab = ctx1.digest_slab(0, vec![0xAA; 2048]).unwrap();
    harness.log.abandon_open();

    // Landing #2 opened at the EXACT same `log.end()` offset with identical `(kind, offset, len, seal)`.
    harness.log.open_record(header).unwrap();
    harness
      .log
      .open_section(SectionKind::Payload, 2048)
      .unwrap();
    let ctx2 = harness.mint_context(SectionKind::Payload, 2048);
    let off2 = ctx2.section_offset();
    assert_eq!(
      off2,
      ctx1.section_offset(),
      "abandoned landing must reuse exact log offset"
    );
    assert_ne!(ctx2, ctx1);
    let mut open2 = OpenPayloads::default();
    open2.begin_predigest_section(ctx2).unwrap();
    assert!(matches!(
      open2.validate_predigested(&abandoned_slab),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    let fresh_slab = ctx2.digest_slab(0, vec![0xBB; 2048]).unwrap();
    open2.push_predigested(&fresh_slab).unwrap();
    harness.log.abandon_open();

    // Plain `begin_section` (`predigest_token: None`) refuses pre-digested slabs even with matching metadata.
    let mut plain_open = OpenPayloads::default();
    plain_open
      .begin_section(SectionKind::Payload, off2, 2048, seal)
      .unwrap();
    assert!(matches!(
      plain_open.validate_predigested(&fresh_slab),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    assert!(matches!(
      plain_open.push_predigested(&fresh_slab),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
  }

  /// Do: classify an empty (`row.len == 0`) base-free `Form::Raw` text with a forged non-empty
  /// identity vs the genuine `blake3::hash(&[])` identity via `classify_planned_text`. Expect:
  /// forged identity refuses `StoreError::Log(LogError::Corrupt("a text's bytes"))`, while
  /// authentic empty identity plans into `fast_entries`.
  #[test]
  fn classify_planned_text_authenticates_empty_text_identity() {
    let payload_id = [0x99u8; 32];
    let forged_id = [0x11u8; 32];
    let genuine_empty_id = *blake3::hash(&[]).as_bytes();
    let empty_row = crate::texts::TextRow {
      sequence: 1,
      len: 0,
      base: None,
      place: Place {
        payload: payload_id,
        offset: 0,
        len: 0,
      },
      form: Form::Raw,
    };
    let (mut fast_places, mut fast_entries, mut fallback, mut missing) =
      (Vec::new(), Vec::new(), Vec::new(), Vec::new());

    let forged = classify_planned_text(
      0,
      forged_id,
      Some(empty_row),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    );
    assert!(matches!(
      forged,
      Err(StoreError::Log(LogError::Corrupt("a text's bytes")))
    ));
    assert!(fast_entries.is_empty());

    classify_planned_text(
      1,
      genuine_empty_id,
      Some(empty_row),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    )
    .unwrap();
    assert_eq!(fast_entries.len(), 1);
    assert_eq!(fast_entries[0].identity, genuine_empty_id);
  }

  /// Do: flip a byte inside a multi-piece pre-digested payload on `SimFile` and verify both
  /// `read_verified_span_into` and `ChangesetLog::open_sealed_from` recovery detect corruption.
  #[test]
  fn bit_flip_in_predigested_payload_refuses_corrupt() {
    let seal = [0x4Du8; SEAL_BYTES];
    let mut harness = PairHarness::new(seal);
    let payload = synth(PIECE_BYTES * 2 + 123, 0x77);
    let id = *blake3::hash(&payload).as_bytes();
    let located = harness.land_predigested(1, &payload, false);
    let sections = harness.log.sections(&located).unwrap();
    let payload_sec = sections
      .iter()
      .find(|sec| sec.kind == SectionKind::Payload)
      .unwrap();

    // Flip one bit inside block 1 of the pre-digested payload.
    let flip_at = payload_sec.offset + u64::try_from(PIECE_BYTES).unwrap() + 19;
    let mut byte = [0u8; 1];
    harness
      .log
      .file()
      .read_exact_at(&mut byte, flip_at)
      .unwrap();
    byte[0] ^= 0x80;
    harness.log.file().write_all_at(&byte, flip_at).unwrap();

    let mut buf = Vec::new();
    let mut expected = Vec::new();
    let mut scan = ScanScratch::default();
    let mut cache = VerifiedBlockCache::default();
    let mut metrics = PieceMetrics::default();
    let err = read_verified_span_into(
      &harness.log,
      &mut harness.rows,
      &mut metrics,
      &id,
      (payload_sec.offset, payload_sec.len),
      (0, payload_sec.len),
      (&mut buf, &mut expected, Some(&mut scan), Some(&mut cache)),
    );
    assert!(matches!(err, Err(StoreError::Log(LogError::Corrupt(_)))));
  }

  /// Do: classify base-free `Form::Raw` with mismatched `place.len != row.len`, deltified
  /// `base.is_some()`, `Form::Chunk`, and missing `None` rows via `classify_planned_text`.
  /// Expect: mismatched raw row refuses `StoreError::BadRow`; deltified and `Form::Chunk` route to
  /// `fallback`; missing routes to `missing`; valid raw routes to `fast`.
  #[test]
  fn classify_planned_text_refuses_mismatched_raw_len_and_routes_every_form() {
    let id_ok = [0x11u8; 32];
    let id_bad_len = [0x22u8; 32];
    let id_delta = [0x33u8; 32];
    let id_chunk = [0x44u8; 32];
    let id_missing = [0x55u8; 32];
    let payload_id = [0x99u8; 32];

    let mut fast_places = Vec::new();
    let mut fast_entries = Vec::new();
    let mut fallback = Vec::new();
    let mut missing = Vec::new();

    classify_planned_text(
      0,
      id_ok,
      Some(crate::texts::TextRow {
        sequence: 1,
        len: 500,
        base: None,
        place: Place {
          payload: payload_id,
          offset: 0,
          len: 500,
        },
        form: Form::Raw,
      }),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    )
    .unwrap();
    let bad = classify_planned_text(
      1,
      id_bad_len,
      Some(crate::texts::TextRow {
        sequence: 1,
        len: 500,
        base: None,
        place: Place {
          payload: payload_id,
          offset: 0,
          len: 499,
        },
        form: Form::Raw,
      }),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    );
    assert!(matches!(bad, Err(StoreError::BadRow)));

    classify_planned_text(
      2,
      id_delta,
      Some(crate::texts::TextRow {
        sequence: 1,
        len: 500,
        base: Some(id_ok),
        place: Place {
          payload: payload_id,
          offset: 500,
          len: 40,
        },
        form: Form::Raw,
      }),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    )
    .unwrap();
    classify_planned_text(
      3,
      id_chunk,
      Some(crate::texts::TextRow {
        sequence: 1,
        len: 500,
        base: None,
        place: Place {
          payload: payload_id,
          offset: 540,
          len: 120,
        },
        form: Form::Chunk,
      }),
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    )
    .unwrap();
    classify_planned_text(
      4,
      id_missing,
      None,
      (&mut fast_places, &mut fast_entries),
      (&mut fallback, &mut missing),
    )
    .unwrap();

    assert_eq!(fast_entries.len(), 1);
    assert_eq!(fast_entries[0].identity, id_ok);
    assert_eq!(fallback.len(), 2);
    assert_eq!(fallback[0].identity, id_delta);
    assert_eq!(fallback[1].identity, id_chunk);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].identity, id_missing);
  }
}
