//! The repository's index on the version-control servers' shared tables (A-588 part 2; §4.17.3 "The repository's
//! index"; §4.17.1 "Objects" item 3, held by A-581's `slates-vcs`).
//!
//! Mercurial reads history by revision number, so a repository's objects keep a revlog's shape: the changelog, the
//! manifest log, and a log per file path, each numbering its revisions from 0 in the order the repository took them,
//! with a revision's parents and its link (the changeset that brought it) named by number \[B\]: `internals.revlogs`
//! ("references *always* refer to a previous entry"). Here every log is rows of one `slates-vcs` [`Index`], so the logs
//! are immutable content tables under a tail, shared by a fork, and folded by the shared rule; nothing of a log is held
//! anywhere else. The objects' bytes are content a push's quarantine admitted by [`HgNaming`], whose object rows (the
//! node, its content, its kind and length) [`HgIndex::commit_objects`] writes into the same index.
//!
//! **Rows.** Seven kinds, each key beginning with its kind's tag, so a key of one kind never equals a key of another,
//! whatever a path's length (A-649; git's rows keep the same rule, `o` and `p`). A raw node is never a key here: a file
//! log row of a 13-byte path is 20 bytes long, as a node is, so the quarantine's own `commit`, which keys an object's row
//! by its raw id, is never run on these rows.
//! - a log row: `L`, then the log's key (`c` the changelog, `m` the manifest log, `f`, a path and a NUL a file's log; a
//!   path holds no NUL, so one file's rows are contiguous and sort before a longer path's), then the revision's number
//!   big-endian, so a log's rows sort by number. Its payload: the node, the parents' numbers (none, [`NONE`], for the
//!   null node), 7.2's index flags and the text's length; then a changeset's manifest node, whether it closes its
//!   branch, and its branch's name; or a manifest's or file revision's link number and whether it has a metadata block.
//!   Its contents: a changeset's or manifest's text, or a file revision's bytes and then its block.
//! - a node row: `N`, the node, then the log's key: the revision's number in that log. One file node can stand in
//!   several file logs (two paths whose first revisions hold the same bytes hash alike), so a node row names its log.
//! - an object row: `O`, then the node. It names the object's root content, and its payload is the shared store's
//!   object payload, the kind and the length (`slates_vcs::object_payload`), so a node's kind and size are answered
//!   without its log.
//! - a marker row: `M`, then the marker's number, big-endian (A-649): the repository's obsolescence markers numbered in
//!   the order they arrived, as a log numbers its revisions, each naming a content that holds it alone in its format
//!   (`obsmarkers`' encoding: the version byte, then the marker). A marker is a fact never changed once made, so it is
//!   a row; the phase roots and bookmarks move with every push, and the shared index never rewrites a row, so they are
//!   the register's, not the index's.
//! - a log number row: `X`, then the log's key: the log's number (big-endian), given in the order logs were first
//!   sized ([`HgIndex::keep_sized`]), so a sized row names its log in four bytes, not its path.
//! - a payload-table row: `P`, then a monotonic payload index (`u32` big-endian): the 32-byte BLAKE3 identity of a
//!   landed changeset-store payload section, interned once per landed segment/changegroup so `S` rows reference it in
//!   four bytes.
//! - a sized row: `S`, the log's number and the revision's (each big-endian, so a log's rows are one range in order):
//!   the revision's chunk as a stream sends it, its length (`u32`) and where it begins among the log's chunks (`u64`),
//!   each little-endian (12 bytes on legacy span-only rows), optionally followed by its stored payload locator (29 bytes
//!   for a chunked revlog slice, `form = SIZED_FORM_CHUNK`; 33 bytes for a raw slice carrying `place_len: u32`,
//!   `form = SIZED_FORM_RAW`). A revision's chunk length and locator are known where it lands, so the row is inserted in
//!   the same fork as its log row, and a stream names its head and writes its entries with no count walk. Measured on
//!   the red's history: see [`SIZED_ROW_BYTES`].
//!
//! **Appending** ([`HgIndex::append_changesets`], [`HgIndex::append_revisions`]). A group is taken in the order it
//! arrives, as 7.2's `revlog.addgroup` takes a changegroup's \[C\]: a node the log holds already is passed over ("this
//! can happen if two branches make the same change"); any other revision's parents must be in its log already or
//! earlier in its group ("unknown parent"), a manifest's or file revision's link a changeset the changelog holds, and
//! it takes the log's next number. A group is checked whole before any of it is written and written as one batch, so a
//! refused group leaves the index as it was.
//!
//! **A log's length** is never kept apart from its rows: a log's numbers run from 0 without a gap, so its length is the
//! first number with no row, found in twice the logarithm of the length lookups ([`HgIndex::len`]). A fork or a
//! restart reads it from the rows themselves.
//!
//! **Bounds.** Every row is charged to the store's budget by the shared index; a number is 32 bits, with [`NONE`]
//! reserved, so a log full at `u32::MAX` revisions refuses more ([`Refused::LogFull`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use slates_vcs::{
  Batch, ContentId, ContentStore, Index, IndexRefused, Naming, NewRow, Quarantine, RowRef,
  object_payload, object_row,
};

use crate::node::{self, CollisionAttack};
use crate::{NODE_LEN, NULL_NODE, Node};

/// Format: a revision number's "none", the null parent (7.2's `nullrev`, -1, as an unsigned 32-bit number).
pub const NONE: u32 = u32::MAX;

/// Format: the kind of object a changeset is, as the shared store's object rows record it.
pub const CHANGESET: u8 = 1;

/// Format: the kind of object a manifest is.
pub const MANIFEST: u8 = 2;

/// Format: the kind of object a file revision is.
pub const FILE: u8 = 3;

/// Format: the first byte of a log row's key.
const LOG_ROW: u8 = b'L';

/// Format: the first byte of a node row's key.
const NODE_ROW: u8 = b'N';

/// Format: the first byte of an object row's key, which the node follows.
const OBJECT_ROW: u8 = b'O';

/// Format: the first byte of a marker row's key, which the marker's number follows, big-endian.
const MARKER_ROW: u8 = b'M';

/// Format: the first byte of a sealed chunk of the branch heads' endings' row key, which the chunk's number follows,
/// big-endian ([`Endings`]); before every log row, so no walk of a log's rows meets one.
const ENDINGS_ROW: u8 = b'E';

/// Format: the first byte of a payload-table row's key, which the payload index follows big-endian
/// (`P` < `S` < `X`, so `SizedStager` streams `P`, `S`, and `X` rows in one ascending sorted run).
const PAYLOAD_ROW: u8 = b'P';

/// Format: the first byte of a log number row's key, which the log's key follows (module docs).
const NUMBER_ROW: u8 = b'X';

/// Format: the first byte of a sized row's key, which the log's number and the revision's follow, big-endian (module
/// docs).
const SIZED_ROW: u8 = b'S';

/// Format: a payload-table row's key: its tag and its 32-bit big-endian payload index.
pub(crate) const PAYLOAD_KEY_BYTES: usize = 1 + REV_BYTES;

/// Format: a payload-table row's body: the 32-byte BLAKE3 identity of one landed `Payload` section.
pub(crate) const PAYLOAD_BODY_BYTES: usize = 32;

/// 32-byte BLAKE3 `Payload` section identity stored in `b'P'` payload-table rows.
pub(crate) type PayloadId = [u8; PAYLOAD_BODY_BYTES];

/// Derived: what the shared index charges a payload-table row in its tail.
pub(crate) const PAYLOAD_ROW_CHARGE: usize =
  PAYLOAD_KEY_BYTES + PAYLOAD_BODY_BYTES + 1 + slates_vcs::index::TAIL_SLOT_BYTES;

/// Format: a sized row's key: its tag, the log's number and the revision's.
pub(crate) const SIZED_KEY_BYTES: usize = 1 + REV_BYTES + REV_BYTES;

/// Format: a legacy span-only sized row's body: the chunk's length (`u32`) and its offset among the log's chunks (`u64`).
pub(crate) const SIZED_BODY_BYTES: usize = REV_BYTES + LEN_BYTES;

/// Format: a chunk-locator sized row's body: `chunk_len: u32`, `log_offset: u64`,
/// `payload_idx: u32`, `place_offset: u64`, `base_rev: u32`, and `form: u8` (`1` = Chunk, where
/// stored slice length equals `chunk_len`).
pub(crate) const SIZED_LOCATOR_BODY_BYTES: usize =
  SIZED_BODY_BYTES + REV_BYTES + LEN_BYTES + REV_BYTES + 1;

/// Format: a raw-locator sized row's body (`SIZED_LOCATOR_BODY_BYTES + place_len: u32`, 33 bytes):
/// carries `form = SIZED_FORM_RAW` plus the exact raw slice length in the unsegmented payload so
/// small incremental pushes (`push_inc`) also bypass `Want::Rows` cleanly (LR-1).
pub(crate) const SIZED_RAW_LOCATOR_BODY_BYTES: usize = SIZED_LOCATOR_BODY_BYTES + REV_BYTES;

/// Format: `form` byte inside a 33-byte sized row naming raw (uncompressed) payload bytes.
pub(crate) const SIZED_FORM_RAW: u8 = 0;

/// Format: `form` byte inside a 29-byte sized row naming an already-compressed revlog chunk.
pub(crate) const SIZED_FORM_CHUNK: u8 = 1;

/// Shape: maximum bytes a sized row adds per revision before the index table's own framing
/// ([`SIZED_KEY_BYTES`] and [`SIZED_RAW_LOCATOR_BODY_BYTES`]).
pub const SIZED_ROW_BYTES: usize = SIZED_KEY_BYTES + SIZED_RAW_LOCATOR_BODY_BYTES;

/// Derived: what the shared index charges a sized row in its tail: its key and body, the body's one-byte count of
/// contents (`slates_vcs::table::encode_body`, none here) and the tail's slot (`slates_vcs::index::TAIL_SLOT_BYTES`).
/// What a landing lends for its sized rows ([`HgIndex::sized_charge`]).
pub const SIZED_ROW_CHARGE: usize = SIZED_ROW_BYTES + 1 + slates_vcs::index::TAIL_SLOT_BYTES;

/// Format: fixed bytes of a file log's [`NUMBER_ROW`] key beyond its path: the tag
/// ([`NUMBER_ROW`]), file-log prefix ([`FILE_KEY`]), and trailing NUL ([`PATH_END`]).
const NUMBER_KEY_FIXED_BYTES: usize = 1 + 2;

/// Format: keys stored per table fence in `slates_vcs::index::SortedRunBuilder::flush_table`
/// (`first_key` and `last_key`).
const FENCE_KEY_COPIES: usize = 2;

/// Derived: copies of each file log's path charged across a worst-case multi-table
/// [`slates_vcs::index::SortedRunBuilder`] run (one in the table entry plus two in the table's
/// `first_key` and `last_key` fence copies).
const NUMBER_PATH_COPIES: u64 = 3;

/// Derived: what the shared index charges a log's number row in its tail, its path's bytes apart:
/// its fixed key bytes ([`NUMBER_KEY_FIXED_BYTES`]), its body (the number) and the body's count of
/// contents, and the tail's slot.
const NUMBER_ROW_CHARGE: usize =
  NUMBER_KEY_FIXED_BYTES + REV_BYTES + 1 + slates_vcs::index::TAIL_SLOT_BYTES;

/// Derived: worst-case per-log table framing and fixed fence overhead when a log's [`NUMBER_ROW`]
/// occupies a table boundary in [`slates_vcs::index::SortedRunBuilder`]: one table frame, one
/// fence slot, and [`FENCE_KEY_COPIES`] copies of [`NUMBER_KEY_FIXED_BYTES`].
const NUMBER_ROW_TABLE_OVERHEAD: usize = slates_vcs::table::TABLE_FRAME_BYTES
  + slates_vcs::index::FENCE_SLOT_BYTES
  + FENCE_KEY_COPIES * NUMBER_KEY_FIXED_BYTES;

/// Derived: two runs covered by [`SIZED_RUN_OVERHEAD`] (the newly streamed sorted run plus
/// sealing any pre-existing unsealed tail before attaching it).
const SIZED_RUN_SEAL_FACTOR: usize = 2;

/// Derived: fixed per-run framing overhead when streaming sized rows via
/// [`slates_vcs::index::SortedRunBuilder`] (one table frame, one fence slot, [`FENCE_KEY_COPIES`]
/// sized keys for an `S`-only boundary fence, and one key-filter rounding word, multiplied by
/// [`SIZED_RUN_SEAL_FACTOR`] to cover sealing any pre-existing tail before attaching the run).
const SIZED_RUN_OVERHEAD: usize = SIZED_RUN_SEAL_FACTOR
  * (slates_vcs::table::TABLE_FRAME_BYTES
    + slates_vcs::index::FENCE_SLOT_BYTES
    + FENCE_KEY_COPIES * SIZED_KEY_BYTES
    + core::mem::size_of::<u64>());

/// Format: the changelog's log key.
const CHANGELOG_KEY: u8 = b'c';

/// Format: the manifest log's log key.
const MANIFEST_KEY: u8 = b'm';

/// Format: the first byte of a file log's key, before its path and a NUL.
const FILE_KEY: u8 = b'f';

/// Format: the byte after a file log's path.
const PATH_END: u8 = 0;

/// Format: the bytes of a revision number.
pub(crate) const REV_BYTES: usize = 4;

/// Format: the bytes of 7.2's index flags.
const FLAGS_BYTES: usize = 2;

/// Format: the bytes of a text's length.
const LEN_BYTES: usize = 8;

/// Format: the payload every log row begins with: the node, two parents, the flags and the length.
const COMMON_BYTES: usize = NODE_LEN + REV_BYTES + REV_BYTES + FLAGS_BYTES + LEN_BYTES;

/// Format: what a changeset row's payload holds after the common part, before its branch: the manifest's node and
/// whether it closes its branch.
const CHANGESET_BYTES: usize = COMMON_BYTES + NODE_LEN + 1;

/// Format: a manifest's or file revision's row payload: the common part, the link, whether it has a block, then its
/// delta's base (A-729: a manifest's previous revision, [`NONE`] for a whole text), its content's length when it is a
/// delta, and its chain's delta bytes since the whole text it rests on.
const REVISION_BYTES: usize = COMMON_BYTES + REV_BYTES + 1 + REV_BYTES + LEN_BYTES + LEN_BYTES;

#[cfg(test)]
std::thread_local! {
  /// Non-vacuity counter: each previous manifest text an append rebuilt from its chain, not handed by its caller.
  pub(crate) static PREVIOUS_REBUILT: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// A log of the repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Log<'a> {
  /// The changelog.
  Changelog,
  /// The manifest log (flat manifests: one).
  Manifest,
  /// The log of the file at a path.
  File(&'a [u8]),
}

/// Shape: two 64-byte cache lines hold every changelog, manifest, node, marker, and endings key
/// plus file log keys for paths up to 120 bytes inline on the stack without heap allocation.
const INLINE_KEY_CAP: usize = 128;

/// An index lookup key kept inline on the stack up to [`INLINE_KEY_CAP`] bytes, spilling to one
/// exact-capacity `Vec<u8>` only for long file paths.
enum SmallKey {
  Inline { buf: [u8; INLINE_KEY_CAP], len: u8 },
  Heap(Vec<u8>),
}

impl SmallKey {
  /// Builds a key of `exact_len` bytes using `fill` (which must write `exact_len` bytes).
  fn build(exact_len: usize, fill: impl FnOnce(&mut [u8])) -> Self {
    if exact_len <= INLINE_KEY_CAP {
      let mut buf = [0u8; INLINE_KEY_CAP];
      if let Some(slice) = buf.get_mut(..exact_len) {
        fill(slice);
      }
      Self::Inline {
        buf,
        len: u8::try_from(exact_len).unwrap_or(0),
      }
    } else {
      let mut vec = vec![0u8; exact_len];
      fill(&mut vec);
      Self::Heap(vec)
    }
  }

  /// Borrows the key bytes.
  fn as_slice(&self) -> &[u8] {
    match self {
      Self::Inline { buf, len } => buf.get(..usize::from(*len)).unwrap_or_default(),
      Self::Heap(vec) => vec.as_slice(),
    }
  }
}

impl Log<'_> {
  /// Exact byte length of this log's key portion.
  fn key_len(&self) -> usize {
    match self {
      Self::Changelog | Self::Manifest => 1,
      Self::File(path) => path.len().saturating_add(2),
    }
  }

  /// Writes this log's key portion into `dst` (which must be `self.key_len()` bytes long).
  fn write_key(&self, dst: &mut [u8]) {
    match self {
      Self::Changelog => {
        if let Some(first) = dst.first_mut() {
          *first = CHANGELOG_KEY;
        }
      }
      Self::Manifest => {
        if let Some(first) = dst.first_mut() {
          *first = MANIFEST_KEY;
        }
      }
      Self::File(path) => {
        let end = 1usize.saturating_add(path.len());
        if let Some(first) = dst.first_mut() {
          *first = FILE_KEY;
        }
        if let Some(mid) = dst.get_mut(1..end) {
          mid.copy_from_slice(path);
        }
        if let Some(last) = dst.get_mut(end) {
          *last = PATH_END;
        }
      }
    }
  }

  /// Stack-preferred key of this log's row numbered `rev` (zero heap allocation for paths <= 120 B).
  fn row_key_small(&self, rev: u32) -> SmallKey {
    let log_len = self.key_len();
    let mid_end = 1usize.saturating_add(log_len);
    let total = mid_end.saturating_add(REV_BYTES);
    SmallKey::build(total, |buf| {
      if let Some(first) = buf.first_mut() {
        *first = LOG_ROW;
      }
      if let Some(mid) = buf.get_mut(1..mid_end) {
        self.write_key(mid);
      }
      if let Some(tail) = buf.get_mut(mid_end..total) {
        tail.copy_from_slice(&rev.to_be_bytes());
      }
    })
  }

  /// Stack-preferred key of `node`'s row in this log (zero heap allocation for paths <= 105 B).
  fn node_key_small(&self, node: &Node) -> SmallKey {
    let log_len = self.key_len();
    let node_end = 1usize.saturating_add(NODE_LEN);
    let total = node_end.saturating_add(log_len);
    SmallKey::build(total, |buf| {
      if let Some(first) = buf.first_mut() {
        *first = NODE_ROW;
      }
      if let Some(mid) = buf.get_mut(1..node_end) {
        mid.copy_from_slice(node);
      }
      if let Some(tail) = buf.get_mut(node_end..total) {
        self.write_key(tail);
      }
    })
  }

  /// Owned key of this log's row numbered `rev` (single exact-capacity allocation, zero reallocs).
  fn row_key(&self, rev: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(self.key_len().saturating_add(REV_BYTES).saturating_add(1));
    key.push(LOG_ROW);
    self.push_key(&mut key);
    key.extend_from_slice(&rev.to_be_bytes());
    key
  }

  /// Owned key of `node`'s row in this log (single exact-capacity allocation, zero reallocs).
  fn node_key(&self, node: &Node) -> Vec<u8> {
    let mut key = Vec::with_capacity(self.key_len().saturating_add(NODE_LEN).saturating_add(1));
    key.push(NODE_ROW);
    key.extend_from_slice(node);
    self.push_key(&mut key);
    key
  }

  /// Appends this log's key portion to `out`.
  fn push_key(&self, out: &mut Vec<u8>) {
    match self {
      Self::Changelog => out.push(CHANGELOG_KEY),
      Self::Manifest => out.push(MANIFEST_KEY),
      Self::File(path) => {
        out.push(FILE_KEY);
        out.extend_from_slice(path);
        out.push(PATH_END);
      }
    }
  }
}

/// A changeset to append: its node, parents, 7.2's index flags, its text's length and content, and what the changelog
/// row keeps of its text (its manifest's node, whether it closes its branch, its branch's name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewChangeset<'a> {
  /// The node.
  pub node: Node,
  /// The first parent's node.
  pub p1: Node,
  /// The second parent's node.
  pub p2: Node,
  /// 7.2's index flags.
  pub flags: u16,
  /// The text's length.
  pub len: u64,
  /// The text, held as content.
  pub text: ContentId,
  /// The manifest's node.
  pub manifest: Node,
  /// Whether it closes its branch (the `close` extra).
  pub closed: bool,
  /// Its branch's name (the `branch` extra, `default` without one).
  pub branch: &'a [u8],
}

/// A manifest or file revision to append: its node, parents, link (the changeset that brought it), 7.2's index flags,
/// its length, and its content: a manifest's text, or a file revision's bytes and its metadata block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewRevision {
  /// The node.
  pub node: Node,
  /// The first parent's node.
  pub p1: Node,
  /// The second parent's node.
  pub p2: Node,
  /// The node of the changeset that brought it.
  pub link: Node,
  /// 7.2's index flags.
  pub flags: u16,
  /// The text's length, its block included.
  pub len: u64,
  /// The text, or a file revision's bytes, held as content.
  pub bytes: ContentId,
  /// A file revision's metadata block, held as content, when it has one.
  pub block: Option<ContentId>,
}

/// A changelog row, read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangesetRow<'s> {
  /// The node.
  pub node: Node,
  /// The first parent's number, or [`NONE`].
  pub p1: u32,
  /// The second parent's number, or [`NONE`].
  pub p2: u32,
  /// 7.2's index flags.
  pub flags: u16,
  /// The text's length.
  pub len: u64,
  /// The text.
  pub text: ContentId,
  /// The manifest's node.
  pub manifest: Node,
  /// Whether it closes its branch.
  pub closed: bool,
  /// Its branch's name.
  pub branch: &'s [u8],
}

/// A revision's chunk as a stream sends it, kept where the revision lands (goal 93, cut 2, main 01a20182's rulings of
/// 2026-11-27 18:56 and 18:58: the kept rendered length): its chunk's length and where it begins among its log's chunks,
/// the two numbers its index entry names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkSpan {
  /// Where its chunk begins among its log's chunks.
  pub offset: u64,
  /// Its chunk's length.
  pub len: u32,
}

/// Stored chunk locator persisted in a 29-byte (chunk) or 33-byte (raw) sized (`b'S'`) row so
/// streaming resolves `StoredPlace` and delta `base_rev` directly from [`HgIndex`] without
/// querying `Store` `I` rows or building `FirstBase` hash tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizedLocator {
  /// Index into `HgIndex` `b'P'` payload-table rows ([`HgIndex::payload_id`]).
  pub payload_idx: u32,
  /// Byte offset of this revision's stored bytes inside the payload section.
  pub place_offset: u64,
  /// Byte length of this revision's stored slice inside the payload section (equal to
  /// `ChunkSpan.len` when `chunk == true`; exact raw slice length when `chunk == false`).
  pub place_len: u32,
  /// Revision number in the same log whose text is this delta's base, or [`NONE`] for whole.
  pub base_rev: u32,
  /// Whether the stored bytes at `(payload_idx, place_offset)` are already a revlog chunk (`true`)
  /// or raw delta/whole bytes (`false`).
  pub chunk: bool,
}

/// Decoded sized (`b'S'`) row: always holds [`ChunkSpan`], plus an optional [`SizedLocator`] on
/// 29-byte (chunk) or 33-byte (raw) locator rows (`None` on legacy 12-byte span-only rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizedEntry {
  /// The revision's revlog chunk offset and length.
  pub span: ChunkSpan,
  /// Direct stored payload locator when persisted (29-byte chunk or 33-byte raw `S` row); `None`
  /// on legacy 12-byte span-only rows.
  pub locator: Option<SizedLocator>,
}

/// What a stream's head names (7.2's `generatev1`), kept as revisions land: its files and their bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
  /// The files.
  pub files: u64,
  /// Their bytes.
  pub bytes: u64,
}

/// Exact stream totals maintained alongside [`Rendered`], including the exact sum of per-file
/// header bytes for V1 (`stream_out`) and V2 (`stream2`) framing so uncompressed streams expose an
/// exact `Content-Length` before the first body byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderedExact {
  /// The store files.
  pub files: u64,
  /// Their raw file bytes.
  pub bytes: u64,
  /// Exact sum of V1 `stream_out` per-file header lines (`<encoded_path>\0<size>\n`).
  pub v1_head_bytes: u64,
  /// Exact sum of V2 `stream2` per-file entry headers (`b's' + uvarint(name) + uvarint(size) + name`).
  pub v2_head_bytes: u64,
}

/// A revision's place as the changeset store keeps it, to be sized where it lands ([`HgIndex::keep_sized`]): its bytes as
/// they lie, sized as the stream compresses them, or a revlog chunk already, sized by its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placed<'b> {
  /// Its delta or whole as it is.
  Raw(&'b [u8]),
  /// A revlog chunk as stock stores it, this long.
  Chunk(u64),
}

/// A log's row as a stream's index entry reads it ([`HgIndex::numbers_from`]): its number, its parents' and its link's
/// numbers (a changeset links to itself), its node, its flags and its text's length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryNumbers {
  /// Its number in its log.
  pub rev: u32,
  /// Its parents' numbers, [`NONE`] for none, as the rows keep them.
  pub parents: [u32; 2],
  /// The changeset's number it links to.
  pub link: u32,
  /// Its node.
  pub node: Node,
  /// Its flags.
  pub flags: u16,
  /// Its text's length.
  pub len: u64,
}

/// A manifest's or file revision's row, read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevisionRow {
  /// The node.
  pub node: Node,
  /// The first parent's number in its log, or [`NONE`].
  pub p1: u32,
  /// The second parent's number in its log, or [`NONE`].
  pub p2: u32,
  /// The number of the changeset that brought it.
  pub link: u32,
  /// 7.2's index flags.
  pub flags: u16,
  /// The text's length, its block included.
  pub len: u64,
  /// The text, or a file revision's bytes; a manifest kept as a delta, the delta (A-729: [`HgIndex::revision_text`]
  /// reads the text).
  pub bytes: ContentId,
  /// A file revision's metadata block.
  pub block: Option<ContentId>,
  /// The revision its content is a delta against, [`NONE`] for a whole text.
  pub base: u32,
  /// The delta's length, where its content is one.
  pub stored: u64,
  /// The delta bytes of its chain since the whole text it rests on.
  pub chain: u64,
}

/// Why a group was refused; nothing of it was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
  /// A parent neither in the log nor earlier in the group (7.2: "unknown parent"; §4.17.3 `MissingObject`).
  MissingParent {
    /// The parent's node.
    node: Node,
  },
  /// A link that names no changeset the changelog holds (§4.17.3 `MissingObject`).
  MissingLink {
    /// The changeset's node.
    node: Node,
  },
  /// The log holds `u32::MAX` revisions already, the most a number can name beside [`NONE`].
  LogFull,
  /// A manifest's text the index could not read back to keep the next one as its delta (A-729): its number.
  Unread {
    /// The revision.
    rev: u32,
  },
  /// The shared index refused (its budget, or a row it holds that differs).
  Index(IndexRefused),
  /// An object whose id is not a node's twenty bytes.
  NotANode {
    /// The id's length.
    len: u64,
  },
  /// A sizing out of its log's order ([`HgIndex::keep_sized`]): revision `rev` is sized already, or is past the log's
  /// last revision.
  SizedOutOfOrder {
    /// The revision.
    rev: u32,
  },
  /// A chunk longer than an index entry can name (`u32`), or one the compressor refused to size.
  Unsizable {
    /// The revision.
    rev: u32,
  },
  /// The kept totals ran past their arithmetic: a sizing that does not follow what was kept.
  RenderedOverflow,
}

impl From<IndexRefused> for Refused {
  fn from(refused: IndexRefused) -> Self {
    Self::Index(refused)
  }
}

/// Why [`HgNaming`] would not name an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamingRefused {
  /// A context shorter than two parents.
  Context {
    /// Its length.
    len: u64,
  },
  /// A known SHA-1 collision attack in the parents and text (7.2: "sha1 collision attack detected").
  CollisionAttack(CollisionAttack),
}

/// Mercurial's naming for the shared store's arrival check: a node, the SHA-1 of the parents and the text, with
/// collision detection ([`node::compute_prefixed`]). Its context is the two parents, then whatever the text holds before
/// the object's own bytes: a file revision's metadata block between its markers ([`naming_context`]), so a file
/// revision's content is the file's bytes alone, the same content as the file in every tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HgNaming;

impl Naming for HgNaming {
  type Id = Node;
  type Refused = NamingRefused;

  fn name(&self, _kind: u8, context: &[u8], bytes: &[u8]) -> Result<Node, NamingRefused> {
    let short = || NamingRefused::Context {
      len: crate::read::to_u64(context.len()),
    };
    let (p1, rest) = context.split_first_chunk::<NODE_LEN>().ok_or_else(short)?;
    let (p2, prefix) = rest.split_first_chunk::<NODE_LEN>().ok_or_else(short)?;
    node::compute_prefixed(p1, p2, prefix, bytes).map_err(NamingRefused::CollisionAttack)
  }
}

/// Appends the context [`HgNaming`] reads: the parents, then a file revision's metadata block between its markers when
/// it has one.
pub fn naming_context(p1: &Node, p2: &Node, block: Option<&[u8]>, out: &mut Vec<u8>) {
  out.extend_from_slice(p1);
  out.extend_from_slice(p2);
  if let Some(block) = block {
    out.extend_from_slice(crate::filerev::MARKER);
    out.extend_from_slice(block);
    out.extend_from_slice(crate::filerev::MARKER);
  }
}

/// A revision a group will add: its log row's payload and contents, its number, and its node.
struct Planned {
  /// Its number.
  rev: u32,
  /// Its node.
  node: Node,
  /// Its log row's payload.
  payload: Vec<u8>,
  /// Its log row's contents.
  contents: Vec<ContentId>,
}

/// Every branch's heads in the changelog an index holds, by 7.2's rule (`crate::serve::discovery::branch_head_revs`:
/// "a branchhead is a revision such that no descendant is on the same branch", closed heads kept), kept up to date as
/// each changeset is appended (goal 93, main's ruling of 2026-11-23: `branchmap`, a `lookup` of a branch name and `heads`
/// read them in O(branches), where each walked the whole history in one step: 155-161 ms of CPU on CI's x86 runner, a
/// 348 ms step). Every changeset reaches an index through [`HgIndex::append_changesets`], a push's intake, an import, a
/// re-base, a replay and a made changeset alike, a revision a step, so keeping them costs each append its own revision's
/// work and no step of its own.
///
/// **Adding a revision** `r` on branch `b`: a parent on `b` that was a head is one no more (it has a child on `b`); a
/// head of `b` that `r` descends from through other branches is one no more either, so from each parent on another
/// branch its ancestors are walked down to `b`'s lowest head, the heads met ended (7.2's `uncertain` walk, from its
/// highest such parent to `floorrev`). A parent on `b` that was no head ends nothing: whatever it descends from on `b`
/// had a descendant on `b` already. Then `r` is a head. No head is ever made by another branch's revision, and none comes
/// back, so the heads after each append are the rule's over the changelog so far.
///
/// **A view that leaves changesets out** (goal 93, evolution: a hidden or secret changeset, every one at or after the
/// view's first changeset that is not public, `first`). Every changeset below `first` is served, so the served heads
/// are the rule's over the changelog's first `first` revisions with the served ones after appended ([`Self::served`]).
/// Those revisions' heads are today's heads below `first` and every head a revision at or after `first` ended, since a
/// head ended once is never one again: each append's endings are kept in the order they happen ([`Endings`]), so they
/// are read back from `first` on alone. The served answer then costs the tail's endings and the served tail's appends,
/// never a walk of the history. A full chunk of endings is sealed into a row of the index ([`Endings`]), so a fork
/// shares the sealed ones as it shares every row, by the tables' identity, and copies only the open chunk.
#[derive(Clone, Debug, Default)]
pub struct BranchHeads {
  /// Each branch's heads, by number.
  heads: BTreeMap<Vec<u8>, BTreeSet<u32>>,
  /// Every head an append ended, in append order.
  endings: Endings,
  /// How many times they answered for a view (`crate::serve::Repository::maintained_branch_heads`): the non-vacuity
  /// count a test reads, so a fallback to the walk cannot pass silently.
  answered: core::cell::Cell<u64>,
  /// The most revisions one append's walk through other branches read (main's order of 2026-11-23: a walk down to an
  /// old head is one append's work, so it is counted, and sliced where it runs past a step's worth).
  longest_walk: u64,
}

impl BranchHeads {
  /// Total number of current branch heads across all branches (read-only, zero allocation).
  pub fn head_count(&self) -> usize {
    self.heads.values().map(BTreeSet::len).sum()
  }

  /// Exact count of branch heads for the changelog prefix `0..first` (read-only, zero allocation)
  /// so callers can charge admission before allocating the returned revision list.
  pub(crate) fn prefix_head_count(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    first: u32,
  ) -> Result<usize, Refused> {
    let mut count: usize = self
      .heads
      .values()
      .map(|revs| revs.range(..first).count())
      .sum();
    self
      .endings
      .visit_from((index, store), first, |(_, ended)| {
        if ended < first {
          count = count.saturating_add(1);
        }
      })?;
    Ok(count)
  }

  /// Sorted branch-head revision numbers for the changelog prefix `0..first`, matching
  /// [`BranchHeads::served`] with an empty served tail while allocating only the output `Vec`
  /// (sized by [`BranchHeads::prefix_head_count`] so callers can charge admission beforehand).
  pub(crate) fn prefix_heads(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    first: u32,
    capacity: usize,
  ) -> Result<Vec<u32>, Refused> {
    let mut revs = Vec::with_capacity(capacity);
    for heads in self.heads.values() {
      revs.extend(heads.range(..first).copied());
    }
    self
      .endings
      .visit_from((index, store), first, |(_, ended)| {
        if ended < first {
          revs.push(ended);
        }
      })?;
    self.answered.set(self.answered.get().saturating_add(1));
    revs.sort_unstable();
    revs.dedup();
    Ok(revs)
  }

  /// Every branch's heads, by number, lowest first, without incrementing the view-answer counter
  /// (used by internal maintenance such as tip-residency tracking so view non-vacuity checks stay
  /// exact).
  pub fn head_revs(&self) -> Vec<u32> {
    let mut revs: Vec<u32> = self.heads.values().flatten().copied().collect();
    revs.sort_unstable();
    revs
  }

  /// Every branch's heads, by number, lowest first, as `branch_head_revs` lists them; counted as an answer.
  pub fn answer(&self) -> Vec<u32> {
    self.answered.set(self.answered.get().saturating_add(1));
    self.head_revs()
  }

  /// How many times they answered.
  pub fn answered(&self) -> u64 {
    self.answered.get()
  }

  /// The most revisions one append's walk through other branches read, over the index's life (its forks' included).
  pub fn longest_walk(&self) -> u64 {
    self.longest_walk
  }

  /// Notes changeset `rev` on `branch` with parents `p1` and `p2` (numbers, [`NONE`] for none) appended to `index`,
  /// every changeset before it held already (module docs of [`BranchHeads`]).
  fn add(
    &mut self,
    (index, store): (&HgIndex, &ContentStore),
    (rev, branch, parents): (u32, &[u8], [u32; 2]),
  ) -> Result<(), Refused> {
    self.add_with(
      |at| {
        index
          .changeset(store, at)
          .map(|row| (std::borrow::Cow::Borrowed(row.branch), [row.p1, row.p2]))
          .ok_or(Refused::Unread { rev: at })
      },
      (rev, branch, parents),
    )
  }

  /// Notes changeset `rev` on `branch` with parents `parents` using `lookup` to read ancestor
  /// `(branch, [p1, p2])`, allowing pre-commit bulk head updates before rows enter `self.rows`.
  fn add_with<'a>(
    &mut self,
    lookup: impl Fn(u32) -> Result<(std::borrow::Cow<'a, [u8]>, [u32; 2]), Refused>,
    (rev, branch, parents): (u32, &[u8], [u32; 2]),
  ) -> Result<(), Refused> {
    let endings = &mut self.endings;
    let walked = note_with(&mut self.heads, &lookup, (rev, branch, parents), |ended| {
      endings.push((rev, ended))
    })?;
    self.longest_walk = self.longest_walk.max(walked);
    Ok(())
  }

  /// The served view's heads where it serves every changeset below `first` and, from `first` on, the changelog's
  /// revisions `served` alone, in order (module docs, "A view that leaves changesets out"), by changelog number, lowest
  /// first; counted as an answer. Refused for a row `index` cannot read.
  pub fn served(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    first: u32,
    served: impl Iterator<Item = u32>,
  ) -> Result<Vec<u32>, Refused> {
    let mut heads: BTreeMap<Vec<u8>, BTreeSet<u32>> = BTreeMap::new();
    for (branch, revs) in &self.heads {
      let below: BTreeSet<u32> = revs.range(..first).copied().collect();
      if !below.is_empty() {
        heads.insert(branch.clone(), below);
      }
    }
    for (_, ended) in self.endings.from((index, store), first)? {
      if ended >= first {
        continue;
      }
      let row = index
        .changeset(store, ended)
        .ok_or(Refused::Unread { rev: ended })?;
      heads.entry(row.branch.to_vec()).or_default().insert(ended);
    }
    for rev in served {
      let row = index.changeset(store, rev).ok_or(Refused::Unread { rev })?;
      note(
        &mut heads,
        (index, store),
        (rev, row.branch, [row.p1, row.p2]),
        |_| {},
      )?;
    }
    self.answered.set(self.answered.get().saturating_add(1));
    let mut revs: Vec<u32> = heads.values().flatten().copied().collect();
    revs.sort_unstable();
    Ok(revs)
  }
}

/// Notes changeset `rev` on `branch` with parents `parents` appended to `by_branch`'s heads (module docs of
/// [`BranchHeads`]), every head it ends handed to `ended`: how many revisions its walk through other branches read.
fn note(
  by_branch: &mut BTreeMap<Vec<u8>, BTreeSet<u32>>,
  (index, store): (&HgIndex, &ContentStore),
  (rev, branch, parents): (u32, &[u8], [u32; 2]),
  ended: impl FnMut(u32),
) -> Result<u64, Refused> {
  let lookup = |at: u32| {
    index
      .changeset(store, at)
      .map(|row| (std::borrow::Cow::Borrowed(row.branch), [row.p1, row.p2]))
      .ok_or(Refused::Unread { rev: at })
  };
  note_with(by_branch, &lookup, (rev, branch, parents), ended)
}

/// Notes changeset `rev` on `branch` with parents `parents` into `by_branch` using `lookup` for
/// ancestor `(branch, [p1, p2])`, returning how many other-branch revisions were walked.
fn note_with<'a>(
  by_branch: &mut BTreeMap<Vec<u8>, BTreeSet<u32>>,
  lookup: &impl Fn(u32) -> Result<(std::borrow::Cow<'a, [u8]>, [u32; 2]), Refused>,
  (rev, branch, parents): (u32, &[u8], [u32; 2]),
  mut ended: impl FnMut(u32),
) -> Result<u64, Refused> {
  let mut walked = 0;
  let heads = by_branch.entry(branch.to_vec()).or_default();
  let mut others: Vec<u32> = Vec::new();
  for parent in parents.into_iter().filter(|parent| *parent != NONE) {
    let (parent_branch, _) = lookup(parent)?;
    if parent_branch.as_ref() == branch {
      if heads.remove(&parent) {
        ended(parent);
      }
    } else {
      others.push(parent);
    }
  }
  if let Some(&floor) = heads.first().filter(|_| !others.is_empty()) {
    walked = walk_ended_with(heads, lookup, (&others, floor), &mut ended)?;
  }
  heads.insert(rev);
  Ok(walked)
}

/// Ends each of a branch's `heads` that an ancestor of a parent from another branch (`others`) is, walking those
/// ancestors down to the branch's lowest head `floor`, each once from the highest (every head among them has the
/// appended revision for a descendant on its branch), each head ended handed to `ended`: how many revisions it read.
fn walk_ended_with<'a>(
  heads: &mut BTreeSet<u32>,
  lookup: &impl Fn(u32) -> Result<(std::borrow::Cow<'a, [u8]>, [u32; 2]), Refused>,
  (others, floor): (&[u32], u32),
  ended: &mut impl FnMut(u32),
) -> Result<u64, Refused> {
  let mut walked = 0_u64;
  let mut reach: BTreeSet<u32> = others
    .iter()
    .copied()
    .filter(|parent| *parent >= floor)
    .collect();
  while let Some(at) = reach.pop_last() {
    if at < floor {
      break;
    }
    walked = walked.saturating_add(1);
    if heads.remove(&at) {
      ended(at);
    }
    let (_, parents) = lookup(at)?;
    reach.extend(
      parents
        .into_iter()
        .filter(|parent| *parent != NONE && *parent >= floor),
    );
    if heads.is_empty() {
      break;
    }
  }
  Ok(walked)
}

/// Shape: the most endings a sealed chunk of [`Endings`] holds: what a fork copies of them at most, 4 KiB. Fewer where
/// the store's window is smaller, since a row is at most a window's table ([`endings_a_chunk`]).
const ENDINGS_CHUNK: usize = 512;

/// Shape: a bound on a sealed chunk's row beyond its endings: a table's frame, the row's offset, its key's length, its
/// key and its body's count (42 bytes, `slates_vcs`'s table encoding), rounded up.
const ENDINGS_ROW_FRAME: usize = 64;

/// Format: the bytes of one ending in a sealed chunk's row: the appended revision, then the head, each little-endian.
const ENDING_BYTES: usize = 8;

/// One head an append ended: the appended revision, and the head.
type Ending = (u32, u32);

/// Every head the changelog's appends ended, in append order, so by appended revision ([`BranchHeads`], "A view that
/// leaves changesets out"): each full chunk of [`ENDINGS_CHUNK`] sealed into a row of the index (its key
/// [`ENDINGS_ROW`] and the chunk's number), immutable once written, so the index owns it once and a fork shares it by
/// the tables' identity; and the open chunk, which a fork copies. About one ending a changeset: an append ends its
/// parent on its branch at most, and a walk's ending is a merge's.
#[derive(Clone, Debug, Default)]
struct Endings {
  /// How many chunks are sealed: their rows are numbered from 0.
  sealed: u32,
  /// The endings after them.
  open: Vec<Ending>,
}

impl Endings {
  /// Keeps `ending`, after every one before it.
  fn push(&mut self, ending: Ending) {
    self.open.push(ending);
  }

  /// First sealed chunk number whose last ending has `by >= rev` (or `self.sealed` if none).
  fn first_chunk_from(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    rev: u32,
  ) -> Result<u32, Refused> {
    let (mut low, mut high) = (0_u32, self.sealed);
    while low < high {
      let middle = low.midpoint(high);
      let last = ending_chunk_last_by((index, store), middle, rev)?;
      if last < rev {
        low = middle.saturating_add(1);
      } else {
        high = middle;
      }
    }
    Ok(low)
  }

  /// Visits every ending `(by, ended)` with `by >= rev` in append order without heap allocation.
  fn visit_from(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    rev: u32,
    mut visit: impl FnMut(Ending),
  ) -> Result<(), Refused> {
    let start = self.first_chunk_from((index, store), rev)?;
    for number in start..self.sealed {
      visit_ending_chunk((index, store), number, rev, &mut visit)?;
    }
    for &ending in &self.open {
      if ending.0 >= rev {
        visit(ending);
      }
    }
    Ok(())
  }

  /// The endings by revisions at or after `rev` that `index` holds, in their order: the sealed chunks from the first
  /// whose last ending is by `rev` or after (found by a search of the chunks' rows), then the open chunk. Refused for a
  /// sealed chunk's row `index` does not hold whole.
  fn from(
    &self,
    (index, store): (&HgIndex, &ContentStore),
    rev: u32,
  ) -> Result<Vec<Ending>, Refused> {
    let mut endings = Vec::new();
    self.visit_from((index, store), rev, |ending| endings.push(ending))?;
    Ok(endings)
  }

  /// The full open chunks of `chunk` endings, taken out to be sealed, each with its number; the count of sealed chunks
  /// moved past them.
  fn take_full_chunks(&mut self, chunk: usize) -> Vec<(u32, Vec<u8>)> {
    let mut sealing = Vec::new();
    while self.open.len() >= chunk {
      let rest = self.open.split_off(chunk);
      let full = core::mem::replace(&mut self.open, rest);
      let mut payload = Vec::with_capacity(chunk.saturating_mul(ENDING_BYTES));
      for (by, ended) in full {
        payload.extend_from_slice(&by.to_le_bytes());
        payload.extend_from_slice(&ended.to_le_bytes());
      }
      sealing.push((self.sealed, payload));
      self.sealed = self.sealed.saturating_add(1);
    }
    sealing
  }
}

/// Last ending's `by` revision in sealed chunk `number`, refusing an unread or malformed row.
fn ending_chunk_last_by(
  (index, store): (&HgIndex, &ContentStore),
  number: u32,
  rev: u32,
) -> Result<u32, Refused> {
  let row = index
    .rows
    .get(store, &endings_key_bytes(number))
    .ok_or(Refused::Unread { rev })?;
  let (_, last) = row
    .payload()
    .split_last_chunk::<ENDING_BYTES>()
    .ok_or(Refused::Unread { rev })?;
  let (by, _) = last
    .split_first_chunk::<REV_BYTES>()
    .ok_or(Refused::Unread { rev })?;
  Ok(u32::from_le_bytes(*by))
}

/// Visits every `(by, ended)` with `by >= rev` in sealed chunk `number` without allocating.
fn visit_ending_chunk(
  (index, store): (&HgIndex, &ContentStore),
  number: u32,
  rev: u32,
  visit: &mut impl FnMut(Ending),
) -> Result<(), Refused> {
  let row = index
    .rows
    .get(store, &endings_key_bytes(number))
    .ok_or(Refused::Unread { rev })?;
  let (pairs, rest) = row.payload().as_chunks::<ENDING_BYTES>();
  if !rest.is_empty() || pairs.is_empty() {
    return Err(Refused::Unread { rev });
  }
  for pair in pairs {
    let (by_bytes, ended_bytes) = pair.split_at(REV_BYTES);
    let by = <[u8; REV_BYTES]>::try_from(by_bytes).map_or(NONE, u32::from_le_bytes);
    if by >= rev {
      let ended = <[u8; REV_BYTES]>::try_from(ended_bytes).map_or(NONE, u32::from_le_bytes);
      visit((by, ended));
    }
  }
  Ok(())
}

/// The endings a sealed chunk holds in `store`: [`ENDINGS_CHUNK`], or as many as a window's table holds, one at least.
fn endings_a_chunk(store: &ContentStore) -> usize {
  (store.window().saturating_sub(ENDINGS_ROW_FRAME) / ENDING_BYTES).clamp(1, ENDINGS_CHUNK)
}

/// The stack key of the sealed chunk of endings numbered `number`: `E` followed by big-endian `u32`.
fn endings_key_bytes(number: u32) -> [u8; 1 + REV_BYTES] {
  let [b0, b1, b2, b3] = number.to_be_bytes();
  [ENDINGS_ROW, b0, b1, b2, b3]
}

/// The key of the sealed chunk of endings numbered `number`.
fn endings_key(number: u32) -> Vec<u8> {
  endings_key_bytes(number).to_vec()
}

/// A repository's revlog-shaped index, every row in one shared [`Index`].
#[derive(Debug)]
pub struct HgIndex {
  /// The rows.
  rows: Index,
  /// Every branch's heads in its changelog, kept as it grows.
  branch_heads: BranchHeads,
  /// Every topological head in the unfiltered changelog (revisions with no child on any branch),
  /// maintained in O(log H) on every changelog append so `?cmd=heads` answers in O(H) instead of
  /// scanning every changelog row.
  topo_heads: BTreeSet<u32>,
  /// Exact revision count of the changelog (maintained on every changelog append; O(1) for `Indexed::new`).
  changelog_len: u32,
  /// Exact revision count of the manifest log (maintained on every manifest append).
  manifest_len: u32,
  /// Exact count of obsolescence markers (maintained on every marker append; O(1) for `Indexed::new`).
  markers_len: u64,
  /// Monotonic mutation counter incremented on every [`HgIndex::insert`] so concurrent fetches can
  /// share one immutable fork per unchanged index state.
  mutation: u64,
  /// The buffers [`HgIndex::revision_text`] rebuilds a chain through ([`TextBuffers`]).
  buffers: core::cell::RefCell<TextBuffers>,
  /// Single-entry cache for [`HgIndex::len`] on file logs (`record::Writer::step` queries the same
  /// file path once per revision; invalidated on any file-log write and reset on [`HgIndex::fork`]).
  last_file_len: core::cell::RefCell<Option<(Vec<u8>, u32)>>,
  /// Seals the store refused after an append (its room): the append stood, its rows charged within the budget, and
  /// the tail is sealed at the next append instead ([`HgIndex::insert`]). Expected none.
  seals_refused: u64,
  /// What a stream's head names, kept as revisions land and are sized ([`KeptRendered`]).
  kept: KeptRendered,
}

/// What a stream's head names, kept as revisions land (goal 93, cut 2; module docs, "a sized row"): the revisions
/// appended and those sized, the files and bytes the sized ones render to, whether a revision kept as it is cannot be
/// streamed, and the number the next log sized takes. A field of the index, copied by its fork, so a generation's
/// totals are its rows'. A stream is served only while every revision appended is sized and none is unstreamable
/// ([`HgIndex::rendered`]): after a replay that did not size them (an import's record names no chunk length), until
/// the recount ([`crate::render::Recount`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KeptRendered {
  appended: u64,
  sized: u64,
  files: u64,
  bytes: u64,
  v1_head_bytes: u64,
  v2_head_bytes: u64,
  unstreamable: bool,
  next_log: u32,
  next_payload: u32,
  last_manifest_text: Option<(u32, PayloadId)>,
}

/// A log's revisions to size ([`HgIndex::keep_sized`]): each one's chunk length as a stream sends it, from `from` on,
/// and whether a stream can send them as they are kept (a changelog's delta against another revision than the one
/// before it cannot be, [`crate::render`]'s `changelog_servable`).
#[derive(Clone, Copy, Debug)]
pub struct ToSize<'l> {
  /// The first revision's number.
  pub from: u32,
  /// Each revision's chunk length, in order.
  pub lengths: &'l [u32],
  /// Whether a stream can send them as they are kept.
  pub streamable: bool,
}

/// What [`HgIndex::keep_sized`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptSized {
  /// Sized: the revisions not sized before, kept.
  Sized {
    /// The revisions newly sized.
    new: u64,
  },
  /// Not sized: an earlier revision of the log is not, so these wait for the repository's recount, nothing written.
  Unsized,
}

/// Snapshot of [`KeptRendered`] accumulated across logs during batch [`slates_vcs::index::SortedRunBuilder`]
/// staging before atomically committing onto [`HgIndex`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeptSnapshot(KeptRendered);

impl KeptSnapshot {
  /// Allocates the next monotonic `b'P'` payload-table index inside this transactional snapshot.
  pub(crate) fn alloc_payload(&mut self) -> Result<u32, Refused> {
    let idx = self.0.next_payload;
    self.0.next_payload = idx.checked_add(1).ok_or(Refused::LogFull)?;
    Ok(idx)
  }

  /// Latest sized manifest revision and its full-text BLAKE3 identity recorded in this snapshot.
  pub(crate) fn last_manifest_text(&self) -> Option<(u32, PayloadId)> {
    self.0.last_manifest_text
  }

  /// Records the latest sized manifest revision and its full-text BLAKE3 identity, preserving
  /// monotonicity so an idempotent prefix re-sizing never regresses the cached tip.
  pub(crate) fn set_last_manifest_text(&mut self, rev: u32, identity: PayloadId) {
    if self
      .0
      .last_manifest_text
      .is_none_or(|(prev, _)| rev >= prev)
    {
      self.0.last_manifest_text = Some((rev, identity));
    }
  }
}

/// Validated fresh-row plan for one sized log before streaming its rows into a sorted run or
/// staged single-window tail batch.
pub(crate) struct PlannedSizedLog {
  /// Assigned log number (`NUMBER_ROW` value).
  pub(crate) number: u32,
  /// Encoded `NUMBER_ROW` key (`b'X' || log_key`) when this log was newly numbered.
  pub(crate) number_key: Option<Vec<u8>>,
  /// First revision number absent from the index.
  pub(crate) fresh_from: u32,
  /// Cumulative chunk byte offset at `fresh_from`.
  pub(crate) fresh_start_offset: u64,
  /// Number of leading revisions in `lengths` already held with identical spans.
  pub(crate) fresh_skip: usize,
  /// Number of newly sized revisions (`lengths.len() - fresh_skip`).
  pub(crate) new: u64,
}

/// Result of beginning validation for one log during cooperative batch sizing (`SizedStager`).
pub(crate) enum BeginSizedLog {
  /// An earlier revision of the log is unsized; nothing is emitted for this log.
  Unsized,
  /// Newly numbered log (`numbered == true`, zero existing `SIZED_ROW` keys): all `lengths` are
  /// fresh and committed immediately into `KeptSnapshot` with zero `Index::get` probes.
  Fresh(PlannedSizedLog),
  /// Already-numbered log (`numbered == false`): existing spans must be scanned cooperatively via
  /// [`HgIndex::scan_sized_spans_chunk`] and finalized via [`HgIndex::finish_existing_sized_log`].
  Existing(ExistingSizedScan),
}

/// Incremental state for cooperatively scanning an already-numbered log's `SIZED_ROW` spans across
/// shard turns (`SizedStager::step_planning`, R9).
#[derive(Debug)]
pub(crate) struct ExistingSizedScan {
  number: u32,
  from: u32,
  end: u32,
  streamable: bool,
  at: usize,
  offset: u64,
  held: usize,
  new: u64,
  fresh_start_offset: u64,
}

impl ExistingSizedScan {
  /// Whether every entry in `lengths` (of length `lengths_len`) has been scanned.
  pub(crate) fn is_done(&self, lengths_len: usize) -> bool {
    self.at >= lengths_len
  }
}

/// Completed span-scan totals passed to [`commit_planned_sized`].
struct ScannedSizedLog {
  number: u32,
  numbered: bool,
  from: u32,
  end: u32,
  held: usize,
  new: u64,
  fresh_start_offset: u64,
  end_offset: u64,
  streamable: bool,
}

/// Advances `kept` with one scanned log's totals without mutating [`HgIndex`].
fn commit_planned_sized(
  kept: &mut KeptSnapshot,
  log: Log<'_>,
  scanned: ScannedSizedLog,
) -> Result<PlannedSizedLog, Refused> {
  let held_u32 = u32::try_from(scanned.held).map_err(|_| Refused::LogFull)?;
  let fresh_from = scanned.from.saturating_add(held_u32);
  let totals = totals_after_kept(
    &kept.0,
    log,
    (fresh_from, scanned.fresh_start_offset),
    (scanned.end, scanned.end_offset),
  )?;
  let next_log = if scanned.numbered {
    scanned.number.checked_add(1).ok_or(Refused::LogFull)?
  } else {
    kept.0.next_log
  };
  kept.0.files = totals.files;
  kept.0.bytes = totals.bytes;
  kept.0.v1_head_bytes = totals.v1_head_bytes;
  kept.0.v2_head_bytes = totals.v2_head_bytes;
  kept.0.sized = kept.0.sized.saturating_add(scanned.new);
  kept.0.unstreamable |= !scanned.streamable;
  kept.0.next_log = next_log;
  Ok(PlannedSizedLog {
    number: scanned.number,
    number_key: scanned.numbered.then(|| number_key(log)),
    fresh_from,
    fresh_start_offset: scanned.fresh_start_offset,
    fresh_skip: scanned.held,
    new: scanned.new,
  })
}

/// The buffers a revision's text is rebuilt from its chain through (goal 93, C1; w-perf's attribution of Mercurial's
/// own push: `revision_text`'s rebuilds allocated 2.57 GB freed within a second, 1.24 GB of it in the band glibc keeps,
/// and `object_bytes`' copies of the whole each chain begins from 0.62 GB): the text before the delta applied last, and
/// the delta read from the store's windows, each kept for the next read, so a read allocates the text it hands out
/// alone.
#[derive(Debug, Default)]
struct TextBuffers {
  /// The text a delta is applied into.
  next: Vec<u8>,
  /// The delta read.
  delta: Vec<u8>,
}

impl Default for HgIndex {
  fn default() -> Self {
    Self::new()
  }
}

impl HgIndex {
  /// An empty index.
  pub fn new() -> HgIndex {
    HgIndex {
      rows: Index::new(),
      branch_heads: BranchHeads::default(),
      topo_heads: BTreeSet::new(),
      changelog_len: 0,
      manifest_len: 0,
      markers_len: 0,
      mutation: 0,
      buffers: core::cell::RefCell::new(TextBuffers::default()),
      last_file_len: core::cell::RefCell::new(None),
      seals_refused: 0,
      kept: KeptRendered::default(),
    }
  }

  /// Monotonic stamp incremented on every row insertion into this index.
  pub fn stamp(&self) -> u64 {
    self.mutation
  }

  /// The shared index holding the rows: for its seals, compactions, timings and counters.
  pub fn rows(&mut self) -> &mut Index {
    &mut self.rows
  }

  /// Every branch's heads in its changelog, kept as it grows ([`BranchHeads`]).
  pub fn branch_heads(&self) -> &BranchHeads {
    &self.branch_heads
  }

  /// Every topological head revision in the unfiltered changelog, oldest first, maintained in
  /// O(log H) per append.
  pub fn topological_head_revs(&self) -> Vec<u32> {
    self.topo_heads.iter().copied().collect()
  }

  /// Every topological head node in the unfiltered changelog, newest first (matching Mercurial
  /// 7.2's `localrepo.heads` / wire `heads` ordering), read in O(H) lookups; `None` if a head row
  /// cannot be read.
  pub fn topological_head_nodes(&self, store: &ContentStore) -> Option<Vec<Node>> {
    let mut nodes = Vec::with_capacity(self.topo_heads.len());
    for &rev in self.topo_heads.iter().rev() {
      nodes.push(self.changeset(store, rev)?.node);
    }
    Some(nodes)
  }

  /// Inserts `rows` as one batch and seals the tail where it is due: the one place every append's rows go in (an
  /// intake's, a replay's, an import's, a made changeset's, the branch heads' endings, objects and markers), so the tail
  /// is at most a window of rows past one batch's, and its sealed tables are content (`slates_vcs::index`, "The tail
  /// and its seal"). Until 2026-11-23 only an import sealed (`import::settle`): a daemon's push of Mercurial's own
  /// history held 56 MB of tail rows at its end, each row two buffers of its own on the system heap
  /// (`crates/server/tests/hg_push_lifetimes.rs`). A seal is a step's work: the full tables of a tail one batch past a
  /// window. A seal the store refuses leaves the batch standing (its rows were charged within the budget when
  /// admitted, so "refused, nothing is written" still holds for every append) and is counted ([`HgIndex::seals_refused`]);
  /// the next append seals instead. A fork's sealed runs are its own, given back by [`HgIndex::release`].
  fn insert(&mut self, store: &mut ContentStore, rows: &[NewRow<'_>]) -> Result<Batch, Refused> {
    let batch = self.rows.insert_all(store, rows)?;
    self.mutation = self.mutation.saturating_add(1);
    if self.rows.seal_due(store) && self.rows.seal(store).is_err() {
      self.seals_refused = self.seals_refused.saturating_add(1);
    }
    Ok(batch)
  }

  /// Seals the store refused after an append ([`HgIndex::insert`]): expected none.
  pub fn seals_refused(&self) -> u64 {
    self.seals_refused
  }

  /// The bytes its rows hold in `store` (`slates_vcs::Index::held_bytes`).
  pub fn held_bytes(&self, store: &ContentStore) -> u64 {
    self.rows.held_bytes(store)
  }

  /// A fork: the same rows, held once more, to which it adds only its own (A-581's `Index::fork`).
  pub fn fork(&mut self, store: &mut ContentStore) -> Result<HgIndex, IndexRefused> {
    Ok(HgIndex {
      rows: self.rows.fork(store)?,
      branch_heads: BranchHeads {
        heads: self.branch_heads.heads.clone(),
        endings: self.branch_heads.endings.clone(),
        answered: core::cell::Cell::new(0),
        longest_walk: self.branch_heads.longest_walk,
      },
      topo_heads: self.topo_heads.clone(),
      changelog_len: self.changelog_len,
      manifest_len: self.manifest_len,
      markers_len: self.markers_len,
      mutation: self.mutation,
      buffers: core::cell::RefCell::new(TextBuffers::default()),
      last_file_len: core::cell::RefCell::new(None),
      seals_refused: 0,
      kept: self.kept,
    })
  }

  /// Gives back every hold of the index's rows.
  pub fn release(self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    self.rows.release(store)
  }

  /// Commits a push's admitted objects as object rows (`O`, the node) in one batch, then gives back the quarantine's
  /// holds, leaving it empty: the rows hold the contents now. Each id must be a node. Refused, nothing is written and
  /// the quarantine keeps every object, for its caller to abandon.
  pub fn commit_objects(
    &mut self,
    store: &mut ContentStore,
    quarantine: &mut Quarantine,
  ) -> Result<Batch, Refused> {
    let mut keys = Vec::with_capacity(quarantine.len());
    let mut bodies = Vec::with_capacity(quarantine.len());
    for (id, kind, content, len) in quarantine.objects() {
      let node = <[u8; NODE_LEN]>::try_from(id).map_err(|_| Refused::NotANode {
        len: crate::read::to_u64(id.len()),
      })?;
      keys.push(object_key(&node));
      bodies.push(([content], object_payload(kind, len)));
    }
    let rows: Vec<NewRow<'_>> = keys
      .iter()
      .zip(&bodies)
      .map(|(key, (contents, payload))| NewRow {
        key,
        contents,
        payload,
      })
      .collect();
    let batch = self.insert(store, &rows)?;
    quarantine
      .abandon(store)
      .map_err(|refused| Refused::Index(IndexRefused::Content(refused)))?;
    Ok(batch)
  }

  /// The object row of `node`: its kind, its length and its root content, if the index holds one.
  pub fn object(&self, store: &ContentStore, node: &Node) -> Option<(u8, u64, ContentId)> {
    let mut key = [OBJECT_ROW; 1 + NODE_LEN];
    if let Some(rest) = key.get_mut(1..) {
      rest.copy_from_slice(node);
    }
    object_row(&self.rows.get(store, &key)?)
  }

  /// Appends obsolescence markers in the order they arrived, each a content holding it alone in its format, numbered
  /// after the markers the index holds; their numbers. One batch: refused, nothing is written.
  pub fn append_markers(
    &mut self,
    store: &mut ContentStore,
    markers: &[ContentId],
  ) -> Result<Vec<u64>, Refused> {
    let first = self.markers_len(store);
    let mut numbers = Vec::with_capacity(markers.len());
    for offset in 0..markers.len() {
      let number = first
        .checked_add(crate::read::to_u64(offset))
        .filter(|number| *number != u64::MAX)
        .ok_or(Refused::LogFull)?;
      numbers.push(number);
    }
    let keys: Vec<Vec<u8>> = numbers.iter().map(|number| marker_key(*number)).collect();
    let contents: Vec<[ContentId; 1]> = markers.iter().map(|marker| [*marker]).collect();
    let rows: Vec<NewRow<'_>> = keys
      .iter()
      .zip(&contents)
      .map(|(key, contents)| NewRow {
        key,
        contents,
        payload: &[],
      })
      .collect();
    self.insert(store, &rows)?;
    if let Some(&last) = numbers.last() {
      self.markers_len = self.markers_len.max(last.saturating_add(1));
    }
    Ok(numbers)
  }

  /// How many markers the index holds: the first number with no row.
  pub fn markers_len(&self, _store: &ContentStore) -> u64 {
    self.markers_len
  }

  /// The content of the marker numbered `number`: the marker alone in its format.
  pub fn marker(&self, store: &ContentStore, number: u64) -> Option<ContentId> {
    let mut key = [MARKER_ROW; 1 + core::mem::size_of::<u64>()];
    if let Some(rest) = key.get_mut(1..) {
      rest.copy_from_slice(&number.to_be_bytes());
    }
    let row = self.rows.get(store, &key)?;
    let mut contents = row.contents();
    let marker = contents.next()?;
    contents.next().is_none().then_some(marker)
  }

  /// The number `node` has in `log`, if the log holds it.
  pub fn rev(&self, store: &ContentStore, log: Log<'_>, node: &Node) -> Option<u32> {
    let key = log.node_key_small(node);
    let row = self.rows.get(store, key.as_slice())?;
    let bytes = <[u8; REV_BYTES]>::try_from(row.payload()).ok()?;
    Some(u32::from_le_bytes(bytes))
  }

  /// The changesets whose node begins with `bytes` and then, where given, the high four bits `nibble` (a hexadecimal
  /// prefix of odd length), each with its number, lowest node first, at most `most` of those `counted` keeps: read from
  /// the node rows, which are keyed by node first, so the walk starts where the prefix does and stops where it ends or
  /// once `most` are found (goal 93: `lookup`'s scan of every node, 91 ms of a step on x86, CI's arena-7). The node rows
  /// of the other logs sharing the prefix are passed over.
  pub fn changesets_prefixed(
    &self,
    store: &ContentStore,
    (bytes, nibble): (&[u8], Option<u8>),
    (most, counted): (usize, &dyn Fn(u32) -> bool),
  ) -> Vec<(Node, u32)> {
    let mut start = vec![NODE_ROW];
    start.extend_from_slice(bytes);
    if let Some(nibble) = nibble {
      start.push(nibble << 4);
    }
    let mut found = Vec::new();
    for row in self.rows.iter_from(store, &start) {
      let key = row.key();
      let Some(node) = key
        .get(1..)
        .and_then(|rest| rest.first_chunk::<NODE_LEN>())
        .copied()
      else {
        break;
      };
      let within = key.first() == Some(&NODE_ROW)
        && node.starts_with(bytes)
        && nibble.is_none_or(|nibble| node.get(bytes.len()).map(|byte| byte >> 4) == Some(nibble));
      if !within {
        break;
      }
      if key != Log::Changelog.node_key_small(&node).as_slice() {
        continue;
      }
      let Some(rev) = <[u8; REV_BYTES]>::try_from(row.payload())
        .ok()
        .map(u32::from_le_bytes)
      else {
        continue;
      };
      if counted(rev) {
        found.push((node, rev));
        if found.len() >= most {
          break;
        }
      }
    }
    found
  }

  /// How many revisions `log` holds: the first number with no row.
  pub fn len(&self, store: &ContentStore, log: Log<'_>) -> u32 {
    match log {
      Log::Changelog => self.changelog_len,
      Log::Manifest => self.manifest_len,
      Log::File(path) => self.file_len_cached(store, log, path),
    }
  }

  /// Cached [`Self::len`] lookup for `Log::File(path)` so repeated sequential queries on the same
  /// file log (such as `record::Writer::step`) avoid redundant `first_missing` binary searches.
  fn file_len_cached(&self, store: &ContentStore, log: Log<'_>, path: &[u8]) -> u32 {
    if let Ok(guard) = self.last_file_len.try_borrow()
      && let Some((cached_path, cached_len)) = guard.as_ref()
      && cached_path.as_slice() == path
    {
      return *cached_len;
    }
    let held = |rev: u64| {
      u32::try_from(rev).is_ok_and(|rev| {
        let key = log.row_key_small(rev);
        self.rows.get(store, key.as_slice()).is_some()
      })
    };
    let len = u32::try_from(first_missing(u64::from(NONE), held)).unwrap_or(NONE);
    if let Ok(mut guard) = self.last_file_len.try_borrow_mut() {
      match guard.as_mut() {
        Some((cached_path, cached_len)) => {
          cached_path.clear();
          cached_path.extend_from_slice(path);
          *cached_len = len;
        }
        None => *guard = Some((path.to_vec(), len)),
      }
    }
    len
  }

  /// Clears the single-entry file-log length cache after any file-log row insertion.
  fn invalidate_file_len_cache(&self) {
    if let Ok(mut guard) = self.last_file_len.try_borrow_mut() {
      *guard = None;
    }
  }

  /// Whether `log` holds no revision.
  pub fn is_empty(&self, store: &ContentStore, log: Log<'_>) -> bool {
    self.len(store, log) == 0
  }

  /// The path of every file log that holds a revision, in its path's order: the path its first row names (A-687, an
  /// import's record walks the logs by them). One pass over the rows, since the shared index answers lookups by key
  /// and keeps no list of the logs apart from their rows.
  pub fn file_logs<'s>(&'s self, store: &'s ContentStore) -> impl Iterator<Item = &'s [u8]> + 's {
    self
      .rows
      .iter(store)
      .filter_map(|row| first_file_row(row.key()))
  }

  /// The first file revision at or after revision `rev` of `path`'s log in the file logs' order (by path, then number):
  /// its path, its number and its row; none past the last file log. A fetch's file section walks the logs from one to
  /// the next by it (A-745), so nothing lists them: each call costs one search of the rows and one row.
  pub fn file_revision_from(
    &self,
    store: &ContentStore,
    (path, rev): (&[u8], u32),
  ) -> Option<(Vec<u8>, u32, RevisionRow)> {
    let start = Log::File(path).row_key_small(rev);
    let row = self.rows.iter_from(store, start.as_slice()).next()?;
    let rest = row.key().strip_prefix(&[LOG_ROW, FILE_KEY])?;
    let (found, number) = rest.split_last_chunk::<REV_BYTES>()?;
    let found = found.strip_suffix(&[PATH_END])?;
    Some((
      found.to_vec(),
      u32::from_be_bytes(*number),
      read_revision(&row)?,
    ))
  }

  /// The changelog's row numbered `rev`.
  pub fn changeset<'s>(&'s self, store: &'s ContentStore, rev: u32) -> Option<ChangesetRow<'s>> {
    let [b0, b1, b2, b3] = rev.to_be_bytes();
    let key = [LOG_ROW, CHANGELOG_KEY, b0, b1, b2, b3];
    let row = self.rows.get(store, &key)?;
    read_changeset(&row)
  }

  /// Sequential cursor over changelog rows for revisions `start..end` (`[start, end)`), in
  /// ascending revision order (`Index::iter_range`): opens each index table meeting the range
  /// once rather than performing a point lookup per revision (`stream_cache::emit_rbc_batch`).
  pub fn changesets_range<'s>(
    &'s self,
    store: &'s ContentStore,
    start: u32,
    end: u32,
  ) -> impl Iterator<Item = Option<(u32, ChangesetRow<'s>)>> + use<'s> {
    let [s0, s1, s2, s3] = start.to_be_bytes();
    let start_key = [LOG_ROW, CHANGELOG_KEY, s0, s1, s2, s3];
    let [e0, e1, e2, e3] = start.max(end).to_be_bytes();
    let end_key = [LOG_ROW, CHANGELOG_KEY, e0, e1, e2, e3];
    self
      .rows
      .iter_range(store, (&start_key, &end_key))
      .filter_map(move |row| {
        let rest = row.key().strip_prefix(&[LOG_ROW, CHANGELOG_KEY])?;
        if rest.len() != REV_BYTES {
          return None;
        }
        let rev = u32::from_be_bytes(*rest.first_chunk::<REV_BYTES>()?);
        Some(read_changeset(&row).map(|changeset| (rev, changeset)))
      })
  }

  /// The manifest log's or a file log's row numbered `rev`.
  pub fn revision(&self, store: &ContentStore, log: Log<'_>, rev: u32) -> Option<RevisionRow> {
    if log == Log::Changelog {
      return None;
    }
    let key = log.row_key_small(rev);
    let row = self.rows.get(store, key.as_slice())?;
    read_revision(&row)
  }

  /// Keeps the chunk lengths of `log`'s revisions from `sizes.from` on, where they land (module docs, "a sized row"):
  /// each one's sized row, in one batch with the log's number row where it has none yet, and the totals a stream's head
  /// names. A revision sized already with the same span is kept as it is (a recount over revisions a replay sized);
  /// [`KeptSized::Unsized`], nothing written, where an earlier revision of the log is not sized (a push replayed over
  /// an imported history before its recount). Refused, nothing changed: a revision past the log's last, a span that
  /// differs from the one kept, or totals that do not follow.
  ///
  /// # Errors
  /// [`Refused::SizedOutOfOrder`], [`Refused::RenderedOverflow`], or the shared index's refusal.
  pub fn keep_sized(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    sizes: ToSize<'_>,
  ) -> Result<KeptSized, Refused> {
    let ToSize {
      from,
      lengths,
      streamable,
    } = sizes;
    let end = from
      .checked_add(u32::try_from(lengths.len()).map_err(|_| Refused::LogFull)?)
      .ok_or(Refused::LogFull)?;
    if end > self.len(store, log) {
      return Err(Refused::SizedOutOfOrder { rev: end });
    }
    let (number, numbered) = match self.log_number(store, log) {
      Some(number) => (number, false),
      None => (self.kept.next_log, true),
    };
    let start = match from.checked_sub(1) {
      None => 0,
      Some(last) => match self.span_of(store, number, last) {
        Some(span) => span.offset.saturating_add(u64::from(span.len)),
        None => return Ok(KeptSized::Unsized),
      },
    };
    let rows = sized_rows(number, from, (start, lengths))?;
    let data = rows.last().map_or(start, |(_, span)| {
      span.offset.saturating_add(u64::from(span.len))
    });
    let new = self.sized_new(store, number, from, &rows)?;
    let totals = self.totals_after(log, sized_through(from, start, (&rows, new)), (end, data))?;
    self.insert_sized(store, (log, number, numbered), &rows)?;
    self.kept.files = totals.files;
    self.kept.bytes = totals.bytes;
    self.kept.v1_head_bytes = totals.v1_head_bytes;
    self.kept.v2_head_bytes = totals.v2_head_bytes;
    self.kept.sized = self.kept.sized.saturating_add(new);
    self.kept.unstreamable |= !streamable;
    if numbered {
      self.kept.next_log = number.checked_add(1).ok_or(Refused::LogFull)?;
    }
    Ok(KeptSized::Sized { new })
  }

  /// How many of `rows` (the sized rows of log `number` from `from`) are not held yet, each held one the same span;
  /// refused [`Refused::SizedOutOfOrder`] at the first that differs, or at one held after one that is not.
  fn sized_new(
    &self,
    store: &ContentStore,
    number: u32,
    from: u32,
    rows: &[(Vec<u8>, ChunkSpan)],
  ) -> Result<u64, Refused> {
    let mut new = 0_u64;
    for (rev, (_, span)) in (from..).zip(rows) {
      match self.span_of(store, number, rev) {
        Some(held) if held == *span && new == 0 => {}
        Some(_) => return Err(Refused::SizedOutOfOrder { rev }),
        None => new = new.saturating_add(1),
      }
    }
    Ok(new)
  }

  /// The totals once `log` grows from `revisions` (with `data` bytes of chunks) to `grown`: its files' share before
  /// taken out and after put in ([`crate::render::rendered_totals`]).
  fn totals_after(
    &self,
    log: Log<'_>,
    before: (u32, u64),
    grown: (u32, u64),
  ) -> Result<RenderedExact, Refused> {
    totals_after_kept(&self.kept, log, before, grown)
  }

  /// Captures the current [`KeptRendered`] counters for transactional batch sizing.
  pub(crate) fn kept_snapshot(&self) -> KeptSnapshot {
    KeptSnapshot(self.kept)
  }

  /// Begins validating one log's sizing input against `self` without mutating `self`.
  ///
  /// Newly numbered logs (`numbered == true`, zero existing `SIZED_ROW` keys) commit directly into
  /// `kept` and return [`BeginSizedLog::Fresh`]. Already-numbered logs return
  /// [`BeginSizedLog::Existing`] so callers can cooperatively slice `Index::get` span probes via
  /// [`Self::scan_sized_spans_chunk`] under shard turn pacing (R9).
  pub(crate) fn begin_sized_log(
    &self,
    store: &ContentStore,
    kept: &mut KeptSnapshot,
    log: Log<'_>,
    sizes: ToSize<'_>,
  ) -> Result<BeginSizedLog, Refused> {
    let end = sizes
      .from
      .checked_add(u32::try_from(sizes.lengths.len()).map_err(|_| Refused::LogFull)?)
      .ok_or(Refused::LogFull)?;
    if end > self.len(store, log) {
      return Err(Refused::SizedOutOfOrder { rev: end });
    }
    let (number, numbered) = match self.log_number(store, log) {
      Some(number) => (number, false),
      None => (kept.0.next_log, true),
    };
    let Some(start) = self.sized_start_offset(store, number, numbered, sizes.from) else {
      return Ok(BeginSizedLog::Unsized);
    };
    if !numbered {
      return Ok(BeginSizedLog::Existing(ExistingSizedScan {
        number,
        from: sizes.from,
        end,
        streamable: sizes.streamable,
        at: 0,
        offset: start,
        held: 0,
        new: 0,
        fresh_start_offset: start,
      }));
    }
    let mut end_offset = start;
    for &len in sizes.lengths {
      end_offset = end_offset
        .checked_add(u64::from(len))
        .ok_or(Refused::RenderedOverflow)?;
    }
    let planned = commit_planned_sized(
      kept,
      log,
      ScannedSizedLog {
        number,
        numbered: true,
        from: sizes.from,
        end,
        held: 0,
        new: to_u64(sizes.lengths.len()),
        fresh_start_offset: start,
        end_offset,
        streamable: sizes.streamable,
      },
    )?;
    Ok(BeginSizedLog::Fresh(planned))
  }

  /// Scans up to `limit` entries of an already-numbered log's `lengths` against existing
  /// `SIZED_ROW` spans, advancing `scan` and returning the number of revisions checked.
  pub(crate) fn scan_sized_spans_chunk(
    &self,
    store: &ContentStore,
    scan: &mut ExistingSizedScan,
    lengths: &[u32],
    limit: usize,
  ) -> Result<usize, Refused> {
    let end = scan.at.saturating_add(limit).min(lengths.len());
    let mut ran = 0_usize;
    while scan.at < end {
      let Some(&len) = lengths.get(scan.at) else {
        break;
      };
      let rev_off = u32::try_from(scan.at).map_err(|_| Refused::LogFull)?;
      let rev = scan.from.saturating_add(rev_off);
      let span = ChunkSpan {
        offset: scan.offset,
        len,
      };
      scan.offset = scan
        .offset
        .checked_add(u64::from(len))
        .ok_or(Refused::RenderedOverflow)?;
      match self.span_of(store, scan.number, rev) {
        Some(existing) if existing == span && scan.new == 0 => {
          scan.held = scan.held.saturating_add(1);
          scan.fresh_start_offset = scan.offset;
        }
        Some(_) => return Err(Refused::SizedOutOfOrder { rev }),
        None => scan.new = scan.new.saturating_add(1),
      }
      scan.at = scan.at.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    Ok(ran)
  }

  /// Finalizes an already-numbered log whose [`ExistingSizedScan`] finished scanning all lengths.
  pub(crate) fn finish_existing_sized_log(
    kept: &mut KeptSnapshot,
    log: Log<'_>,
    scan: ExistingSizedScan,
  ) -> Result<PlannedSizedLog, Refused> {
    commit_planned_sized(
      kept,
      log,
      ScannedSizedLog {
        number: scan.number,
        numbered: false,
        from: scan.from,
        end: scan.end,
        held: scan.held,
        new: scan.new,
        fresh_start_offset: scan.fresh_start_offset,
        end_offset: scan.offset,
        streamable: scan.streamable,
      },
    )
  }

  /// Starting chunk byte offset before `from`, or `None` when `from > 0` and revision `from - 1`
  /// is not sized yet.
  fn sized_start_offset(
    &self,
    store: &ContentStore,
    number: u32,
    numbered: bool,
    from: u32,
  ) -> Option<u64> {
    let Some(last) = from.checked_sub(1) else {
      return Some(0);
    };
    if numbered {
      return None;
    }
    let span = self.span_of(store, number, last)?;
    Some(span.offset.saturating_add(u64::from(span.len)))
  }

  /// Attaches a completed sorted run of sized and log-number rows from `builder` onto `self`,
  /// atomically committing `kept` totals once `builder.finish_into` succeeds.
  pub(crate) fn finish_sorted_sized(
    &mut self,
    store: &mut ContentStore,
    builder: &mut slates_vcs::index::SortedRunBuilder,
    kept: KeptSnapshot,
    any_sized: bool,
  ) -> Result<u64, Refused> {
    let written = builder.finish_into(&mut self.rows, store)?;
    if any_sized {
      self.kept = kept.0;
    }
    if written > 0 {
      self.mutation = self.mutation.saturating_add(1);
    }
    Ok(written)
  }

  /// Atomically inserts a staged single-window `b'S'` + `b'X'` batch into the index's in-memory
  /// tail via [`Index::insert_all`], sealing if the tail now passes `store.window()` (counting any
  /// refused seal identically to [`HgIndex::insert`]), and commits `kept` totals only on `Ok`.
  ///
  /// Any refusal leaves `self.rows` and `self.kept` unchanged.
  pub(crate) fn insert_sized_tail_batch(
    &mut self,
    store: &mut ContentStore,
    rows: &[NewRow<'_>],
    kept: KeptSnapshot,
    any_sized: bool,
  ) -> Result<(), Refused> {
    if !rows.is_empty() {
      let batch = self.rows.insert_all(store, rows)?;
      if batch.new > 0 {
        self.mutation = self.mutation.saturating_add(1);
      }
    }
    if self.rows.seal_due(store) && self.rows.seal(store).is_err() {
      self.seals_refused = self.seals_refused.saturating_add(1);
    }
    if any_sized {
      self.kept = kept.0;
    }
    Ok(())
  }

  /// Encodes one legacy 12-byte span-only sized row's fixed-size stack key and payload.
  pub(crate) fn sized_row_bytes(
    number: u32,
    rev: u32,
    span: ChunkSpan,
  ) -> ([u8; SIZED_KEY_BYTES], [u8; SIZED_BODY_BYTES]) {
    (sized_key_bytes(number, rev), sized_body(span))
  }

  /// Encodes one locator-bearing sized row's stack key, stack body buffer, and active body length
  /// (`29` bytes for chunk locators, `33` bytes for raw locators).
  pub(crate) fn sized_row_bytes_with_locator(
    number: u32,
    rev: u32,
    span: ChunkSpan,
    locator: SizedLocator,
  ) -> (
    [u8; SIZED_KEY_BYTES],
    [u8; SIZED_RAW_LOCATOR_BODY_BYTES],
    usize,
  ) {
    let (body, len) = sized_locator_body(span, locator);
    (sized_key_bytes(number, rev), body, len)
  }

  /// Encodes one `b'P'` payload-table row's fixed-size stack key and 32-byte payload identity.
  pub(crate) fn payload_row_bytes(
    idx: u32,
    identity: [u8; PAYLOAD_BODY_BYTES],
  ) -> ([u8; PAYLOAD_KEY_BYTES], [u8; PAYLOAD_BODY_BYTES]) {
    (payload_key_bytes(idx), identity)
  }

  /// Looks up the 32-byte `Payload` section identity stored under payload index `idx` (`b'P'` row).
  pub fn payload_id(&self, store: &ContentStore, idx: u32) -> Option<[u8; PAYLOAD_BODY_BYTES]> {
    let key = payload_key_bytes(idx);
    let row = self.rows.get(store, &key)?;
    row.payload().try_into().ok()
  }

  /// Inserts the sized `rows` of `log` (numbered `number`), with its number row where `numbered`, as one batch.
  fn insert_sized(
    &mut self,
    store: &mut ContentStore,
    (log, number, numbered): (Log<'_>, u32, bool),
    rows: &[(Vec<u8>, ChunkSpan)],
  ) -> Result<(), Refused> {
    let bodies: Vec<[u8; SIZED_BODY_BYTES]> =
      rows.iter().map(|(_, span)| sized_body(*span)).collect();
    let number_key = numbered.then(|| number_key(log));
    let number_body = number.to_be_bytes();
    let mut batch: Vec<NewRow<'_>> = rows
      .iter()
      .zip(&bodies)
      .map(|((key, _), body)| NewRow {
        key,
        contents: &[],
        payload: body,
      })
      .collect();
    if let Some(key) = &number_key {
      batch.push(NewRow {
        key,
        contents: &[],
        payload: &number_body,
      });
    }
    self.insert(store, &batch)?;
    Ok(())
  }

  /// What sizing `revisions` revisions over `logs` logs charges the store at most:
  /// [`SIZED_ROW_CHARGE`] plus worst-case [`PAYLOAD_ROW_CHARGE`] per revision, worst-case
  /// multi-table row/frame/fence overhead per log (including [`NUMBER_PATH_COPIES`] copies of
  /// `path_bytes` for the table entry plus `first_key` and `last_key` fence copies), and
  /// [`SIZED_RUN_OVERHEAD`] for the sealed sorted run.
  pub fn sized_charge(revisions: u64, (logs, path_bytes): (u64, u64)) -> u64 {
    if revisions == 0 && logs == 0 {
      return 0;
    }
    let per_log_table = slates_vcs::index::held_bytes_per_row(NUMBER_KEY_FIXED_BYTES, 0, REV_BYTES)
      .unwrap_or(u64::MAX)
      .saturating_add(to_u64(NUMBER_ROW_TABLE_OVERHEAD));
    let per_log = per_log_table.max(to_u64(NUMBER_ROW_CHARGE));
    let per_rev = to_u64(SIZED_ROW_CHARGE).saturating_add(to_u64(PAYLOAD_ROW_CHARGE));
    revisions
      .saturating_mul(per_rev)
      .saturating_add(logs.saturating_mul(per_log))
      .saturating_add(path_bytes.saturating_mul(NUMBER_PATH_COPIES))
      .saturating_add(to_u64(SIZED_RUN_OVERHEAD))
  }

  /// `log`'s number ([`NUMBER_ROW`]); none for a log never sized.
  pub(crate) fn log_number(&self, store: &ContentStore, log: Log<'_>) -> Option<u32> {
    let key = number_key_small(log);
    let row = self.rows.get(store, key.as_slice())?;
    Some(u32::from_be_bytes(row.payload().try_into().ok()?))
  }

  /// Decoded sized row of log `number`'s revision `rev` (12-byte span-only, 29-byte chunk
  /// locator, or 33-byte raw locator).
  pub(crate) fn sized_entry_of(
    &self,
    store: &ContentStore,
    number: u32,
    rev: u32,
  ) -> Option<SizedEntry> {
    let key = sized_key_bytes(number, rev);
    let row = self.rows.get(store, &key)?;
    read_sized_entry(row.payload())
  }

  /// Decoded sized row of `log`'s revision `rev`; none where it is not sized.
  pub fn sized_entry(&self, store: &ContentStore, log: Log<'_>, rev: u32) -> Option<SizedEntry> {
    self.sized_entry_of(store, self.log_number(store, log)?, rev)
  }

  /// The span the sized row of log `number`'s revision `rev` holds.
  fn span_of(&self, store: &ContentStore, number: u32, rev: u32) -> Option<ChunkSpan> {
    self
      .sized_entry_of(store, number, rev)
      .map(|entry| entry.span)
  }

  /// `log`'s revision `rev`'s kept chunk span ([`HgIndex::keep_sized`]); none where it is not sized.
  pub fn chunk_span(&self, store: &ContentStore, log: Log<'_>, rev: u32) -> Option<ChunkSpan> {
    self.span_of(store, self.log_number(store, log)?, rev)
  }

  /// The bytes of `log`'s chunks, where every revision of it is sized; none where its last is not.
  pub fn log_data(&self, store: &ContentStore, log: Log<'_>) -> Option<u64> {
    let Some(last) = self.len(store, log).checked_sub(1) else {
      return Some(0);
    };
    let span = self.chunk_span(store, log, last)?;
    Some(span.offset.saturating_add(u64::from(span.len)))
  }

  /// `log`'s kept chunk spans from revision `from` to its last sized, in order: one range walk of its sized rows
  /// (`Index::iter_range`), as [`HgIndex::numbers_from`] walks its log rows. None for a log never sized.
  pub fn spans_from<'s>(
    &'s self,
    store: &'s ContentStore,
    log: Log<'_>,
    from: u32,
  ) -> Option<impl Iterator<Item = Option<ChunkSpan>> + use<'s>> {
    let number = self.log_number(store, log)?;
    self.spans_from_number(store, number, from)
  }

  /// [`HgIndex::spans_from`] for a log whose immutable [`NUMBER_ROW`] `number` is already known.
  pub(crate) fn spans_from_number<'s>(
    &'s self,
    store: &'s ContentStore,
    number: u32,
    from: u32,
  ) -> Option<impl Iterator<Item = Option<ChunkSpan>> + use<'s>> {
    let mut expected = from;
    Some(
      self
        .sized_entries_from_number(store, number, from)?
        .map(move |item| {
          let (rev, entry) = item?;
          if rev != expected {
            return None;
          }
          expected = expected.checked_add(1)?;
          Some(entry.span)
        }),
    )
  }

  /// Decoded sized entries (`(rev, SizedEntry)`) for log `number` from `from` on, in one range
  /// walk of its `b'S'` rows, validating each row's key prefix, log number, and revision number.
  pub(crate) fn sized_entries_from_number<'s>(
    &'s self,
    store: &'s ContentStore,
    number: u32,
    from: u32,
  ) -> Option<impl Iterator<Item = Option<(u32, SizedEntry)>> + use<'s>> {
    let start = sized_key_bytes(number, from);
    let end = sized_key_bytes(number.checked_add(1)?, 0);
    Some(self.rows.iter_range(store, (&start, &end)).map(move |row| {
      let rev = decode_sized_row_key(row.key(), number)?;
      let entry = read_sized_entry(row.payload())?;
      Some((rev, entry))
    }))
  }

  /// The files a stream of the repository sends and their bytes, where every revision appended is sized and each can
  /// be streamed as it is kept; none where one is not, which serves no stream (`1\n`, the client clones).
  pub fn rendered(&self) -> Option<Rendered> {
    self.rendered_exact().map(|exact| Rendered {
      files: exact.files,
      bytes: exact.bytes,
    })
  }

  /// Exact stream totals including V1 and V2 per-file header byte counts, where every revision
  /// appended is sized and streamable.
  pub fn rendered_exact(&self) -> Option<RenderedExact> {
    (self.kept.appended == self.kept.sized && !self.kept.unstreamable).then_some(RenderedExact {
      files: self.kept.files,
      bytes: self.kept.bytes,
      v1_head_bytes: self.kept.v1_head_bytes,
      v2_head_bytes: self.kept.v2_head_bytes,
    })
  }

  /// `log`'s rows from revision `rev` on, in order, each as a stream's index entry reads it ([`EntryNumbers`]; none for
  /// a row that does not decode), to the log's last: one range walk of the index (`Index::iter_range`, which opens only
  /// the tables that can hold the log's keys), then a row a step, where a row looked up by its number searches them each time (goal 93,
  /// hg's whole-history gap: a stream's index rows read 4.5 times a revision so).
  pub fn numbers_from<'s>(
    &'s self,
    store: &'s ContentStore,
    log: Log<'_>,
    rev: u32,
  ) -> impl Iterator<Item = Option<EntryNumbers>> + use<'s> {
    let start = log.row_key(rev);
    let changelog = log == Log::Changelog;
    let prefix_len = start.len().saturating_sub(REV_BYTES);
    let prefix = start
      .get(..prefix_len)
      .map(<[u8]>::to_vec)
      .unwrap_or_default();
    let end = past_prefix(&prefix);
    self
      .rows
      .iter_range(store, (&start, &end))
      .take_while(move |row| {
        row.key().len() == prefix.len().saturating_add(REV_BYTES) && row.key().starts_with(&prefix)
      })
      .map(move |row| decode_numbers(&row, changelog))
  }

  /// The log rows from `log`'s revision `rev` on, in key order, each with the log it is a row of ([`EntryNumbers`];
  /// none for a row that does not decode): past the log's last row into the logs after it in the walk a stream makes
  /// of them, every file log by its path and then the manifest log (their keys' order, [`FILE_KEY`] before
  /// [`MANIFEST_KEY`]), so a walk finds the next log without a search (goal 93, main 01a20182's ruling of 2026-11-27
  /// 22:13: a search a log was most of a stream's index reads on a sealed history). The changelog, last in the stream
  /// and first in the keys, is walked alone.
  pub fn numbers_onward<'s>(
    &'s self,
    store: &'s ContentStore,
    log: Log<'_>,
    rev: u32,
  ) -> impl Iterator<Item = Option<(Log<'s>, EntryNumbers)>> + use<'s> {
    let (start, end) = onward_range(log, rev);
    self.rows.iter_range(store, (&start, &end)).map(|row| {
      let log = log_of_row_key(row.key())?;
      Some((log, decode_numbers(&row, log == Log::Changelog)?))
    })
  }

  /// How many sealed tables [`HgIndex::numbers_onward`] from `log`'s revision `rev` may open, none opened.
  #[cfg(test)]
  pub(crate) fn numbers_onward_tables(&self, log: Log<'_>, rev: u32) -> u64 {
    let (start, end) = onward_range(log, rev);
    self.rows.tables_meeting((&start, &end))
  }

  /// How many sealed tables looking up `log`'s number row may open, none opened.
  #[cfg(test)]
  pub(crate) fn log_number_tables(&self, log: Log<'_>) -> u64 {
    let key = number_key_small(log);
    self
      .rows
      .tables_meeting((key.as_slice(), &past_prefix(key.as_slice())))
  }

  /// How many sealed tables [`HgIndex::spans_from_number`] for `number` from `from` may open, none opened.
  #[cfg(test)]
  pub(crate) fn spans_tables_of_number(&self, number: u32, from: u32) -> u64 {
    let start = sized_key_bytes(number, from);
    match number.checked_add(1) {
      Some(next) => self
        .rows
        .tables_meeting((&start, &sized_key_bytes(next, 0))),
      None => self.rows.tables_meeting((&start, &[])),
    }
  }

  /// Appends a group of changesets in the order it arrived; each one's number, the number it had already for one the
  /// changelog held.
  pub fn append_changesets(
    &mut self,
    store: &mut ContentStore,
    group: &[NewChangeset<'_>],
  ) -> Result<Vec<u32>, Refused> {
    let log = Log::Changelog;
    let mut planner = Planner::new(self, store, log);
    for changeset in group {
      let Some((rev, p1, p2)) = planner.place(changeset.node, changeset.p1, changeset.p2)? else {
        continue;
      };
      let mut payload = common_payload(changeset.node, p1, p2, changeset.flags, changeset.len);
      payload.extend_from_slice(&changeset.manifest);
      payload.push(u8::from(changeset.closed));
      payload.extend_from_slice(changeset.branch);
      planner.planned.push(Planned {
        rev,
        node: changeset.node,
        payload,
        contents: vec![changeset.text],
      });
    }
    let (revs, planned) = (planner.revs, planner.planned);
    self.write(store, log, &planned)?;
    if let Some(last) = planned.last() {
      self.changelog_len = self.changelog_len.max(last.rev.saturating_add(1));
    }
    // Each changeset written, oldest first, noted in the branch heads and topological heads, its parents' rows read back from the index.
    let mut heads = core::mem::take(&mut self.branch_heads);
    let mut topo = core::mem::take(&mut self.topo_heads);
    let noted = planned.iter().try_for_each(|written| {
      let row = self
        .changeset(store, written.rev)
        .ok_or(Refused::Unread { rev: written.rev })?;
      if row.p1 != NONE {
        topo.remove(&row.p1);
      }
      if row.p2 != NONE {
        topo.remove(&row.p2);
      }
      topo.insert(written.rev);
      heads.add((self, store), (written.rev, row.branch, [row.p1, row.p2]))
    });
    let sealing = heads.endings.take_full_chunks(endings_a_chunk(store));
    self.branch_heads = heads;
    self.topo_heads = topo;
    noted?;
    // Each full chunk of the endings sealed into a row of its own (`Endings`).
    let keys: Vec<Vec<u8>> = sealing
      .iter()
      .map(|(number, _)| endings_key(*number))
      .collect();
    let rows: Vec<NewRow<'_>> = keys
      .iter()
      .zip(&sealing)
      .map(|(key, (_, payload))| NewRow {
        key,
        contents: &[],
        payload,
      })
      .collect();
    if !rows.is_empty() {
      self.insert(store, &rows)?;
    }
    Ok(revs)
  }

  /// Appends a group of the manifest log's or a file log's revisions in the order it arrived; each one's number, the
  /// number it had already for one the log held. A link must name a changeset the changelog holds.
  pub fn append_revisions(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    group: &[NewRevision],
  ) -> Result<Vec<u32>, Refused> {
    self.append_revisions_after(store, log, group, (None, &[]))
  }

  /// [`HgIndex::append_revisions`], `previous` the caller's node and whole text of the revision before the group where
  /// it holds them (A-732: a push's intake keeps a revision a step and holds the one it kept last): a manifest's delta
  /// is made against that text, never one rebuilt from its chain. A chain is up to its text's length of deltas, so
  /// rebuilding it applied each in turn over a copy of the whole text: hg's own history spent 130 s of a restart's
  /// replay, its longest step 277 ms, rebuilding each manifest's predecessor. A text the caller does not hold, or
  /// holds for another node, is rebuilt from the log as before.
  ///
  /// `given` are the group's own whole texts the caller holds, by node (a push's intake holds the one it keeps): a
  /// manifest's delta is made from it, never from its text read back from the store it was just put in (goal 93: that
  /// read was a whole copy of every manifest a push kept). A row whose text is not given is read from the store.
  pub fn append_revisions_after<'t>(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    group: &[NewRevision],
    (previous, given): (Option<(&Node, &'t [u8])>, GivenTexts<'_, 't>),
  ) -> Result<Vec<u32>, Refused> {
    self
      .append_revisions_at(store, log, group, (previous, given), None)
      .map(|(revs, _)| revs)
  }

  /// [`HgIndex::append_revisions_after`] accepting an optional caller-tracked `known_next` revision
  /// number for `log` (eliminating repeated `first_missing` binary searches during sequential file
  /// group intake) and returning the last appended row's stored content identity, optional metadata
  /// block, and stored byte length.
  pub(crate) fn append_revisions_at<'t>(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    group: &[NewRevision],
    (previous, given): (Option<(&Node, &'t [u8])>, GivenTexts<'_, 't>),
    known_next: Option<u32>,
  ) -> Result<(Vec<u32>, KeptLast), Refused> {
    let wrapped: Vec<GivenManifest<'t>> = given
      .iter()
      .map(|&(node, text)| GivenManifest {
        node,
        text,
        hashed_text: None,
        incoming_delta: None,
      })
      .collect();
    self.append_revisions_given(store, log, group, (previous, &wrapped), known_next)
  }

  /// [`HgIndex::append_revisions_at`] taking [`GivenManifest`] descriptors so manifest pushes can
  /// reuse a verified incoming `mpatch` delta directly against the previous revision (skipping
  /// `delta::encode_lines`) and pass worker-shard BLAKE3 [`slates_vcs::Hashed`] identities.
  pub(crate) fn append_revisions_given<'t>(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    group: &[NewRevision],
    (previous, given): (Option<(&Node, &'t [u8])>, &[GivenManifest<'t>]),
    known_next: Option<u32>,
  ) -> Result<(Vec<u32>, KeptLast), Refused> {
    let (revs, mut planned) = self.planned_at(store, log, group.iter(), known_next)?;
    let previous = match (log, planned.first()) {
      (Log::Manifest, Some(first)) if first.rev > 0 => {
        let rev = first.rev.saturating_sub(1);
        let row = self
          .revision(store, log, rev)
          .ok_or(Refused::Unread { rev })?;
        let text = match previous {
          Some((node, text)) if *node == row.node => Cow::Borrowed(text),
          _ => {
            #[cfg(test)]
            PREVIOUS_REBUILT.with(|count| count.set(count.get().saturating_add(1)));
            Cow::Owned(
              self
                .revision_text(store, log, rev)
                .ok_or(Refused::Unread { rev })?,
            )
          }
        };
        Some((rev, row.node, text, row.chain))
      }
      _ => None,
    };
    let (puts, last_stored) = kept_as(store, log, &mut planned, (previous, given))?;
    let written = self.write(store, log, &planned);
    for put in &puts {
      drop(store.release(put));
    }
    if written.is_ok()
      && log == Log::Manifest
      && let Some(last) = planned.last()
    {
      self.manifest_len = self.manifest_len.max(last.rev.saturating_add(1));
    }
    written.map(|()| (revs, last_stored))
  }

  /// Appends a group of revisions to `log` as they were stored (A-729 part 2: an import's record names each row's
  /// content by identity, its delta's base and lengths, so its replay appends the rows as the import kept them, nothing
  /// read, rebuilt or put): each one's number, the number it had already for one the log held. Each content must be one
  /// the store holds; the rows hold it again.
  pub fn append_stored(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    group: &[(NewRevision, Stored)],
  ) -> Result<Vec<u32>, Refused> {
    let (revs, mut planned) =
      self.planned(store, log, group.iter().map(|(revision, _)| revision))?;
    for row in &mut planned {
      let stored = group
        .iter()
        .find(|(revision, _)| revision.node == row.node)
        .map_or(WHOLE, |(_, stored)| *stored);
      row.payload.extend_from_slice(&stored.0.to_le_bytes());
      row.payload.extend_from_slice(&stored.1.to_le_bytes());
      row.payload.extend_from_slice(&stored.2.to_le_bytes());
    }
    self.write(store, log, &planned)?;
    if log == Log::Manifest
      && let Some(last) = planned.last()
    {
      self.manifest_len = self.manifest_len.max(last.rev.saturating_add(1));
    }
    Ok(revs)
  }

  /// A group's rows planned (its numbering, parents and links read, as 7.2's `addgroup` places them), their delta
  /// fields not yet written: every number, and the rows to write.
  fn planned<'g>(
    &self,
    store: &ContentStore,
    log: Log<'_>,
    group: impl Iterator<Item = &'g NewRevision>,
  ) -> Result<(Vec<u32>, Vec<Planned>), Refused> {
    self.planned_at(store, log, group, None)
  }

  /// [`HgIndex::planned`] with an optional caller-known starting revision number for `log`.
  fn planned_at<'g>(
    &self,
    store: &ContentStore,
    log: Log<'_>,
    group: impl Iterator<Item = &'g NewRevision>,
    known_next: Option<u32>,
  ) -> Result<(Vec<u32>, Vec<Planned>), Refused> {
    if log == Log::Changelog {
      return Err(Refused::MissingLink { node: NULL_NODE });
    }
    let mut planner = match known_next {
      Some(next) => Planner::with_next(self, store, log, next),
      None => Planner::new(self, store, log),
    };
    for revision in group {
      let Some((rev, p1, p2)) = planner.place(revision.node, revision.p1, revision.p2)? else {
        continue;
      };
      let link = self
        .rev(store, Log::Changelog, &revision.link)
        .ok_or(Refused::MissingLink {
          node: revision.link,
        })?;
      let mut payload = common_payload(revision.node, p1, p2, revision.flags, revision.len);
      payload.extend_from_slice(&link.to_le_bytes());
      payload.push(u8::from(revision.block.is_some()));
      let mut contents = vec![revision.bytes];
      contents.extend(revision.block);
      planner.planned.push(Planned {
        rev,
        node: revision.node,
        payload,
        contents,
      });
    }
    Ok((planner.revs, planner.planned))
  }

  /// The whole text of `log`'s revision `rev` (A-729): a manifest kept as a delta rebuilt from the whole text its chain
  /// rests on, each delta applied in turn; a file revision's metadata block and bytes between its markers; any other
  /// revision's bytes. `None` where the index or the store does not hold it whole. The text handed out is its one
  /// allocation: a whole is read at its length, and a chain is rebuilt through the index's own buffers ([`TextBuffers`]).
  pub fn revision_text(&self, store: &ContentStore, log: Log<'_>, rev: u32) -> Option<Vec<u8>> {
    self.revision_text_over(store, log, rev, &[])
  }

  /// [`HgIndex::revision_text`] where the texts of some revisions of `log` are `given` by node, each read in place of
  /// its row's object (goal 93, C1 (1): a manifest's chain resting on one whose text was let go once landed, read back
  /// from the node's changeset store): the chain is rebuilt from the nearest given text, its deltas above it applied.
  pub fn revision_text_over(
    &self,
    store: &ContentStore,
    log: Log<'_>,
    rev: u32,
    given: &[(Node, Vec<u8>)],
  ) -> Option<Vec<u8>> {
    let given_text = |node: &Node| {
      given
        .iter()
        .find(|(given, _)| given == node)
        .map(|(_, text)| text.as_slice())
    };
    let row = self.revision(store, log, rev)?;
    if let Some(text) = given_text(&row.node) {
      return Some(text.to_vec());
    }
    // Its own object's first window first: a revision let go once landed (held, its windows away) has no text here, so
    // none is begun and no chain gathered (main's churn at e51d998bf: hg's 57k clone allocated 5.51 GB of texts and 0.79
    // GB of chains reading manifests the store had let go, about a manifest a changeset, none of them made). An object
    // the store holds no entry for (the empty one) is read as before.
    if store.contains(&row.bytes) && !matches!(store.windows(&row.bytes).next(), Some(Ok(_))) {
      return None;
    }
    if let Some(block) = row.block {
      return framed_text(store, (&block, &row.bytes), row.len);
    }
    if row.base == NONE {
      return object_text(store, &row.bytes, row.len);
    }
    let (mut chain, over) = self.chain_below(store, log, row, given_text)?;
    // Each delta is applied into the other of two text buffers and read into one reused delta buffer from the store's
    // windows (main's order of 2026-11-20, Ada's no-allocation rule): a chain costs the two longest texts and its
    // longest delta, never a text and a delta a link. A chain is up to its text's length of deltas, so a text a link
    // was its length squared in copies (`delta::apply_into`, w-perf's b568499fe, for the revlog reader's same shape).
    // The buffers are the index's, kept from the read before (a read the index is already making, which none is, as no
    // read calls another, would rebuild through buffers of its own); the text handed out leaves its buffer behind.
    let mut held = self.buffers.try_borrow_mut().ok();
    let mut own = TextBuffers::default();
    let buffers = held.as_deref_mut().unwrap_or(&mut own);
    let mut text = match over {
      Some(text) => text.to_vec(),
      None => {
        let whole = chain.pop()?;
        object_text(store, &whole.bytes, whole.len)?
      }
    };
    let mut next = core::mem::take(&mut buffers.next);
    let mut room = crate::Admission::new(u64::MAX);
    let rebuilt = chain.iter().rev().try_for_each(|step| {
      if step.stored == 0 {
        return Some(());
      }
      buffers.delta.clear();
      for window in store.windows(&step.bytes) {
        // A delta window let go: the text is none here, never rebuilt over a short delta.
        buffers.delta.extend_from_slice(&window.ok()?);
      }
      if crate::read::to_u64(buffers.delta.len()) != step.stored {
        return None;
      }
      crate::delta::apply_into(&text, &buffers.delta, &mut next, &mut room).ok()?;
      core::mem::swap(&mut text, &mut next);
      Some(())
    });
    buffers.next = next;
    rebuilt?;
    (crate::read::to_u64(text.len()) == row.len).then_some(text)
  }

  /// The delta chain of `log` below `row`, `row` first: each base's row down to the nearest whole revision, or to the
  /// nearest one whose text is `given` by node, which ends the chain as its text instead ([`HgIndex::revision_text_over`]).
  /// `None` where a base does not come before its revision. Each base is before its revision, so the walk takes at most
  /// as many steps as `row`'s revision number.
  fn chain_below<'g>(
    &self,
    store: &ContentStore,
    log: Log<'_>,
    row: RevisionRow,
    given_text: impl Fn(&Node) -> Option<&'g [u8]>,
  ) -> Option<(Vec<RevisionRow>, Option<&'g [u8]>)> {
    let mut chain = vec![row];
    let mut at = row.base;
    while let Some(link) = self.revision(store, log, at) {
      if let Some(text) = given_text(&link.node) {
        return Some((chain, Some(text)));
      }
      chain.push(link);
      if link.base == NONE {
        break;
      }
      if link.base >= at {
        return None;
      }
      at = link.base;
    }
    Some((chain, None))
  }

  /// Writes a group's planned rows, sorted by key, as one batch.
  fn write(
    &mut self,
    store: &mut ContentStore,
    log: Log<'_>,
    planned: &[Planned],
  ) -> Result<(), Refused> {
    let mut rows: Vec<(Vec<u8>, &[ContentId], Vec<u8>)> =
      Vec::with_capacity(planned.len().saturating_mul(2));
    for revision in planned {
      rows.push((
        log.row_key(revision.rev),
        &revision.contents,
        revision.payload.clone(),
      ));
      rows.push((
        log.node_key(&revision.node),
        &[],
        revision.rev.to_le_bytes().to_vec(),
      ));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    let batch: Vec<NewRow<'_>> = rows
      .iter()
      .map(|(key, contents, payload)| NewRow {
        key,
        contents,
        payload,
      })
      .collect();
    self.insert(store, &batch)?;
    if matches!(log, Log::File(_)) && !planned.is_empty() {
      self.invalidate_file_len_cache();
    }
    self.kept.appended = self.kept.appended.saturating_add(to_u64(planned.len()));
    Ok(())
  }

  /// Commits a pre-validated [`BulkIndexBatch`] into `self`, streaming multi-table batches
  /// (`encoded_bytes > store.window()`) directly through one [`slates_vcs::index::SortedRunBuilder`]
  /// run (`finish_into`) and smaller batches through one sorted [`Self::insert`] call (avoiding
  /// per-revision `BTreeMap` tail writes and repeated small-run compactions while keeping tiny
  /// incremental pushes unsealed in the tail).
  ///
  /// Returns the count of rows streamed through `SortedRunBuilder` (`0` when inserted into the
  /// tail). On any refusal, aborts any in-progress `SortedRunBuilder`, releases every temporary put
  /// hold held by `batch`, and leaves `self` unchanged.
  #[cfg(test)]
  pub(crate) fn flush_bulk_batch(
    &mut self,
    store: &mut ContentStore,
    mut batch: BulkIndexBatch,
  ) -> Result<u64, Refused> {
    match self.flush_bulk_pair(store, Some(&mut batch), None) {
      Ok(streamed) => Ok(streamed),
      Err(err) => {
        let _ = batch.abort(store);
        Err(err)
      }
    }
  }

  /// Atomically commits up to two pre-validated [`BulkIndexBatch`]es (`prev` followed by `cur`)
  /// plus any newly sealed `Endings` (`b'E' < b'L' < b'N'`) chunks in ONE single
  /// `SortedRunBuilder` or `Self::insert` transaction (P1-3).
  ///
  /// On `Ok(streamed)`: releases every temporary put hold in `prev` and `cur` and commits
  /// `branch_heads`, `topo_heads`, and length/appended counters.
  /// On `Err`: leaves `self` AND both `prev`/`cur` holds 100% unmutated so the caller can keep
  /// `prev` in `pending_bulk` while aborting only `cur`.
  pub(crate) fn flush_bulk_pair(
    &mut self,
    store: &mut ContentStore,
    mut prev: Option<&mut BulkIndexBatch>,
    mut cur: Option<&mut BulkIndexBatch>,
  ) -> Result<u64, Refused> {
    let prev_rows = prev.as_ref().map_or(0, |b| b.log_rows.len());
    let cur_rows = cur.as_ref().map_or(0, |b| b.log_rows.len());
    if prev_rows == 0 && cur_rows == 0 {
      release_pair_holds(store, prev.as_deref_mut(), cur.as_deref_mut())?;
      return Ok(0);
    }
    if let Some(batch) = prev.as_deref_mut() {
      batch.sort_rows();
    }
    if let Some(batch) = cur.as_deref_mut() {
      batch.sort_rows();
    }
    let staged_heads = self.stage_bulk_changelog_heads(store, prev.as_deref(), cur.as_deref())?;
    let endings_rows: Vec<(Vec<u8>, &[u8])> = staged_heads
      .as_ref()
      .map(|staged| {
        staged
          .sealing
          .iter()
          .map(|(number, payload)| (endings_key(*number), payload.as_slice()))
          .collect()
      })
      .unwrap_or_default();
    let encoded_bytes = pair_encoded_bytes(prev.as_deref(), cur.as_deref(), &endings_rows);
    let streamed = if encoded_bytes > to_u64(store.window()) {
      self.flush_pair_sorted(store, &endings_rows, (prev.as_deref(), cur.as_deref()))?
    } else {
      self.flush_pair_tail(store, &endings_rows, (prev.as_deref(), cur.as_deref()))?;
      0
    };
    let released = release_pair_holds(store, prev.as_deref_mut(), cur.as_deref_mut());
    if let Some(staged) = staged_heads {
      self.branch_heads = staged.branch_heads;
      self.topo_heads = staged.topo_heads;
    }
    let appended = to_u64(prev_rows.saturating_add(cur_rows));
    let cl_end = prev
      .as_ref()
      .map_or(0, |b| b.changelog_end)
      .max(cur.as_ref().map_or(0, |b| b.changelog_end));
    let mf_end = prev
      .as_ref()
      .map_or(0, |b| b.manifest_end)
      .max(cur.as_ref().map_or(0, |b| b.manifest_end));
    let has_files = prev.as_ref().is_some_and(|b| b.has_file_rows)
      || cur.as_ref().is_some_and(|b| b.has_file_rows);
    self.changelog_len = self.changelog_len.max(cl_end);
    self.manifest_len = self.manifest_len.max(mf_end);
    if has_files {
      self.invalidate_file_len_cache();
    }
    self.kept.appended = self.kept.appended.saturating_add(appended);
    released?;
    Ok(streamed)
  }

  /// Pre-computes updated branch heads, topological heads, and sealing endings chunks for
  /// `prev` + `cur` without mutating `self`, returning `Ok(None)` when neither batch contains
  /// changelog rows.
  fn stage_bulk_changelog_heads(
    &self,
    store: &ContentStore,
    prev: Option<&BulkIndexBatch>,
    cur: Option<&BulkIndexBatch>,
  ) -> Result<Option<StagedChangelogHeads>, Refused> {
    let total = prev
      .map_or(0, |b| b.changelog_heads.len())
      .saturating_add(cur.map_or(0, |b| b.changelog_heads.len()));
    if total == 0 {
      return Ok(None);
    }
    let mut pending: std::collections::HashMap<u32, (&[u8], [u32; 2])> =
      std::collections::HashMap::with_capacity(total);
    for (rev, branch, parents) in prev
      .into_iter()
      .flat_map(|b| b.changelog_heads.iter())
      .chain(cur.into_iter().flat_map(|b| b.changelog_heads.iter()))
    {
      pending.insert(*rev, (branch.as_slice(), *parents));
    }
    let mut heads = self.branch_heads.clone();
    let mut topo = self.topo_heads.clone();
    let lookup = |at: u32| {
      if let Some(&(branch, parents)) = pending.get(&at) {
        return Ok((std::borrow::Cow::Borrowed(branch), parents));
      }
      self
        .changeset(store, at)
        .map(|row| (std::borrow::Cow::Borrowed(row.branch), [row.p1, row.p2]))
        .ok_or(Refused::Unread { rev: at })
    };
    for (rev, branch, [p1, p2]) in prev
      .into_iter()
      .flat_map(|b| b.changelog_heads.iter())
      .chain(cur.into_iter().flat_map(|b| b.changelog_heads.iter()))
    {
      if *p1 != NONE {
        topo.remove(p1);
      }
      if *p2 != NONE {
        topo.remove(p2);
      }
      topo.insert(*rev);
      heads.add_with(lookup, (*rev, branch.as_slice(), [*p1, *p2]))?;
    }
    let sealing = heads.endings.take_full_chunks(endings_a_chunk(store));
    Ok(Some(StagedChangelogHeads {
      branch_heads: heads,
      topo_heads: topo,
      sealing,
    }))
  }

  /// Streams ascending `E`, `L`, and `N` rows from `endings`, `prev`, and `cur` through one
  /// `SortedRunBuilder` into `self.rows`. Aborts cleanly on refusal without mutating `self`.
  fn flush_pair_sorted(
    &mut self,
    store: &mut ContentStore,
    endings: &[(Vec<u8>, &[u8])],
    (prev, cur): (Option<&BulkIndexBatch>, Option<&BulkIndexBatch>),
  ) -> Result<u64, Refused> {
    let total = to_u64(
      endings
        .len()
        .saturating_add(prev.map_or(0, BulkIndexBatch::row_count))
        .saturating_add(cur.map_or(0, BulkIndexBatch::row_count)),
    );
    let mut builder = slates_vcs::index::SortedRunBuilder::new(total);
    let outcome = push_pair_into_builder(&mut builder, store, endings, (prev, cur))
      .and_then(|()| builder.finish_into(&mut self.rows, store));
    match outcome {
      Ok(rows) => {
        self.mutation = self.mutation.saturating_add(1);
        Ok(rows)
      }
      Err(refused) => {
        let _ = builder.abort(store);
        Err(refused.into())
      }
    }
  }

  /// Inserts small (`<= store.window()`) `E`, `L`, and `N` rows in one atomic sorted [`Self::insert`].
  fn flush_pair_tail(
    &mut self,
    store: &mut ContentStore,
    endings: &[(Vec<u8>, &[u8])],
    (prev, cur): (Option<&BulkIndexBatch>, Option<&BulkIndexBatch>),
  ) -> Result<(), Refused> {
    let total = endings
      .len()
      .saturating_add(prev.map_or(0, BulkIndexBatch::row_count))
      .saturating_add(cur.map_or(0, BulkIndexBatch::row_count));
    let mut rows: Vec<NewRow<'_>> = Vec::with_capacity(total);
    for (key, payload) in endings {
      rows.push(NewRow {
        key,
        contents: &[],
        payload,
      });
    }
    merge_sorted_slice_pair(
      prev.map_or(&[], |b| b.log_rows.as_slice()),
      cur.map_or(&[], |b| b.log_rows.as_slice()),
      |row| row.key.as_slice(),
      |row| {
        rows.push(NewRow {
          key: &row.key,
          contents: row.contents_slice(),
          payload: &row.payload,
        });
        Ok::<(), Refused>(())
      },
    )?;
    merge_sorted_slice_pair(
      prev.map_or(&[], |b| b.node_rows.as_slice()),
      cur.map_or(&[], |b| b.node_rows.as_slice()),
      |(key, _)| key.as_slice(),
      |(key, rev_bytes)| {
        rows.push(NewRow {
          key,
          contents: &[],
          payload: rev_bytes,
        });
        Ok::<(), Refused>(())
      },
    )?;
    self.insert(store, &rows).map(|_| ())
  }
}

/// Pre-computed changelog head state staged before an atomic [`HgIndex::flush_bulk_pair`] commit.
struct StagedChangelogHeads {
  branch_heads: BranchHeads,
  topo_heads: BTreeSet<u32>,
  sealing: Vec<(u32, Vec<u8>)>,
}

/// One staged log row inside [`BulkIndexBatch`] with inline storage for up to two content holds
/// (body plus optional file metadata block; zero per-row content-vec heap allocation).
struct BulkLogRow {
  key: Vec<u8>,
  contents: [ContentId; 2],
  content_count: u8,
  payload: Vec<u8>,
}

impl BulkLogRow {
  /// Borrows the active content-identity slice (`0..=2` entries).
  fn contents_slice(&self) -> &[ContentId] {
    self
      .contents
      .get(..usize::from(self.content_count))
      .unwrap_or(&[])
  }
}

/// Pre-validated bulk batch of new `L` and `N` rows for [`HgIndex::flush_bulk_batch`], streamed
/// directly into [`slates_vcs::index::SortedRunBuilder`] when multi-table (`> store.window()`).
#[derive(Default)]
pub(crate) struct BulkIndexBatch {
  log_rows: Vec<BulkLogRow>,
  node_rows: Vec<(Vec<u8>, [u8; REV_BYTES])>,
  changelog_heads: Vec<(u32, Vec<u8>, [u32; 2])>,
  put_holds: Vec<ContentId>,
  encoded_bytes: u64,
  changelog_end: u32,
  manifest_end: u32,
  has_file_rows: bool,
}

impl BulkIndexBatch {
  /// Starts an empty bulk index batch.
  pub(crate) fn new() -> Self {
    Self::default()
  }

  /// Whether no rows have been staged into this batch.
  pub(crate) fn is_empty(&self) -> bool {
    self.log_rows.is_empty()
  }

  /// Exact encoded table-row bytes staged so far in this batch.
  pub(crate) fn encoded_bytes(&self) -> u64 {
    self.encoded_bytes
  }

  /// Total staged `L` and `N` rows in this batch.
  fn row_count(&self) -> usize {
    self.log_rows.len().saturating_add(self.node_rows.len())
  }

  /// Ensures `log_rows` and `node_rows` are sorted ascending by key.
  fn sort_rows(&mut self) {
    if !self.log_rows.is_sorted_by(|a, b| a.key < b.key) {
      self.log_rows.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    }
    if !self.node_rows.is_sorted_by(|a, b| a.0 < b.0) {
      self.node_rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    }
  }

  /// Appends all rows, holds, and cursors from `other` into `self` without re-encoding.
  pub(crate) fn extend_from(&mut self, mut other: Self) {
    self.log_rows.append(&mut other.log_rows);
    self.node_rows.append(&mut other.node_rows);
    self.changelog_heads.append(&mut other.changelog_heads);
    self.put_holds.append(&mut other.put_holds);
    self.encoded_bytes = self.encoded_bytes.saturating_add(other.encoded_bytes);
    self.changelog_end = self.changelog_end.max(other.changelog_end);
    self.manifest_end = self.manifest_end.max(other.manifest_end);
    self.has_file_rows |= other.has_file_rows;
  }

  /// Records a temporary `ContentStore` put hold to be released once rows take ownership or on
  /// [`Self::abort`].
  pub(crate) fn note_put_hold(&mut self, identity: ContentId) {
    self.put_holds.push(identity);
  }

  /// Stages one validated changeset row (`L c <rev>` + `N <node> c`) and its branch-head update,
  /// failing closed with [`IndexRefused::RowPastWindow`] before mutating `self` if either encoded
  /// row exceeds `window` (P1-3).
  pub(crate) fn push_changeset(
    &mut self,
    window: usize,
    rev: u32,
    p1: u32,
    p2: u32,
    row: NewChangeset<'_>,
  ) -> Result<(), Refused> {
    if rev == NONE {
      return Err(Refused::LogFull);
    }
    let mut payload = common_payload(row.node, p1, p2, row.flags, row.len);
    payload.extend_from_slice(&row.manifest);
    payload.push(u8::from(row.closed));
    payload.extend_from_slice(row.branch);
    let log_key = Log::Changelog.row_key(rev);
    let node_key = Log::Changelog.node_key(&row.node);
    let log_bytes = checked_encoded_row(window, log_key.len(), 1, payload.len())?;
    let node_bytes = checked_encoded_row(window, node_key.len(), 0, REV_BYTES)?;
    self.encoded_bytes = self
      .encoded_bytes
      .saturating_add(log_bytes)
      .saturating_add(node_bytes);
    self.log_rows.push(BulkLogRow {
      key: log_key,
      contents: [row.text, ContentId([0u8; 32])],
      content_count: 1,
      payload,
    });
    self.node_rows.push((node_key, rev.to_le_bytes()));
    self
      .changelog_heads
      .push((rev, row.branch.to_vec(), [p1, p2]));
    self.changelog_end = self.changelog_end.max(rev.saturating_add(1));
    Ok(())
  }

  /// Stages one validated manifest or file revision row (`L <log> <rev>` + `N <node> <log>`),
  /// failing closed with [`IndexRefused::RowPastWindow`] before mutating `self` if either encoded
  /// row exceeds `window` (P1-3).
  pub(crate) fn push_revision(
    &mut self,
    window: usize,
    log: Log<'_>,
    rev: u32,
    (p1, p2, link): (u32, u32, u32),
    row: NewRevision,
    stored: Stored,
  ) -> Result<(), Refused> {
    if rev == NONE {
      return Err(Refused::LogFull);
    }
    let mut payload = Vec::with_capacity(REVISION_BYTES);
    payload.extend_from_slice(&row.node);
    payload.extend_from_slice(&p1.to_le_bytes());
    payload.extend_from_slice(&p2.to_le_bytes());
    payload.extend_from_slice(&row.flags.to_le_bytes());
    payload.extend_from_slice(&row.len.to_le_bytes());
    payload.extend_from_slice(&link.to_le_bytes());
    payload.push(u8::from(row.block.is_some()));
    payload.extend_from_slice(&stored.0.to_le_bytes());
    payload.extend_from_slice(&stored.1.to_le_bytes());
    payload.extend_from_slice(&stored.2.to_le_bytes());
    let (contents, content_count) = match row.block {
      Some(block) => ([row.bytes, block], 2u8),
      None => ([row.bytes, ContentId([0u8; 32])], 1u8),
    };
    let log_key = log.row_key(rev);
    let node_key = log.node_key(&row.node);
    let log_bytes = checked_encoded_row(
      window,
      log_key.len(),
      usize::from(content_count),
      payload.len(),
    )?;
    let node_bytes = checked_encoded_row(window, node_key.len(), 0, REV_BYTES)?;
    self.encoded_bytes = self
      .encoded_bytes
      .saturating_add(log_bytes)
      .saturating_add(node_bytes);
    self.log_rows.push(BulkLogRow {
      key: log_key,
      contents,
      content_count,
      payload,
    });
    self.node_rows.push((node_key, rev.to_le_bytes()));
    match log {
      Log::Manifest => self.manifest_end = self.manifest_end.max(rev.saturating_add(1)),
      Log::File(_) => self.has_file_rows = true,
      Log::Changelog => {}
    }
    Ok(())
  }

  /// Releases every temporary put hold held by an uncommitted batch.
  pub(crate) fn abort(self, store: &mut ContentStore) -> Result<(), slates_vcs::ContentRefused> {
    release_bulk_holds_raw(store, &self.put_holds)
  }
}

/// Validates that one table row fits within `window` (`TABLE_FRAME_BYTES + row_len <= window`)
/// matching `SortedRunBuilder::validate_row`, returning its exact encoded row length (P1-3).
fn checked_encoded_row(
  window: usize,
  key_len: usize,
  contents_len: usize,
  payload_len: usize,
) -> Result<u64, Refused> {
  let too_large = || {
    Refused::Index(IndexRefused::Table(
      slates_vcs::table::TableRefused::TooLarge,
    ))
  };
  let body_bytes = slates_vcs::table::body_len(contents_len, payload_len).ok_or_else(too_large)?;
  let row_bytes = slates_vcs::table::row_len(key_len, body_bytes).ok_or_else(too_large)?;
  let alone = slates_vcs::table::TABLE_FRAME_BYTES
    .checked_add(row_bytes)
    .ok_or_else(too_large)?;
  if alone > window {
    return Err(Refused::Index(IndexRefused::RowPastWindow));
  }
  Ok(to_u64(row_bytes))
}

/// Combined encoded table-row bytes across `prev`, `cur`, and newly sealed `endings` rows.
fn pair_encoded_bytes(
  prev: Option<&BulkIndexBatch>,
  cur: Option<&BulkIndexBatch>,
  endings: &[(Vec<u8>, &[u8])],
) -> u64 {
  let base = prev
    .map_or(0, BulkIndexBatch::encoded_bytes)
    .saturating_add(cur.map_or(0, BulkIndexBatch::encoded_bytes));
  endings.iter().fold(base, |acc, (key, payload)| {
    let row = slates_vcs::table::body_len(0, payload.len())
      .and_then(|body| slates_vcs::table::row_len(key.len(), body))
      .map_or(u64::MAX, to_u64);
    acc.saturating_add(row)
  })
}

/// Releases and drains temporary put holds for `prev` and `cur` once rows take ownership so an
/// already-released hold can never be double-released by a subsequent `abort` on error.
fn release_pair_holds(
  store: &mut ContentStore,
  prev: Option<&mut BulkIndexBatch>,
  cur: Option<&mut BulkIndexBatch>,
) -> Result<(), Refused> {
  let mut first_err = None;
  if let Some(batch) = prev {
    let holds = core::mem::take(&mut batch.put_holds);
    if let Err(err) = release_bulk_holds(store, &holds) {
      first_err = Some(err);
    }
  }
  if let Some(batch) = cur {
    let holds = core::mem::take(&mut batch.put_holds);
    if let Err(err) = release_bulk_holds(store, &holds)
      && first_err.is_none()
    {
      first_err = Some(err);
    }
  }
  match first_err {
    Some(err) => Err(err),
    None => Ok(()),
  }
}

/// Visits two ascending-key-sorted slices in ascending merged key order without allocation.
fn merge_sorted_slice_pair<'a, T, E>(
  left: &'a [T],
  right: &'a [T],
  key_of: impl Fn(&'a T) -> &'a [u8],
  mut visit: impl FnMut(&'a T) -> Result<(), E>,
) -> Result<(), E> {
  let (mut li, mut ri) = (0_usize, 0_usize);
  while let (Some(a), Some(b)) = (left.get(li), right.get(ri)) {
    if key_of(a) <= key_of(b) {
      visit(a)?;
      li = li.saturating_add(1);
    } else {
      visit(b)?;
      ri = ri.saturating_add(1);
    }
  }
  for a in left.get(li..).unwrap_or(&[]) {
    visit(a)?;
  }
  for b in right.get(ri..).unwrap_or(&[]) {
    visit(b)?;
  }
  Ok(())
}

/// Pushes all ascending `E`, `L`, and `N` rows from `endings`, `prev`, and `cur` into `builder`
/// (`b'E' < b'L' < b'N'`).
fn push_pair_into_builder(
  builder: &mut slates_vcs::index::SortedRunBuilder,
  store: &mut ContentStore,
  endings: &[(Vec<u8>, &[u8])],
  (prev, cur): (Option<&BulkIndexBatch>, Option<&BulkIndexBatch>),
) -> Result<(), IndexRefused> {
  for (key, payload) in endings {
    builder.push(
      store,
      NewRow {
        key,
        contents: &[],
        payload,
      },
    )?;
  }
  merge_sorted_slice_pair(
    prev.map_or(&[], |b| b.log_rows.as_slice()),
    cur.map_or(&[], |b| b.log_rows.as_slice()),
    |row| row.key.as_slice(),
    |row| {
      builder.push(
        store,
        NewRow {
          key: &row.key,
          contents: row.contents_slice(),
          payload: &row.payload,
        },
      )
    },
  )?;
  merge_sorted_slice_pair(
    prev.map_or(&[], |b| b.node_rows.as_slice()),
    cur.map_or(&[], |b| b.node_rows.as_slice()),
    |(key, _)| key.as_slice(),
    |(key, rev_bytes)| {
      builder.push(
        store,
        NewRow {
          key,
          contents: &[],
          payload: rev_bytes,
        },
      )
    },
  )
}

/// Releases every temporary `ContentStore` hold in `holds`, continuing past a refusal and returning
/// the first error.
fn release_bulk_holds_raw(
  store: &mut ContentStore,
  holds: &[ContentId],
) -> Result<(), slates_vcs::ContentRefused> {
  let mut first = Ok(());
  for identity in holds {
    first = first.and(store.release(identity).map(drop));
  }
  first
}

/// Releases every temporary `ContentStore` hold in `holds`, mapping any refusal to [`Refused`].
fn release_bulk_holds(store: &mut ContentStore, holds: &[ContentId]) -> Result<(), Refused> {
  release_bulk_holds_raw(store, holds).map_err(|err| Refused::Index(IndexRefused::Content(err)))
}

/// `count` as a `u64`, saturating (a count of rows or bytes in memory never reaches it).
fn to_u64(count: usize) -> u64 {
  u64::try_from(count).unwrap_or(u64::MAX)
}

/// The rendered totals (including exact V1 and V2 file-header byte counts) once `log` grows from
/// `before` `(revisions, data)` to `grown`, computed against `kept` without mutating `kept`.
fn totals_after_kept(
  kept: &KeptRendered,
  log: Log<'_>,
  before: (u32, u64),
  grown: (u32, u64),
) -> Result<RenderedExact, Refused> {
  let prev = crate::render::rendered_totals(log, before).ok_or(Refused::RenderedOverflow)?;
  let next = crate::render::rendered_totals(log, grown).ok_or(Refused::RenderedOverflow)?;
  let files = kept
    .files
    .checked_sub(prev.files)
    .and_then(|files| files.checked_add(next.files));
  let bytes = kept
    .bytes
    .checked_sub(prev.bytes)
    .and_then(|bytes| bytes.checked_add(next.bytes));
  let v1_head_bytes = kept
    .v1_head_bytes
    .checked_sub(prev.v1_head_bytes)
    .and_then(|head| head.checked_add(next.v1_head_bytes));
  let v2_head_bytes = kept
    .v2_head_bytes
    .checked_sub(prev.v2_head_bytes)
    .and_then(|head| head.checked_add(next.v2_head_bytes));
  match (files, bytes, v1_head_bytes, v2_head_bytes) {
    (Some(files), Some(bytes), Some(v1_head_bytes), Some(v2_head_bytes)) => Ok(RenderedExact {
      files,
      bytes,
      v1_head_bytes,
      v2_head_bytes,
    }),
    _ => Err(Refused::RenderedOverflow),
  }
}

/// A group's numbering, as 7.2's `addgroup` numbers one.
struct Planner<'i> {
  /// The index as it was before the group.
  index: &'i HgIndex,
  /// The store its rows live in.
  store: &'i ContentStore,
  /// The log the group goes into.
  log: Log<'i>,
  /// The next number.
  next: u32,
  /// The nodes the group adds, with their numbers.
  added: BTreeMap<Node, u32>,
  /// Each revision's number, in the group's order.
  revs: Vec<u32>,
  /// The revisions the group adds.
  planned: Vec<Planned>,
}

impl<'i> Planner<'i> {
  /// A planner for a group going into `log`.
  fn new(index: &'i HgIndex, store: &'i ContentStore, log: Log<'i>) -> Self {
    Self::with_next(index, store, log, index.len(store, log))
  }

  /// A planner for a group going into `log`, starting at caller-known `next`.
  fn with_next(index: &'i HgIndex, store: &'i ContentStore, log: Log<'i>, next: u32) -> Self {
    Self {
      index,
      store,
      log,
      next,
      added: BTreeMap::new(),
      revs: Vec::new(),
      planned: Vec::new(),
    }
  }

  /// The number `node` has in the log or the group so far.
  fn known(&self, node: &Node) -> Option<u32> {
    self
      .added
      .get(node)
      .copied()
      .or_else(|| self.index.rev(self.store, self.log, node))
  }

  /// A parent's number: [`NONE`] for the null node, else its number in the log or the group.
  fn parent(&self, node: &Node) -> Result<u32, Refused> {
    if *node == NULL_NODE {
      return Ok(NONE);
    }
    self
      .known(node)
      .ok_or(Refused::MissingParent { node: *node })
  }

  /// Places a revision: `None` when the log or the group holds its node already (its number recorded), else its new
  /// number and its parents' numbers.
  fn place(&mut self, node: Node, p1: Node, p2: Node) -> Result<Option<(u32, u32, u32)>, Refused> {
    if let Some(rev) = self.known(&node) {
      self.revs.push(rev);
      return Ok(None);
    }
    let (p1, p2) = (self.parent(&p1)?, self.parent(&p2)?);
    let rev = self.next;
    if rev == NONE {
      return Err(Refused::LogFull);
    }
    self.next = rev.saturating_add(1);
    self.added.insert(node, rev);
    self.revs.push(rev);
    Ok(Some((rev, p1, p2)))
  }
}

/// The first number with no row among numbers held from 0 without a gap, none at `ceiling` or past it: found by
/// doubling, then halving, in twice the logarithm of the count lookups.
fn first_missing(ceiling: u64, held: impl Fn(u64) -> bool) -> u64 {
  if !held(0) {
    return 0;
  }
  let (mut low, mut high) = (0_u64, 1_u64);
  while high < ceiling && held(high) {
    low = high;
    high = high
      .checked_mul(2)
      .map_or(ceiling, |doubled| doubled.min(ceiling));
  }
  while high.saturating_sub(low) > 1 {
    let middle = low.saturating_add(high.saturating_sub(low) / 2);
    if held(middle) {
      low = middle;
    } else {
      high = middle;
    }
  }
  high
}

/// The path a file log's first row's key names (`L`, `f`, the path, a NUL and revision 0); `None` for any other key.
fn first_file_row(key: &[u8]) -> Option<&[u8]> {
  let rest = key.strip_prefix(&[LOG_ROW, FILE_KEY])?;
  let (path, rev) = rest.split_last_chunk::<REV_BYTES>()?;
  let path = path.strip_suffix(&[PATH_END])?;
  (u32::from_be_bytes(*rev) == 0).then_some(path)
}

/// The key of the marker numbered `number`.
fn marker_key(number: u64) -> Vec<u8> {
  let mut key = Vec::with_capacity(core::mem::size_of::<u64>().saturating_add(1));
  key.push(MARKER_ROW);
  key.extend_from_slice(&number.to_be_bytes());
  key
}

/// The key of `node`'s object row.
fn object_key(node: &Node) -> Vec<u8> {
  let mut key = Vec::with_capacity(NODE_LEN.saturating_add(1));
  key.push(OBJECT_ROW);
  key.extend_from_slice(node);
  key
}

/// The first key past every key that begins with `prefix` and adds at most a revision number and a byte.
fn past_prefix(prefix: &[u8]) -> Vec<u8> {
  prefix
    .iter()
    .copied()
    .chain([u8::MAX; REV_BYTES + 1])
    .collect()
}

/// The keys [`HgIndex::numbers_onward`] walks from `log`'s revision `rev`: to the changelog's last row for the changelog,
/// else past every log row.
fn onward_range(log: Log<'_>, rev: u32) -> (Vec<u8>, Vec<u8>) {
  let start = log.row_key(rev);
  let end = match log {
    Log::Changelog => past_prefix(
      start
        .get(..start.len().saturating_sub(REV_BYTES))
        .unwrap_or_default(),
    ),
    Log::Manifest | Log::File(_) => vec![LOG_ROW.saturating_add(1)],
  };
  (start, end)
}

/// The log a log row's `key` names ([`LOG_ROW`], the log's key, the revision): none for a key of no log.
fn log_of_row_key(key: &[u8]) -> Option<Log<'_>> {
  let (tag, rest) = key.split_first()?;
  if *tag != LOG_ROW {
    return None;
  }
  let log_key = rest.get(..rest.len().checked_sub(REV_BYTES)?)?;
  match log_key {
    [CHANGELOG_KEY] => Some(Log::Changelog),
    [MANIFEST_KEY] => Some(Log::Manifest),
    [FILE_KEY, path @ .., PATH_END] => Some(Log::File(path)),
    _ => None,
  }
}

/// A log row's entry numbers, its revision read from its key's last bytes (a changeset links to itself); none for a row
/// that does not decode.
fn decode_numbers(row: &slates_vcs::RowRef<'_>, changelog: bool) -> Option<EntryNumbers> {
  let key = row.key();
  let rev = u32::from_be_bytes(
    key
      .get(key.len().checked_sub(REV_BYTES)?..)?
      .try_into()
      .ok()?,
  );
  if changelog {
    let found = read_changeset(row)?;
    return Some(EntryNumbers {
      rev,
      parents: [found.p1, found.p2],
      link: rev,
      node: found.node,
      flags: found.flags,
      len: found.len,
    });
  }
  let found = read_revision(row)?;
  Some(EntryNumbers {
    rev,
    parents: [found.p1, found.p2],
    link: found.link,
    node: found.node,
    flags: found.flags,
    len: found.len,
  })
}

/// Stack-preferred key of `log`'s number row ([`NUMBER_ROW`]).
fn number_key_small(log: Log<'_>) -> SmallKey {
  let total = log.key_len().saturating_add(1);
  SmallKey::build(total, |buf| {
    if let Some(first) = buf.first_mut() {
      *first = NUMBER_ROW;
    }
    if let Some(tail) = buf.get_mut(1..total) {
      log.write_key(tail);
    }
  })
}

/// The key of `log`'s number row ([`NUMBER_ROW`]).
fn number_key(log: Log<'_>) -> Vec<u8> {
  let mut key = Vec::with_capacity(log.key_len().saturating_add(1));
  key.push(NUMBER_ROW);
  log.push_key(&mut key);
  key
}

/// Stack key of payload index `idx`'s `b'P'` row ([`PAYLOAD_ROW`]).
fn payload_key_bytes(idx: u32) -> [u8; PAYLOAD_KEY_BYTES] {
  let [p0, p1, p2, p3] = idx.to_be_bytes();
  [PAYLOAD_ROW, p0, p1, p2, p3]
}

/// Stack key of log `number`'s revision `rev`'s sized row ([`SIZED_ROW`]).
fn sized_key_bytes(number: u32, rev: u32) -> [u8; SIZED_KEY_BYTES] {
  let [n0, n1, n2, n3] = number.to_be_bytes();
  let [r0, r1, r2, r3] = rev.to_be_bytes();
  [SIZED_ROW, n0, n1, n2, n3, r0, r1, r2, r3]
}

/// Validates a `b'S'` row key for `expected_number` and decodes its big-endian revision number.
fn decode_sized_row_key(key: &[u8], expected_number: u32) -> Option<u32> {
  if key.len() != SIZED_KEY_BYTES || key.first() != Some(&SIZED_ROW) {
    return None;
  }
  let num_end = 1usize.saturating_add(REV_BYTES);
  let num_bytes: [u8; REV_BYTES] = key.get(1..num_end)?.try_into().ok()?;
  if u32::from_be_bytes(num_bytes) != expected_number {
    return None;
  }
  let rev_bytes: [u8; REV_BYTES] = key.get(num_end..SIZED_KEY_BYTES)?.try_into().ok()?;
  Some(u32::from_be_bytes(rev_bytes))
}

/// The key of log `number`'s revision `rev`'s sized row ([`SIZED_ROW`]).
fn sized_key(number: u32, rev: u32) -> Vec<u8> {
  sized_key_bytes(number, rev).to_vec()
}

/// A legacy span-only sized row's body: the chunk's length, then its offset, little-endian.
fn sized_body(span: ChunkSpan) -> [u8; SIZED_BODY_BYTES] {
  let mut body = [0; SIZED_BODY_BYTES];
  let (len, offset) = body.split_at_mut(REV_BYTES);
  len.copy_from_slice(&span.len.to_le_bytes());
  offset.copy_from_slice(&span.offset.to_le_bytes());
  body
}

/// A 29-byte (chunk) or 33-byte (raw) locator-bearing sized row's body: `chunk_len: u32`,
/// `log_offset: u64`, `payload_idx: u32`, `place_offset: u64`, `base_rev: u32`, `form: u8`, plus
/// `place_len: u32` when `form == SIZED_FORM_RAW`, little-endian.
fn sized_locator_body(
  span: ChunkSpan,
  locator: SizedLocator,
) -> ([u8; SIZED_RAW_LOCATOR_BODY_BYTES], usize) {
  let mut body = [0u8; SIZED_RAW_LOCATOR_BODY_BYTES];
  let (span_dst, rest) = body.split_at_mut(SIZED_BODY_BYTES);
  span_dst.copy_from_slice(&sized_body(span));
  let (payload_dst, rest) = rest.split_at_mut(REV_BYTES);
  payload_dst.copy_from_slice(&locator.payload_idx.to_le_bytes());
  let (place_dst, rest) = rest.split_at_mut(LEN_BYTES);
  place_dst.copy_from_slice(&locator.place_offset.to_le_bytes());
  let (base_dst, rest) = rest.split_at_mut(REV_BYTES);
  base_dst.copy_from_slice(&locator.base_rev.to_le_bytes());
  let (form_dst, raw_len_dst) = rest.split_at_mut(1);
  if let Some(byte) = form_dst.first_mut() {
    *byte = if locator.chunk {
      SIZED_FORM_CHUNK
    } else {
      SIZED_FORM_RAW
    };
  }
  if locator.chunk {
    (body, SIZED_LOCATOR_BODY_BYTES)
  } else {
    raw_len_dst.copy_from_slice(&locator.place_len.to_le_bytes());
    (body, SIZED_RAW_LOCATOR_BODY_BYTES)
  }
}

/// Decodes a sized (`b'S'`) row payload: 12 bytes = legacy span-only, 29 bytes = chunk locator
/// (`form == SIZED_FORM_CHUNK`), 33 bytes = raw locator (`form == SIZED_FORM_RAW` + `place_len`);
/// any other length or mismatched form returns `None`.
fn read_sized_entry(body: &[u8]) -> Option<SizedEntry> {
  if body.len() != SIZED_BODY_BYTES
    && body.len() != SIZED_LOCATOR_BODY_BYTES
    && body.len() != SIZED_RAW_LOCATOR_BODY_BYTES
  {
    return None;
  }
  let (len_bytes, rest) = body.split_first_chunk::<REV_BYTES>()?;
  let (offset_bytes, rest) = rest.split_first_chunk::<LEN_BYTES>()?;
  let span = ChunkSpan {
    len: u32::from_le_bytes(*len_bytes),
    offset: u64::from_le_bytes(*offset_bytes),
  };
  if rest.is_empty() {
    return Some(SizedEntry {
      span,
      locator: None,
    });
  }
  let (payload_bytes, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (place_bytes, rest) = rest.split_first_chunk::<LEN_BYTES>()?;
  let (base_bytes, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (&form, tail) = rest.split_first()?;
  let (place_len, chunk) = match (form, tail) {
    (SIZED_FORM_CHUNK, []) => (span.len, true),
    (SIZED_FORM_RAW, tail) if tail.len() == REV_BYTES => {
      let (raw_len_bytes, _) = tail.split_first_chunk::<REV_BYTES>()?;
      (u32::from_le_bytes(*raw_len_bytes), false)
    }
    _ => return None,
  };
  Some(SizedEntry {
    span,
    locator: Some(SizedLocator {
      payload_idx: u32::from_le_bytes(*payload_bytes),
      place_offset: u64::from_le_bytes(*place_bytes),
      place_len,
      base_rev: u32::from_le_bytes(*base_bytes),
      chunk,
    }),
  })
}

/// The sized rows of log `number` from revision `from`, the first chunk at `start`, each of `lengths` in turn: each
/// row's key and span.
fn sized_rows(
  number: u32,
  from: u32,
  (start, lengths): (u64, &[u32]),
) -> Result<Vec<(Vec<u8>, ChunkSpan)>, Refused> {
  let mut offset = start;
  let mut rows = Vec::with_capacity(lengths.len());
  for (rev, len) in (from..).zip(lengths) {
    rows.push((sized_key(number, rev), ChunkSpan { offset, len: *len }));
    offset = offset
      .checked_add(u64::from(*len))
      .ok_or(Refused::RenderedOverflow)?;
  }
  Ok(rows)
}

/// What a log rendered to before a sizing of `rows` from revision `from` (its first chunk at `start`), of which the last
/// `new` were not held: its revisions and its chunks' bytes through the last one held already, a recount's rows over a
/// replay's (none held: `from` and `start`).
fn sized_through(from: u32, start: u64, (rows, new): (&[(Vec<u8>, ChunkSpan)], u64)) -> (u32, u64) {
  let held = rows
    .len()
    .saturating_sub(usize::try_from(new).unwrap_or(usize::MAX));
  match rows.get(..held).and_then(<[_]>::last) {
    Some((_, span)) => (
      from.saturating_add(u32::try_from(held).unwrap_or(u32::MAX)),
      span.offset.saturating_add(u64::from(span.len)),
    ),
    None => (from, start),
  }
}

/// The length of the chunk a stream sends of a revision placed as `placed` ([`Placed`]): a raw place compressed by the
/// stream's own compressor (`revlog_chunk::chunk_len`, its count pass), a chunk place its length. What a landing sizes
/// a revision by once, so no stream compresses to size (main 01a20182's ruling of 2026-11-27 18:56).
///
/// # Errors
/// [`Refused::Unsizable`] where the compressor refuses or the chunk is longer than an entry names.
pub fn chunk_len_of(placed: Placed<'_>, rev: u32) -> Result<u32, Refused> {
  let len = match placed {
    Placed::Raw(bytes) => crate::revlog_chunk::chunk_len(bytes, crate::revlog_chunk::Pass::Count)
      .map_err(|_| Refused::Unsizable { rev })?,
    Placed::Chunk(len) => len,
  };
  u32::try_from(len).map_err(|_| Refused::Unsizable { rev })
}

/// A log row's payload's common part.
fn common_payload(node: Node, p1: u32, p2: u32, flags: u16, len: u64) -> Vec<u8> {
  let mut payload = Vec::with_capacity(CHANGESET_BYTES);
  payload.extend_from_slice(&node);
  payload.extend_from_slice(&p1.to_le_bytes());
  payload.extend_from_slice(&p2.to_le_bytes());
  payload.extend_from_slice(&flags.to_le_bytes());
  payload.extend_from_slice(&len.to_le_bytes());
  payload
}

/// How a revision's content is stored (A-729): the number of its delta's base ([`NONE`] for a whole text), the delta's
/// length, and the delta bytes of its chain since the whole text it rests on.
pub type Stored = (u32, u64, u64);

/// Format: a whole text's delta fields: no base, no delta, no chain.
const WHOLE: Stored = (NONE, 0, 0);

/// Each planned manifest kept as a delta against the one before it where its chain allows, else whole (A-729): the
/// delta put as content and named in the row's place of the text, its base, length and chain added to the payload;
/// every other row's payload given the whole text's fields. Derived: a delta is kept while its chain's delta bytes stay
/// within the text's own length, so a text is rebuilt from at most its own length of deltas over the whole text it rests
/// on (7.2's `deltas.py` refuses a delta longer than its text by the same bound). The puts' holds, for the caller to
/// give back once the rows hold their contents.
/// The texts a push already holds for a group's rows, by node, as the intake handed them (no copy read back).
type GivenTexts<'g, 't> = &'g [(Node, &'t [u8])];

/// Incoming verified changegroup delta `(base_node, delta_bytes, optional_hashed_delta)` reused
/// directly by [`kept_as`] when `base_node` matches the immediately preceding manifest revision.
#[derive(Clone)]
pub(crate) struct IncomingDelta<'t> {
  /// Delta base node as declared in the changegroup.
  pub(crate) base: Node,
  /// Raw `mpatch` delta bytes.
  pub(crate) bytes: &'t [u8],
  /// Optional pre-computed BLAKE3 identity of `bytes` from a worker shard.
  pub(crate) hashed: Option<slates_vcs::Hashed<&'t [u8]>>,
}

/// Caller-supplied manifest text plus optional pre-hashed identities and incoming verified delta
/// for [`HgIndex::append_revisions_given`].
pub(crate) struct GivenManifest<'t> {
  /// The manifest revision's node.
  pub(crate) node: Node,
  /// Full manifest text.
  pub(crate) text: &'t [u8],
  /// Optional pre-computed BLAKE3 identity of `text` (from a worker shard).
  pub(crate) hashed_text: Option<slates_vcs::Hashed<&'t [u8]>>,
  /// Optional verified incoming changegroup delta reused directly when `base` matches the
  /// immediately preceding manifest revision (skipping `delta::encode_lines`).
  pub(crate) incoming_delta: Option<IncomingDelta<'t>>,
}

/// The row a group's first delta applies to: its revision, node, text, and chain delta bytes.
type KeptPrevious<'t> = Option<(u32, Node, Cow<'t, [u8]>, u64)>;

/// Stored content summary of the last row planned by [`kept_as`]: `(bytes, block, stored_bytes)`.
pub(crate) type KeptLast = Option<(ContentId, Option<ContentId>, u64)>;

/// Extracts `(bytes, block, stored_bytes)` for `row` after `kept_as` chose its storage `fields`.
fn row_stored_summary(row: &Planned, fields: Stored, len: Option<u64>) -> KeptLast {
  let &bytes = row.contents.first()?;
  let block = row.contents.get(1).copied();
  let stored_bytes = if fields.0 != NONE {
    fields.1
  } else {
    len.unwrap_or(0)
  };
  Some((bytes, block, stored_bytes))
}

/// Stores `bytes` whole in `store`, using `hashed` when a worker shard already computed its BLAKE3.
fn put_whole_maybe_hashed(
  store: &mut ContentStore,
  bytes: &[u8],
  hashed: Option<slates_vcs::Hashed<&[u8]>>,
) -> Result<ContentId, Refused> {
  match hashed {
    Some(hashed) => store.put_object_whole_hashed(hashed),
    None => store.put_object_whole(bytes),
  }
  .map_err(|refused| Refused::Index(IndexRefused::Content(refused)))
}

/// Stores one planned manifest row as a delta against `previous` when within the chain bound, or
/// whole otherwise, updating `previous` to this row's text and chain length.
fn keep_manifest_row<'t>(
  store: &mut ContentStore,
  row: &mut Planned,
  len: Option<u64>,
  (previous, given): (&mut KeptPrevious<'t>, &[GivenManifest<'t>]),
  puts: &mut Vec<ContentId>,
) -> Result<Stored, Refused> {
  let matched = given
    .iter()
    .find(|item| item.node == row.node && len == Some(crate::read::to_u64(item.text.len())));
  let text = match matched {
    Some(item) => Cow::Borrowed(item.text),
    None => row
      .contents
      .first()
      .zip(len)
      .and_then(|(id, len)| store.object_bytes(id, len))
      .map(Cow::Owned)
      .ok_or(Refused::Unread { rev: row.rev })?,
  };
  let mut fields = WHOLE;
  if let Some((rev, prev_node, prior, chain)) = previous.as_ref()
    && rev.checked_add(1) == Some(row.rev)
  {
    let mut encoded = Vec::new();
    let (delta_bytes, hashed_delta) = match matched.and_then(|item| item.incoming_delta.clone()) {
      Some(incoming) if incoming.base == *prev_node => (incoming.bytes, incoming.hashed),
      _ => {
        crate::delta::encode_lines(prior.as_ref(), &text, &mut encoded)
          .map_err(|_| Refused::Unread { rev: row.rev })?;
        (encoded.as_slice(), None)
      }
    };
    let grown = chain.saturating_add(crate::read::to_u64(delta_bytes.len()));
    if grown <= crate::read::to_u64(text.len()) {
      let put = put_whole_maybe_hashed(store, delta_bytes, hashed_delta)?;
      puts.push(put);
      if let Some(content) = row.contents.first_mut() {
        *content = put;
      }
      fields = (*rev, crate::read::to_u64(delta_bytes.len()), grown);
    }
  }
  if fields.0 == NONE
    && row
      .contents
      .first()
      .is_some_and(|id| !store.holds_whole(id))
  {
    let hashed_text = matched.and_then(|item| item.hashed_text.clone());
    let put = put_whole_maybe_hashed(store, &text, hashed_text)?;
    puts.push(put);
    if let Some(content) = row.contents.first_mut() {
      *content = put;
    }
  }
  *previous = Some((row.rev, row.node, text, fields.2));
  Ok(fields)
}

fn kept_as<'t>(
  store: &mut ContentStore,
  log: Log<'_>,
  planned: &mut [Planned],
  (mut previous, given): (KeptPrevious<'t>, &[GivenManifest<'t>]),
) -> Result<(Vec<ContentId>, KeptLast), Refused> {
  let mut puts = Vec::new();
  let mut last_stored = None;
  for row in planned.iter_mut() {
    let len = row
      .payload
      .get(COMMON_BYTES - LEN_BYTES..COMMON_BYTES)
      .and_then(|len| len.try_into().ok().map(u64::from_le_bytes));
    let fields = if log == Log::Manifest {
      keep_manifest_row(store, row, len, (&mut previous, given), &mut puts)?
    } else {
      WHOLE
    };
    last_stored = row_stored_summary(row, fields, len).or(last_stored);
    row.payload.extend_from_slice(&fields.0.to_le_bytes());
    row.payload.extend_from_slice(&fields.1.to_le_bytes());
    row.payload.extend_from_slice(&fields.2.to_le_bytes());
  }
  Ok((puts, last_stored))
}

/// A file revision's text: its metadata block and its bytes between the markers, `len` long in all.
fn framed_text(
  store: &ContentStore,
  (block, bytes): (&ContentId, &ContentId),
  len: u64,
) -> Option<Vec<u8>> {
  // A block window let go is a text not here, never a block framed short (the 57k push's hang's shape).
  let mut block_bytes: Vec<u8> = Vec::new();
  for window in store.windows(block) {
    block_bytes.extend_from_slice(&window.ok()?);
  }
  let block = block_bytes;
  let markers = crate::read::to_u64(crate::filerev::MARKER.len()).checked_mul(2)?;
  let framing = crate::read::to_u64(block.len()).checked_add(markers)?;
  let bytes = object_text(store, bytes, len.checked_sub(framing)?)?;
  let mut text = Vec::with_capacity(usize::try_from(len).ok()?);
  text.extend_from_slice(crate::filerev::MARKER);
  text.extend_from_slice(&block);
  text.extend_from_slice(crate::filerev::MARKER);
  text.extend_from_slice(&bytes);
  Some(text)
}

/// The object `root` names, `len` bytes, read from its windows into a text of that length (no copy grown from empty);
/// `None` where the store holds another length, or none of it (nothing allocated then).
fn object_text(store: &ContentStore, root: &ContentId, len: u64) -> Option<Vec<u8>> {
  // The text is made only once its first window is read: an object let go allocates nothing.
  let mut windows = store.windows(root);
  let Some(first) = windows.next() else {
    return (len == 0).then(Vec::new);
  };
  // A window let go, or not held: none here, nothing allocated where it is the first.
  let first = first.ok()?;
  let mut text = Vec::with_capacity(usize::try_from(len).ok()?);
  text.extend_from_slice(&first);
  for window in windows {
    text.extend_from_slice(&window.ok()?);
  }
  (crate::read::to_u64(text.len()) == len).then_some(text)
}

/// A payload's common part, read back: the node, the parents, the flags, the length, and what follows.
type Common<'p> = (Node, u32, u32, u16, u64, &'p [u8]);

/// A payload's common part, read back ([`Common`]).
fn read_common(payload: &[u8]) -> Option<Common<'_>> {
  let (node, rest) = payload.split_first_chunk::<NODE_LEN>()?;
  let (p1, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (p2, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (flags, rest) = rest.split_first_chunk::<FLAGS_BYTES>()?;
  let (len, rest) = rest.split_first_chunk::<LEN_BYTES>()?;
  Some((
    *node,
    u32::from_le_bytes(*p1),
    u32::from_le_bytes(*p2),
    u16::from_le_bytes(*flags),
    u64::from_le_bytes(*len),
    rest,
  ))
}

/// A changelog row read back, or `None` for a row that is not one.
fn read_changeset<'s>(row: &RowRef<'s>) -> Option<ChangesetRow<'s>> {
  let (node, p1, p2, flags, len, rest) = read_common(row.payload())?;
  let (manifest, rest) = rest.split_first_chunk::<NODE_LEN>()?;
  let (closed, branch) = rest.split_first()?;
  let mut contents = row.contents();
  let text = contents.next()?;
  if contents.next().is_some() || *closed > 1 {
    return None;
  }
  Some(ChangesetRow {
    node,
    p1,
    p2,
    flags,
    len,
    text,
    manifest: *manifest,
    closed: *closed == 1,
    branch,
  })
}

/// A manifest's or file revision's row read back, or `None` for a row that is not one.
fn read_revision(row: &RowRef<'_>) -> Option<RevisionRow> {
  if row.payload().len() != REVISION_BYTES {
    return None;
  }
  let (node, p1, p2, flags, len, rest) = read_common(row.payload())?;
  let (link, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (has_block, rest) = rest.split_first()?;
  let (base, rest) = rest.split_first_chunk::<REV_BYTES>()?;
  let (stored, rest) = rest.split_first_chunk::<LEN_BYTES>()?;
  let (chain, _) = rest.split_first_chunk::<LEN_BYTES>()?;
  let mut contents = row.contents();
  let bytes = contents.next()?;
  let block = contents.next();
  if contents.next().is_some() || block.is_some() != (*has_block == 1) || *has_block > 1 {
    return None;
  }
  Some(RevisionRow {
    node,
    p1,
    p2,
    link: u32::from_le_bytes(*link),
    flags,
    len,
    bytes,
    block,
    base: u32::from_le_bytes(*base),
    stored: u64::from_le_bytes(*stored),
    chain: u64::from_le_bytes(*chain),
  })
}

#[cfg(test)]
mod topo_heads_tests {
  use slates_vcs::{ContentId, ContentStore};

  use super::{HgIndex, NewChangeset};
  use crate::serve::indexed::{Indexed, State};
  use crate::{Admission, NULL_NODE, Node};

  fn node_of(tag: u8) -> Node {
    let mut node = [0u8; 20];
    node[0] = tag;
    node[19] = tag.wrapping_mul(37).wrapping_add(1);
    node
  }

  fn put_text(store: &mut ContentStore, tag: u8) -> ContentId {
    let body = format!("commit-{tag}\n");
    store.put(body.as_bytes()).expect("store admits text")
  }

  fn oracle_head_revs_and_nodes(index: &HgIndex, store: &ContentStore) -> (Vec<u32>, Vec<Node>) {
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let mut room = Admission::new(1 << 22);
    let view = Indexed::new(
      index,
      store,
      state,
      (crate::render::StepCopy::unlearned(1 << 20, 64), &mut room),
    )
    .expect("unfiltered view");
    let revs =
      crate::serve::discovery::walked_head_revs(&view, &mut room).expect("oracle head revs");
    let nodes = revs
      .iter()
      .rev()
      .map(|&rev| crate::serve::Repository::node(&view, rev).expect("head node"))
      .collect();
    (revs, nodes)
  }

  /// Leap H3: do build an HgIndex through empty, linear, branching, closed-branch, duplicate-push,
  /// merge, and forked histories. Expect `topological_head_revs` (oldest-first) and
  /// `topological_head_nodes` (newest-first, matching `serve::discovery::heads`) to equal the
  /// full-scan discovery oracle at every step.
  #[test]
  fn maintained_topological_heads_match_discovery_oracle_across_dag_shapes() {
    let mut store = ContentStore::new(1 << 24, 1 << 12).expect("content store");
    let mut index = HgIndex::new();
    let assert_matches = |idx: &HgIndex, st: &ContentStore| {
      let (revs, nodes) = oracle_head_revs_and_nodes(idx, st);
      assert_eq!(idx.topological_head_revs(), revs);
      assert_eq!(idx.topological_head_nodes(st), Some(nodes));
    };
    assert_matches(&index, &store);

    let n0 = node_of(1);
    let n1 = node_of(2);
    let n2 = node_of(3);
    let n3 = node_of(4);
    let n4 = node_of(5);
    let n5 = node_of(6);

    let t0 = put_text(&mut store, 1);
    let t1 = put_text(&mut store, 2);
    let t2 = put_text(&mut store, 3);
    let t3 = put_text(&mut store, 4);
    let t4 = put_text(&mut store, 5);
    let t5 = put_text(&mut store, 6);

    let mk = |node, p1, p2, text, branch: &'static [u8], closed| NewChangeset {
      node,
      p1,
      p2,
      flags: 0,
      len: 9,
      text,
      manifest: NULL_NODE,
      closed,
      branch,
    };

    // Linear root + child, plus a duplicate of root that must be ignored without corrupting heads.
    index
      .append_changesets(
        &mut store,
        &[
          mk(n0, NULL_NODE, NULL_NODE, t0, b"default", false),
          mk(n1, n0, NULL_NODE, t1, b"default", false),
          mk(n0, NULL_NODE, NULL_NODE, t0, b"default", false),
        ],
      )
      .expect("linear append");
    assert_eq!(index.topological_head_revs(), vec![1]);
    assert_matches(&index, &store);

    // Fork a second head on a named branch and a closed branch head from n0.
    index
      .append_changesets(
        &mut store,
        &[
          mk(n2, n0, NULL_NODE, t2, b"feat", false),
          mk(n3, n0, NULL_NODE, t3, b"closed-br", true),
        ],
      )
      .expect("branching append");
    assert_eq!(index.topological_head_revs(), vec![1, 2, 3]);
    assert_matches(&index, &store);

    // Fork the index before merging; parent and fork must diverge independently.
    let mut forked = index.fork(&mut store).expect("fork");
    index
      .append_changesets(&mut store, &[mk(n4, n1, n2, t4, b"default", false)])
      .expect("merge on parent");
    assert_eq!(index.topological_head_revs(), vec![3, 4]);
    assert_matches(&index, &store);

    // Fork still sees [1, 2, 3] until it merges n2 and n3 itself.
    assert_eq!(forked.topological_head_revs(), vec![1, 2, 3]);
    forked
      .append_changesets(&mut store, &[mk(n5, n2, n3, t5, b"feat", false)])
      .expect("merge on fork");
    assert_eq!(forked.topological_head_revs(), vec![1, 4]);
    assert_matches(&forked, &store);
  }

  /// W12-A2 P4 #1 (`HgIndex::changesets_range` half-open `[start, end)` boundary): Do: append
  /// revisions 0..3 and query `changesets_range` with `(0, u32::MAX)`, `(1, 3)`, `(2, 2)`, and
  /// `(3, 1)`. Expect: half-open `[start, end)` matches `changeset(rev)` in ascending order with
  /// zero off-by-one or overflow at `end == u32::MAX` and empty iterators when `start >= end`.
  #[test]
  fn changesets_range_handles_u32_max_and_empty_bounds() {
    let mut store = ContentStore::new(1 << 20, 1 << 12).expect("content store");
    let mut index = HgIndex::new();
    let n0 = node_of(10);
    let n1 = node_of(11);
    let n2 = node_of(12);
    let t0 = put_text(&mut store, 10);
    let t1 = put_text(&mut store, 11);
    let t2 = put_text(&mut store, 12);
    let mk = |node, p1, text| NewChangeset {
      node,
      p1,
      p2: NULL_NODE,
      flags: 0,
      len: 9,
      text,
      manifest: NULL_NODE,
      closed: false,
      branch: b"default",
    };
    index
      .append_changesets(
        &mut store,
        &[mk(n0, NULL_NODE, t0), mk(n1, n0, t1), mk(n2, n1, t2)],
      )
      .expect("append");

    let all: Vec<(u32, Node)> = index
      .changesets_range(&store, 0, u32::MAX)
      .map(|item| {
        let (rev, row) = item.expect("row");
        (rev, row.node)
      })
      .collect();
    assert_eq!(all, vec![(0, n0), (1, n1), (2, n2)]);

    let sub: Vec<(u32, Node)> = index
      .changesets_range(&store, 1, 3)
      .map(|item| {
        let (rev, row) = item.expect("row");
        (rev, row.node)
      })
      .collect();
    assert_eq!(sub, vec![(1, n1), (2, n2)]);

    assert_eq!(index.changesets_range(&store, 2, 2).count(), 0);
    assert_eq!(index.changesets_range(&store, 3, 1).count(), 0);
    assert_eq!(
      index.changesets_range(&store, u32::MAX, u32::MAX).count(),
      0
    );
  }

  /// R1 V1 Blocker #4(d) (hostile `read_sized_entry` decode boundaries):
  /// Do: feed `read_sized_entry` every rejected length (`0, 11, 13, 28, 30, 32, 34`), bad `form`
  /// tag `2` on 29B and 33B bodies, and mismatched `(SIZED_FORM_CHUNK, 4B tail)` &
  /// `(SIZED_FORM_RAW, 0B tail)`, alongside valid 12B, 29B chunk-locator, and 33B raw-locator
  /// encodings.
  /// Expect: every valid form round-trips losslessly and every malformed length/tag/mismatch
  /// returns `None` cleanly.
  #[test]
  fn r1_blocker4_read_sized_entry_rejects_hostile_lengths_and_mismatched_forms() {
    use super::{
      ChunkSpan, NONE, SIZED_LOCATOR_BODY_BYTES, SIZED_RAW_LOCATOR_BODY_BYTES, SizedEntry,
      SizedLocator, read_sized_entry, sized_body, sized_locator_body,
    };
    let span = ChunkSpan {
      offset: 4096,
      len: 123,
    };
    let legacy = sized_body(span);
    assert_eq!(
      read_sized_entry(&legacy),
      Some(SizedEntry {
        span,
        locator: None,
      })
    );

    let chunk_loc = SizedLocator {
      payload_idx: 7,
      place_offset: 8192,
      place_len: span.len,
      base_rev: 3,
      chunk: true,
    };
    let (chunk_buf, chunk_len) = sized_locator_body(span, chunk_loc);
    assert_eq!(chunk_len, SIZED_LOCATOR_BODY_BYTES);
    assert_eq!(
      read_sized_entry(&chunk_buf[..chunk_len]),
      Some(SizedEntry {
        span,
        locator: Some(chunk_loc),
      })
    );

    let raw_loc = SizedLocator {
      payload_idx: 9,
      place_offset: 16_384,
      place_len: 999,
      base_rev: NONE,
      chunk: false,
    };
    let (raw_buf, raw_len) = sized_locator_body(span, raw_loc);
    assert_eq!(raw_len, SIZED_RAW_LOCATOR_BODY_BYTES);
    assert_eq!(
      read_sized_entry(&raw_buf[..raw_len]),
      Some(SizedEntry {
        span,
        locator: Some(raw_loc),
      })
    );

    assert_hostile_sized_tags(&chunk_buf[..SIZED_LOCATOR_BODY_BYTES], &raw_buf);
  }

  fn assert_hostile_sized_tags(chunk_bytes: &[u8], raw_bytes: &[u8]) {
    use super::{SIZED_FORM_CHUNK, SIZED_FORM_RAW, SIZED_LOCATOR_BODY_BYTES, read_sized_entry};
    for bad_len in [0_usize, 11, 13, 28, 30, 32, 34] {
      let buf = vec![0u8; bad_len];
      assert_eq!(
        read_sized_entry(&buf),
        None,
        "hostile length {bad_len} must be rejected"
      );
    }

    // Bad form tag `2` on both 29B and 33B payloads.
    let mut bad_tag_29 = chunk_bytes.to_vec();
    bad_tag_29[SIZED_LOCATOR_BODY_BYTES - 1] = 2;
    assert_eq!(read_sized_entry(&bad_tag_29), None);

    let mut bad_tag_33 = raw_bytes.to_vec();
    bad_tag_33[SIZED_LOCATOR_BODY_BYTES - 1] = 2;
    assert_eq!(read_sized_entry(&bad_tag_33), None);

    // Mismatched (SIZED_FORM_CHUNK, 4B tail) on 33B payload.
    let mut chunk_with_tail = raw_bytes.to_vec();
    chunk_with_tail[SIZED_LOCATOR_BODY_BYTES - 1] = SIZED_FORM_CHUNK;
    assert_eq!(read_sized_entry(&chunk_with_tail), None);

    // Mismatched (SIZED_FORM_RAW, 0B tail) on 29B payload.
    let mut raw_without_tail = chunk_bytes.to_vec();
    raw_without_tail[SIZED_LOCATOR_BODY_BYTES - 1] = SIZED_FORM_RAW;
    assert_eq!(read_sized_entry(&raw_without_tail), None);
  }

  /// Observable `HgIndex` state tuple used to verify atomic rollback on `OverBudget`.
  type HgIndexStateSnapshot = (u32, Vec<u32>, Vec<u32>, u64, Vec<(Vec<u8>, Vec<u8>)>);

  /// Captures `(changelog_len, branch_heads, topo_heads, kept.appended, rows)` for rollback checks.
  fn snapshot_hg_index_state(
    idx: &mut super::HgIndex,
    store: &slates_vcs::ContentStore,
  ) -> HgIndexStateSnapshot {
    let rows = idx
      .rows()
      .iter(store)
      .map(|row| (row.key().to_vec(), row.body().to_vec()))
      .collect();
    (
      idx.len(store, super::Log::Changelog),
      idx.branch_heads().head_revs(),
      idx.topological_head_revs(),
      idx.kept.appended,
      rows,
    )
  }

  /// Builds a one-changeset `BulkIndexBatch` extending `(prev_rev, prev_node)` to `rev`.
  fn single_changeset_bulk_batch(
    store: &mut slates_vcs::ContentStore,
    window: usize,
    rev: u32,
    prev_rev: u32,
    prev_node: [u8; 20],
  ) -> ([u8; 20], super::BulkIndexBatch) {
    let mut node = [0u8; 20];
    node[0] = u8::try_from(rev + 1).unwrap();
    let text = store.put_object(b"x").unwrap();
    let mut batch = super::BulkIndexBatch::new();
    batch.note_put_hold(text);
    batch
      .push_changeset(
        window,
        rev,
        prev_rev,
        super::NONE,
        super::NewChangeset {
          node,
          p1: prev_node,
          p2: [0u8; 20],
          flags: 0,
          len: 1,
          text,
          manifest: [0u8; 20],
          closed: false,
          branch: b"default",
        },
      )
      .unwrap();
    (node, batch)
  }

  /// Seeds `next_rev` linear changesets and prepares `next_rev`'s batch (sealing an `Endings`
  /// chunk), clamps budget to `used + extra`, and asserts 100% rollback if `OverBudget` fires.
  fn assert_endings_over_budget_trial(window: usize, next_rev: u32, extra: u64) -> bool {
    use super::{HgIndex, NONE, Refused};
    use slates_vcs::{ContentRefused, ContentStore, IndexRefused};

    let mut trial_store = ContentStore::new(1 << 20, window).unwrap();
    let mut trial_idx = HgIndex::new();
    let mut prev_node = [0u8; 20];
    let mut prev_rev = NONE;
    for rev in 0..next_rev {
      let (node, batch) =
        single_changeset_bulk_batch(&mut trial_store, window, rev, prev_rev, prev_node);
      trial_idx.flush_bulk_batch(&mut trial_store, batch).unwrap();
      prev_node = node;
      prev_rev = rev;
    }
    let (_, next_batch) =
      single_changeset_bulk_batch(&mut trial_store, window, next_rev, prev_rev, prev_node);
    let before = snapshot_hg_index_state(&mut trial_idx, &trial_store);
    let cap = trial_store.used().saturating_add(extra);
    let prev_budget = trial_store.budget();
    trial_store.set_budget(cap);
    let res = trial_idx.flush_bulk_batch(&mut trial_store, next_batch);
    trial_store.set_budget(prev_budget);

    let hit_over_budget = match res {
      Err(Refused::Index(IndexRefused::Content(ContentRefused::OverBudget { .. }))) => {
        let after = snapshot_hg_index_state(&mut trial_idx, &trial_store);
        assert_eq!(
          after.0, before.0,
          "extra={extra}: changelog_len mutated on OverBudget"
        );
        assert_eq!(
          after.1, before.1,
          "extra={extra}: branch_heads mutated on OverBudget"
        );
        assert_eq!(
          after.2, before.2,
          "extra={extra}: topo_heads mutated on OverBudget"
        );
        assert_eq!(
          after.3, before.3,
          "extra={extra}: kept.appended mutated on OverBudget"
        );
        assert_eq!(
          after.4, before.4,
          "extra={extra}: index rows mutated on OverBudget"
        );
        true
      }
      Ok(_) => false,
      Err(other) => panic!("unexpected refusal at extra={extra}: {other:?}"),
    };
    trial_idx.release(&mut trial_store).unwrap();
    hit_over_budget
  }

  /// P1-3b RED->GREEN: `HgIndex::flush_bulk_batch` must remain 100% atomic on `OverBudget`
  /// during `Endings` chunk sealing — leaving `rows`, `branch_heads`, `topo_heads`,
  /// `changelog_len`, and `kept.appended` completely unchanged.
  #[test]
  fn p1_3_flush_bulk_batch_is_atomic_on_endings_over_budget() {
    use super::endings_a_chunk;
    use slates_vcs::ContentStore;

    // Use a small window so `endings_a_chunk` is small and sealing an endings chunk triggers
    // deterministically on a tiny batch.
    let window = 256_usize;
    let probe_store = ContentStore::new(1 << 20, window).unwrap();
    let per_chunk = endings_a_chunk(&probe_store);
    assert!((1..=32).contains(&per_chunk), "per_chunk={per_chunk}");
    let next_rev = u32::try_from(per_chunk).unwrap();

    let mut saw_over_budget = false;
    for extra in (0..=1024_u64).step_by(16) {
      saw_over_budget |= assert_endings_over_budget_trial(window, next_rev, extra);
    }
    assert!(
      saw_over_budget,
      "non-vacuity: must hit OverBudget at least once"
    );
  }

  /// R2 Hg-P4-1 RED->GREEN: `HgIndex::flush_bulk_pair` must drain `put_holds` on `prev` and `cur`
  /// as holds are released so a release error cannot leave already-released holds for a subsequent
  /// `abort` to double-release.
  #[test]
  fn r2_flush_bulk_pair_drains_put_holds_on_release_error() {
    use super::{BulkIndexBatch, HgIndex};
    use slates_vcs::{ContentId, ContentStore};

    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let mut index = HgIndex::new();
    let valid_prev = store.put_object(b"prev-hold").unwrap();
    let valid_cur = store.put_object(b"cur-hold").unwrap();
    let extra_hold = store.put_object(b"cur-hold").unwrap();
    assert_eq!(valid_cur, extra_hold);
    let bogus = ContentId([0xEE; 32]);

    let mut prev = BulkIndexBatch::new();
    prev.note_put_hold(valid_prev);
    let mut cur = BulkIndexBatch::new();
    cur.note_put_hold(valid_cur);
    cur.note_put_hold(bogus);

    let err = index.flush_bulk_pair(&mut store, Some(&mut prev), Some(&mut cur));
    assert!(
      err.is_err(),
      "bogus hold must make release_pair_holds return Err"
    );
    assert!(
      prev.put_holds.is_empty() && cur.put_holds.is_empty(),
      "released put_holds must be drained before returning Err"
    );
    assert!(
      cur.abort(&mut store).is_ok(),
      "aborting cur after flush_bulk_pair release error must not double-release"
    );
    assert!(
      prev.abort(&mut store).is_ok(),
      "aborting prev after flush_bulk_pair release error must not double-release"
    );
    // The caller's independent extra hold on `valid_cur` must still exist (not double-released).
    assert!(
      store.release(&extra_hold).is_ok(),
      "extra independent hold must survive flush_bulk_pair + abort"
    );
    index.release(&mut store).unwrap();
    assert_eq!(store.used(), 0);
  }
}
