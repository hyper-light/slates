//! Content by identity (§4.17.1 "Objects" item 1; §4.11; D-6): every object's raw bytes, the bytes its tool hashes to
//! name it, are kept once, named by their BLAKE3 identity, however many objects, tools and repositories name them.
//!
//! **One copy.** A put hashes the bytes and, when the store already holds that identity, counts one more holder and
//! stores nothing ([`ContentCounters::deduplicated`], the non-vacuity counter the tests read). So a git blob, the same
//! file's Mercurial file revision and a Subversion text are one content, and a fork's objects are its parent's. The
//! identity is always the store's own hash of the bytes it keeps: a caller cannot name content by an identity it
//! computed, so a stored content always holds the bytes its identity names.
//!
//! **One window at most.** The content plane keeps content in page-multiple chunks no longer than its window (§2.3's
//! chunk arenas; D-6; sixteen base pages, `slates_vfs::content::chunk_bytes`), and the owner gives the store that
//! window when it makes it ([`ContentStore::new`]): no content the store holds is longer. An object longer than a
//! window is cut at the offsets a volume cuts a file's bytes at, `0, w, 2w, …` (`slates_vfs`'s `window_of`), so a
//! window of an object and the same window of the same file in a version's tree have one identity: the condition for
//! §4.17.1's "a checkout costs metadata and no bytes" once one content index holds both (GAPS). Its windows are named
//! by a list of their identities, and a list longer than a window by lists of lists, up to one root
//! ([`ContentStore::put_object`]); a list holds each identity it names once for each time it names it. An object of at
//! most one window is that window, so its root is the plain BLAKE3 of its bytes.
//!
//! **The identity rule** (main's ruling, 2026-11-20; R8: a fleet never needs uniform page sizes). An object's identity,
//! what a put answers and every caller names it by, is the plain BLAKE3 of its bytes, whatever window cut it: the window
//! is sixteen of this node's base pages, 256 KiB on macOS arm64 and 64 KiB on 4 KiB Linux, so a root differs between
//! nodes and must never cross one. The store keeps a node-local name from the identity of each object longer than a
//! window to its root ([`ContentStore::put_object`], [`ContentStore::finish_object`]), every read, hold and release by an
//! identity resolves it, and a freed root takes its name with it. A record, an entry, a homed window and a dedup key name
//! the identity; each node maps it to its own tree.
//!
//! **Identities by form** ([`Form`]). A window is named by the plain BLAKE3 of its bytes, as a volume's sealed chunk
//! and an archive's chunk are (§4.11). A list and an index's table ([`crate::table`]) are named by BLAKE3 in its
//! key-derivation mode under a context of their own [B: the `blake3` crate's `derive_key`, "a hardcoded, globally
//! unique, and application-specific context string"], so no bytes a client sends can be taken for either. Without it a
//! pushed window equal to a list's bytes would be read as the identities it spells, and one equal to a table's bytes
//! would keep the table's content alive past the table, and with it every content the table's rows held.
//!
//! **Held by count.** Each holder (a list, a tail row, a table, a quarantined object; see the crate's docs) takes one
//! count and gives it back once. A content is freed with its last count; a freed list gives back what it named, a
//! level at a time, and [`ContentStore::release`] hands the freed bytes back, so a caller whose content names other
//! content (a table naming its rows' objects) can release what it named.
//!
//! **Derived nodes** ([`Form::Derived`], A-647). Derived data ([`crate::derived`]) is kept as trees of nodes, each the
//! identities of the contents it names (files' contents, other nodes) and a payload of its type's. A node holds what it
//! names, and freeing it gives that back, as a list's does; so a value lives exactly as long as something holds its
//! root, and two values that share a subtree share its nodes. Its identity is derived under a context of its own, so no
//! bytes a client sends can be taken for a node, whose freeing would give back contents it never held.
//!
//! **Within a budget.** The store counts the bytes it keeps, and the bytes structures beside it charge to it (an
//! index's tail and its runs' fences, [`ContentStore::charge`]), against a budget the caller derives from its shard's
//! memory (§4.2) and may derive again as pressure moves ([`ContentStore::set_budget`]). A put or a charge past it is
//! refused, [`ContentRefused::OverBudget`], with nothing changed; an object's whole tree, and an index's tables, are
//! admitted as one step before a byte of them is kept. A lowered budget refuses new bytes until releases bring the
//! store under it, and never drops what is held.
//!
//! Lookups (`entries`, `objects`, `rooted`) are O(1) hash maps keyed directly by the first eight
//! bytes of each cryptographic BLAKE3 [`ContentId`]; `entries` is radix-sharded by the last byte of
//! each identity across 256 independent sub-tables so growth stays smooth without giant contiguous
//! table reallocations. The paged-image families keep ordered indexes (`lists` and `names` as
//! [`BTreeSet`]s, `aways_by_number` as a [`BTreeMap`] by let-go number per A-923) so every image
//! page (`lists_in`, `names_in`, `aways_in`) and walk (`lists`, `names`, `aways`) is deterministic
//! and bounded by the page.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::mem::size_of;
use std::num::NonZeroUsize;

use crate::preimage::{PreimageCounts, Preimages};

/// Zero-overhead hasher for [`ContentId`]: every content identity is already a 256-bit
/// cryptographic BLAKE3 digest, so its first eight bytes are uniform and collision-resistant
/// without re-hashing.
#[derive(Default)]
struct ContentIdHasher(u64);

impl Hasher for ContentIdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    if let Some(head) = bytes.first_chunk::<{ size_of::<u64>() }>() {
      self.0 = u64::from_ne_bytes(*head);
    }
  }
}

/// Builder for [`ContentIdHasher`].
#[derive(Clone, Copy, Debug, Default)]
struct ContentIdBuildHasher;

impl BuildHasher for ContentIdBuildHasher {
  type Hasher = ContentIdHasher;

  fn build_hasher(&self) -> ContentIdHasher {
    ContentIdHasher::default()
  }
}

/// Format: one shard per value of the last byte of a cryptographic BLAKE3 [`ContentId`]
/// (`IDENTITY_BYTES - 1`), independent of the first eight bytes hashed by [`ContentIdHasher`].
/// Partitioning `entries` across 256 shards preserves O(1) lookup while cutting each hash-table
/// reallocation cliff by 256× so steady-state growth never triggers a single multi-hundred-KiB
/// allocation spike.
const ENTRY_SHARDS: usize = 1 << u8::BITS;

/// Radix-sharded O(1) map from [`ContentId`] to [`Held`] across `1 << u8::BITS` shards.
/// Fixed array length makes a missing shard unrepresentable.
#[derive(Debug)]
struct EntryMap {
  shards: Box<[HashMap<ContentId, Held, ContentIdBuildHasher>; ENTRY_SHARDS]>,
  len: usize,
}

impl EntryMap {
  /// An empty map with [`ENTRY_SHARDS`] empty sub-tables.
  fn new() -> Self {
    let shards = Box::new(std::array::from_fn(|_| {
      HashMap::with_hasher(ContentIdBuildHasher)
    }));
    Self { shards, len: 0 }
  }

  /// Shard index for `identity` from its last byte (statistically independent of bytes `0..8`).
  #[inline]
  fn shard_index(identity: &ContentId) -> usize {
    identity.0.last().copied().map_or(0, usize::from)
  }

  /// Total shard borrow for any `u8` shard index (`0..ENTRY_SHARDS`) without indexing.
  #[inline]
  fn shard(&self, identity: &ContentId) -> &HashMap<ContentId, Held, ContentIdBuildHasher> {
    let idx = Self::shard_index(identity);
    let [first, rest @ ..] = &*self.shards;
    idx
      .checked_sub(1)
      .and_then(|sub| rest.get(sub))
      .unwrap_or(first)
  }

  /// Total mutable shard borrow for any `u8` shard index (`0..ENTRY_SHARDS`) without indexing.
  #[inline]
  fn shard_mut(
    &mut self,
    identity: &ContentId,
  ) -> &mut HashMap<ContentId, Held, ContentIdBuildHasher> {
    let idx = Self::shard_index(identity);
    let [first, rest @ ..] = &mut *self.shards;
    idx
      .checked_sub(1)
      .and_then(|sub| rest.get_mut(sub))
      .unwrap_or(first)
  }

  /// Whether `identity` is held.
  #[inline]
  fn contains_key(&self, identity: &ContentId) -> bool {
    self.shard(identity).contains_key(identity)
  }

  /// Borrows the entry held under `identity`.
  #[inline]
  fn get(&self, identity: &ContentId) -> Option<&Held> {
    self.shard(identity).get(identity)
  }

  /// Mutably borrows the entry held under `identity`.
  #[inline]
  fn get_mut(&mut self, identity: &ContentId) -> Option<&mut Held> {
    self.shard_mut(identity).get_mut(identity)
  }

  /// Inserts `held` under `identity`, returning any replaced entry.
  fn insert(&mut self, identity: ContentId, held: Held) -> Option<Held> {
    let previous = self.shard_mut(&identity).insert(identity, held);
    if previous.is_none() {
      self.len = self.len.saturating_add(1);
    }
    previous
  }

  /// Removes and returns the entry held under `identity`.
  fn remove(&mut self, identity: &ContentId) -> Option<Held> {
    let removed = self.shard_mut(identity).remove(identity);
    if removed.is_some() {
      self.len = self.len.saturating_sub(1);
    }
    removed
  }

  /// Number of entries held across all shards.
  #[inline]
  fn len(&self) -> usize {
    self.len
  }

  /// Whether no entries are held.
  #[inline]
  fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// Iterates over every held `(identity, entry)` pair across all shards.
  fn iter(&self) -> impl Iterator<Item = (&ContentId, &Held)> + '_ {
    self.shards.iter().flat_map(HashMap::iter)
  }

  /// Iterates over every held identity across all shards.
  fn keys(&self) -> impl Iterator<Item = &ContentId> + '_ {
    self.shards.iter().flat_map(HashMap::keys)
  }

  /// Iterates over every held entry across all shards.
  fn values(&self) -> impl Iterator<Item = &Held> + '_ {
    self.shards.iter().flat_map(HashMap::values)
  }
}

/// Format: a content identity's bytes, BLAKE3's output length.
pub const IDENTITY_BYTES: usize = blake3::OUT_LEN;

/// What a store kept or let go since its owner last took it ([`ContentStore::changes`]): each list with its bytes, none
/// once freed; each name with its root, none once unnamed.
pub type Changes<'a> = (
  Vec<(ContentId, Option<&'a [u8]>)>,
  Vec<(ContentId, Option<ContentId>)>,
);

/// Format: the context a list's identity is derived under ([`Form::List`]), in the form the `blake3` crate's
/// `derive_key` documents: "\[application\] \[commit timestamp\] \[purpose\]".
const LIST_CONTEXT: &str =
  "slates-vcs 2026-11-19 object store: the identities of an object's windows";

/// Format: the context a table's identity is derived under ([`Form::Table`]).
const TABLE_CONTEXT: &str = "slates-vcs 2026-11-19 object store: an index table";

/// Format: the context a derived value's node's identity is derived under ([`Form::Derived`], A-647).
const DERIVED_CONTEXT: &str = "slates-vcs 2026-11-19 object store: a derived value's node";

/// Format: the bytes of a derived node's count of the contents it names, little-endian ([`DerivedNode`]).
pub const NAMES_COUNT_BYTES: usize = size_of::<u32>();

/// A content identity: the BLAKE3 of the content's bytes, in the mode its [`Form`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentId(pub [u8; IDENTITY_BYTES]);

/// Bytes paired with their plain BLAKE3 [`ContentId`] already computed inside `slates-vcs`
/// ([`Hashed::of`]): allows worker shards to compute content identities in parallel while
/// preserving [`ContentStore`]'s invariant that no caller can forge a mismatched identity (the
/// fields are private to this module).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hashed<B = Vec<u8>> {
  bytes: B,
  identity: ContentId,
}

impl<B: AsRef<[u8]>> Hashed<B> {
  /// Hashes `bytes` with plain BLAKE3 and pairs them with the resulting [`ContentId`].
  pub fn of(bytes: B) -> Self {
    let identity = ContentId::of(bytes.as_ref());
    Self { bytes, identity }
  }

  /// Borrows the paired bytes and identity without cloning or moving.
  pub fn as_ref(&self) -> Hashed<&[u8]> {
    Hashed {
      bytes: self.bytes.as_ref(),
      identity: self.identity,
    }
  }

  /// The paired bytes.
  pub fn bytes(&self) -> &[u8] {
    self.bytes.as_ref()
  }
}

impl<B> Hashed<B> {
  /// The plain BLAKE3 identity computed by [`Hashed::of`].
  pub fn identity(&self) -> ContentId {
    self.identity
  }

  /// Unwraps the underlying bytes buffer.
  pub fn into_bytes(self) -> B {
    self.bytes
  }
}

/// Streaming, non-forgeable plain-BLAKE3 assembler for one window's bytes arriving in bounded
/// pieces (such as `slates-store` 64 KiB pieces covering a 256 KiB content window).
///
/// Owns its backing buffer privately inside `slates-vcs`, hashing each contiguous prefix as soon
/// as pieces land while bytes remain L1-hot and overlapping hashing with store I/O. Already-hashed
/// prefixes are strictly immutable and overlapping or out-of-bounds writes are refused, so
/// [`HashedWindowBuilder::finish`] guarantees the returned [`Hashed<Vec<u8>>`] equals
/// `Hashed::of(bytes)` bit-for-bit.
///
/// `pending` uses a sorted `Vec` that is cache-optimal for bounded store piece pipelines
/// (typically 4–16 pieces per 256 KiB window); callers should not feed unboundedly many tiny
/// out-of-order spans into one builder.
#[derive(Debug)]
pub struct HashedWindowBuilder {
  bytes: Vec<u8>,
  hashed_to: usize,
  /// Sorted, non-overlapping written spans strictly past `hashed_to` awaiting earlier pieces.
  pending: Vec<(usize, usize)>,
  hasher: blake3::Hasher,
}

impl HashedWindowBuilder {
  /// Reserves an exact `len`-byte buffer for streaming window assembly; returns `None` on OOM.
  pub fn try_new(len: usize) -> Option<Self> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).ok()?;
    bytes.resize(len, 0);
    Some(Self {
      bytes,
      hashed_to: 0,
      pending: Vec::new(),
      hasher: blake3::Hasher::new(),
    })
  }

  /// Writes `src` into `offset..offset + src.len()`, immediately hashing any newly contiguous
  /// prefix starting at `hashed_to`. Returns `false` (leaving state unchanged) if the range is
  /// out of bounds, touches already-hashed bytes, or overlaps an earlier pending span.
  pub fn write_at(&mut self, offset: usize, src: &[u8]) -> bool {
    if src.is_empty() {
      return offset <= self.bytes.len();
    }
    let Some(end) = offset.checked_add(src.len()) else {
      return false;
    };
    if offset < self.hashed_to || end > self.bytes.len() {
      return false;
    }
    if offset == self.hashed_to {
      return self.write_contiguous(offset, end, src);
    }
    self.write_pending(offset, end, src)
  }

  /// Copies `src` directly at the contiguous frontier `offset == self.hashed_to` and drains any
  /// immediately following pending spans.
  fn write_contiguous(&mut self, offset: usize, end: usize, src: &[u8]) -> bool {
    if self.pending.first().is_some_and(|&(start, _)| end > start) {
      return false;
    }
    let Some(dst) = self.bytes.get_mut(offset..end) else {
      return false;
    };
    dst.copy_from_slice(src);
    self.hasher.update(src);
    self.hashed_to = end;
    self.drain_pending();
    true
  }

  /// Records an out-of-order span past `self.hashed_to`, rejecting any overlap with existing spans.
  fn write_pending(&mut self, offset: usize, end: usize, src: &[u8]) -> bool {
    let pos = self.pending.partition_point(|&(start, _)| start < offset);
    let overlaps_prev = pos
      .checked_sub(1)
      .and_then(|prev| self.pending.get(prev))
      .is_some_and(|&(_, prev_end)| prev_end > offset);
    let overlaps_next = self
      .pending
      .get(pos)
      .is_some_and(|&(next_start, _)| end > next_start);
    if overlaps_prev || overlaps_next {
      return false;
    }
    let Some(dst) = self.bytes.get_mut(offset..end) else {
      return false;
    };
    dst.copy_from_slice(src);
    self.pending.insert(pos, (offset, end));
    true
  }

  /// Hashes any leading pending spans that now connect contiguously to `self.hashed_to`.
  fn drain_pending(&mut self) {
    while self
      .pending
      .first()
      .is_some_and(|&(start, _)| start == self.hashed_to)
    {
      let (start, end) = self.pending.remove(0);
      if let Some(slice) = self.bytes.get(start..end) {
        self.hasher.update(slice);
        self.hashed_to = end;
      }
    }
  }

  /// Truncates the unhashed tail to `new_len` (used when a pipelined read observes a short piece
  /// and switches to sequential [`Self::push_tail`]). Refuses if `new_len` cuts into already-hashed
  /// bytes, exceeds `bytes.len()`, or splits an existing pending span.
  pub fn truncate_unhashed(&mut self, new_len: usize) -> bool {
    if new_len < self.hashed_to || new_len > self.bytes.len() {
      return false;
    }
    if self
      .pending
      .iter()
      .any(|&(start, end)| start < new_len && end > new_len)
    {
      return false;
    }
    self.pending.retain(|&(_, end)| end <= new_len);
    self.bytes.truncate(new_len);
    true
  }

  /// Appends `src` after all preceding bytes are already written and hashed (`pending.is_empty()`
  /// and `hashed_to == bytes.len()`), hashing `src` immediately.
  pub fn push_tail(&mut self, src: &[u8]) -> bool {
    if !self.pending.is_empty() || self.hashed_to != self.bytes.len() {
      return false;
    }
    let Some(next) = self.hashed_to.checked_add(src.len()) else {
      return false;
    };
    self.bytes.extend_from_slice(src);
    self.hasher.update(src);
    self.hashed_to = next;
    true
  }

  /// Finalizes the assembled window into [`Hashed<Vec<u8>>`] once every byte `0..len` has been
  /// written and hashed in order; returns `None` if any gap remains.
  pub fn finish(self) -> Option<Hashed<Vec<u8>>> {
    if !self.pending.is_empty() || self.hashed_to != self.bytes.len() {
      return None;
    }
    let identity = ContentId(*self.hasher.finalize().as_bytes());
    Some(Hashed {
      bytes: self.bytes,
      identity,
    })
  }
}

/// Format: two child chaining values combined per parent compression in BLAKE3's binary tree.
const BLAKE3_PAIR: usize = 2;

/// Whether `window` is a valid fixed subtree size for BLAKE3 `hazmat` parallel tree hashing:
/// a power-of-two multiple of [`blake3::CHUNK_LEN`] so every window boundary aligns to a
/// complete BLAKE3 subtree (`blake3::hazmat::max_subtree_len`).
pub fn is_blake3_subtree_window(window: usize) -> bool {
  window >= blake3::CHUNK_LEN && window.is_power_of_two()
}

/// Verified hashes for one contiguous window-aligned span of an object, produced inside
/// `slates-vcs` ([`HashedSubtree::of_aligned_span`]).
///
/// All fields are private so callers cannot forge an offset, window identity, or BLAKE3 subtree
/// chaining value, or detach them from the bytes that were hashed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashedSubtree {
  /// Byte offset of this span within the whole object (a multiple of `window`).
  start_offset: u64,
  /// Window size used to split this span.
  window: usize,
  /// The span's bytes (`1..=k*window`), kept owned so bytes and hashes cannot diverge.
  bytes: Vec<u8>,
  /// Per-window standalone plain BLAKE3 identities (`ContentId::of(piece)`).
  window_ids: Vec<ContentId>,
  /// Per-window non-root BLAKE3 subtree chaining values at each window's input offset;
  /// `Some` iff `is_blake3_subtree_window(window)`.
  subtree_cvs: Option<Vec<blake3::hazmat::ChainingValue>>,
}

impl HashedSubtree {
  /// Hashes one contiguous window-aligned span `bytes` beginning at `start_offset` into per-window
  /// identities and (when [`is_blake3_subtree_window`] holds) non-root BLAKE3 subtree chaining
  /// values using safe `blake3::hazmat`. Returns `None` if `bytes` is empty, `window` is zero, or
  /// `start_offset` is not a multiple of `window`.
  pub fn of_aligned_span(start_offset: u64, bytes: Vec<u8>, window: usize) -> Option<Self> {
    let window = NonZeroUsize::new(window)?.get();
    let window_u64 = u64::try_from(window).ok()?;
    if bytes.is_empty() || start_offset.checked_rem(window_u64) != Some(0) {
      return None;
    }
    let count = bytes.len().div_ceil(window);
    let use_hazmat = is_blake3_subtree_window(window);
    let mut window_ids = Vec::with_capacity(count);
    let mut subtree_cvs = use_hazmat.then(|| Vec::with_capacity(count));
    for (index, piece) in bytes.chunks(window).enumerate() {
      let offset = start_offset.checked_add(u64::try_from(index).ok()?.checked_mul(window_u64)?)?;
      let (window_id, cv) = hash_window_piece(offset, piece, use_hazmat);
      window_ids.push(window_id);
      if let (Some(cvs), Some(cv)) = (subtree_cvs.as_mut(), cv) {
        cvs.push(cv);
      }
    }
    Some(Self {
      start_offset,
      window,
      bytes,
      window_ids,
      subtree_cvs,
    })
  }
}

/// Computes a window piece's standalone plain BLAKE3 identity and, when `use_hazmat` holds, its
/// non-root BLAKE3 subtree chaining value at `offset`. At `offset == 0`, both derive from one pass.
fn hash_window_piece(
  offset: u64,
  piece: &[u8],
  use_hazmat: bool,
) -> (ContentId, Option<blake3::hazmat::ChainingValue>) {
  use blake3::hazmat::HasherExt as _;
  if !use_hazmat {
    return (ContentId::of(piece), None);
  }
  if offset == 0 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(piece);
    return (
      ContentId(*hasher.finalize().as_bytes()),
      Some(hasher.finalize_non_root()),
    );
  }
  let window_id = ContentId::of(piece);
  let mut hasher = blake3::Hasher::new();
  hasher.set_input_offset(offset);
  hasher.update(piece);
  (window_id, Some(hasher.finalize_non_root()))
}

/// Merges two or more contiguous power-of-two-aligned BLAKE3 subtree chaining values into the
/// exact root [`ContentId`] matching [`blake3::hash`] (§2.1 of the BLAKE3 specification).
fn merge_blake3_cvs(mut cvs: Vec<blake3::hazmat::ChainingValue>) -> Option<ContentId> {
  if cvs.len() < BLAKE3_PAIR {
    return None;
  }
  while cvs.len() > BLAKE3_PAIR {
    let (pairs, remainder) = cvs.as_chunks::<BLAKE3_PAIR>();
    let mut next = Vec::with_capacity(pairs.len().saturating_add(remainder.len()));
    for [left, right] in pairs {
      next.push(blake3::hazmat::merge_subtrees_non_root(
        left,
        right,
        blake3::hazmat::Mode::Hash,
      ));
    }
    if let Some(&tail) = remainder.first() {
      next.push(tail);
    }
    cvs = next;
  }
  let [left, right] = cvs.as_slice() else {
    return None;
  };
  let root = blake3::hazmat::merge_subtrees_root(left, right, blake3::hazmat::Mode::Hash);
  Some(ContentId(*root.as_bytes()))
}

/// How [`HashedWindows`] owns its object bytes: one contiguous buffer (e.g. read from a local
/// [`ContentStore`]) or contiguous window-aligned spans from parallel multi-shard hashing.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WindowBacking {
  Contiguous(Vec<u8>),
  Spans(Vec<Vec<u8>>),
}

/// An object's bytes paired with both its plain BLAKE3 whole-object [`ContentId`] and every
/// window's standalone plain BLAKE3 [`ContentId`] at `window` bytes, verified inside `slates-vcs`.
///
/// Constructible only by [`ContentStore::object_hashed_windows`] or
/// [`HashedWindows::from_subtrees`]; all fields are private so no caller can forge bytes,
/// whole-object identity, or window identities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashedWindows {
  backing: WindowBacking,
  len: usize,
  identity: ContentId,
  window: usize,
  window_ids: Vec<ContentId>,
}

impl HashedWindows {
  /// Joins contiguous verified [`HashedSubtree`] spans covering `0..total_len` into a
  /// [`HashedWindows`], merging BLAKE3 subtree chaining values into the whole-object [`ContentId`]
  /// without re-hashing the object bytes. Returns `None` if spans are empty, non-contiguous,
  /// misaligned, or built for another window size.
  pub fn from_subtrees(parts: Vec<HashedSubtree>, window: usize) -> Option<Self> {
    let window = NonZeroUsize::new(window)?.get();
    if parts.is_empty() {
      return None;
    }
    let last_index = parts.len().checked_sub(1)?;
    let (spans, len, window_ids, cvs) = validate_and_collect_subtrees(parts, window, last_index)?;
    let identity = resolve_subtree_identity(&spans, &window_ids, cvs)?;
    Some(Self {
      backing: WindowBacking::Spans(spans),
      len,
      identity,
      window,
      window_ids,
    })
  }

  /// The plain BLAKE3 identity of the whole object.
  pub fn identity(&self) -> ContentId {
    self.identity
  }

  /// The window size at which per-window identities were computed.
  pub fn window(&self) -> usize {
    self.window
  }

  /// Total byte length of the object.
  pub fn len(&self) -> usize {
    self.len
  }

  /// Whether the object is empty.
  pub fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// Unwraps the object's contiguous bytes, flattening spans only when multiple spans exist.
  pub fn into_bytes(self) -> Vec<u8> {
    match self.backing {
      WindowBacking::Contiguous(bytes) => bytes,
      WindowBacking::Spans(mut spans) => {
        if spans.len() == 1
          && let Some(only) = spans.pop()
        {
          return only;
        }
        let mut out = Vec::with_capacity(self.len);
        for span in spans {
          out.extend_from_slice(&span);
        }
        out
      }
    }
  }

  /// Converts into [`Hashed<Vec<u8>>`] without re-hashing the object bytes.
  pub fn into_hashed(self) -> Hashed<Vec<u8>> {
    let identity = self.identity;
    Hashed {
      bytes: self.into_bytes(),
      identity,
    }
  }

  /// Borrows every `(window_slice, window_id)` pair in object order.
  fn window_nodes(&self) -> Option<Vec<Node<'_>>> {
    let mut nodes = Vec::with_capacity(self.window_ids.len());
    match &self.backing {
      WindowBacking::Contiguous(bytes) if bytes.is_empty() => {
        let &identity = self.window_ids.first()?;
        nodes.push(Node {
          identity,
          bytes: NodeBytes::Window(bytes.as_slice()),
        });
      }
      WindowBacking::Contiguous(bytes) => {
        let mut chunks = bytes.chunks(self.window);
        for &identity in &self.window_ids {
          let piece = chunks.next()?;
          nodes.push(Node {
            identity,
            bytes: NodeBytes::Window(piece),
          });
        }
        if chunks.next().is_some() {
          return None;
        }
      }
      WindowBacking::Spans(spans) => {
        let mut chunks = spans.iter().flat_map(|span| span.chunks(self.window));
        for &identity in &self.window_ids {
          let piece = chunks.next()?;
          nodes.push(Node {
            identity,
            bytes: NodeBytes::Window(piece),
          });
        }
        if chunks.next().is_some() {
          return None;
        }
      }
    }
    Some(nodes)
  }

  /// Borrows the object's bytes as one slice if already contiguous.
  fn as_contiguous(&self) -> Option<&[u8]> {
    match &self.backing {
      WindowBacking::Contiguous(bytes) => Some(bytes.as_slice()),
      WindowBacking::Spans(spans) if spans.len() == 1 => spans.first().map(Vec::as_slice),
      WindowBacking::Spans(_) => None,
    }
  }
}

/// Validates contiguity, alignment, and window consistency of `parts`, collecting their spans,
/// total length, window identities, and (when all spans carried them) BLAKE3 chaining values.
type CollectedSubtrees = (
  Vec<Vec<u8>>,
  usize,
  Vec<ContentId>,
  Option<Vec<blake3::hazmat::ChainingValue>>,
);

fn validate_and_collect_subtrees(
  parts: Vec<HashedSubtree>,
  window: usize,
  last_index: usize,
) -> Option<CollectedSubtrees> {
  let mut expected_offset = 0u64;
  let mut total_len = 0usize;
  let mut spans = Vec::with_capacity(parts.len());
  let mut window_ids = Vec::new();
  let mut all_cvs = Some(Vec::new());
  for (index, part) in parts.into_iter().enumerate() {
    if part.window != window
      || part.start_offset != expected_offset
      || part.bytes.is_empty()
      || (index < last_index && part.bytes.len().checked_rem(window) != Some(0))
      || part.window_ids.len() != part.bytes.len().div_ceil(window)
    {
      return None;
    }
    let span_len = part.bytes.len();
    expected_offset = expected_offset.checked_add(u64::try_from(span_len).ok()?)?;
    total_len = total_len.checked_add(span_len)?;
    window_ids.extend(part.window_ids);
    match (all_cvs.as_mut(), part.subtree_cvs) {
      (Some(cvs), Some(part_cvs)) => cvs.extend(part_cvs),
      _ => all_cvs = None,
    }
    spans.push(part.bytes);
  }
  Some((spans, total_len, window_ids, all_cvs))
}

/// Resolves the whole-object plain BLAKE3 identity from `window_ids` and optional `hazmat` CVs,
/// falling back to streaming `spans` only for non-power-of-two test windows.
fn resolve_subtree_identity(
  spans: &[Vec<u8>],
  window_ids: &[ContentId],
  cvs: Option<Vec<blake3::hazmat::ChainingValue>>,
) -> Option<ContentId> {
  if window_ids.len() == 1 {
    return window_ids.first().copied();
  }
  if let Some(cvs) = cvs {
    return merge_blake3_cvs(cvs);
  }
  let mut hasher = blake3::Hasher::new();
  for span in spans {
    hasher.update(span);
  }
  Some(ContentId(*hasher.finalize().as_bytes()))
}

std::thread_local! {
  /// Per-thread monotonic counter paired with `std::thread::current().id()` to stamp each
  /// [`ParallelWindowHasher`] uniquely across the process without global atomics (R2).
  static NEXT_HASHER_STAMP: core::cell::Cell<u64> = const { core::cell::Cell::new(1) };
}

/// Process-unique unforgeable stamp binding a [`WindowWork`] / [`WindowDigest`] pair to the exact
/// [`ParallelWindowHasher`] instance that created it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HasherStamp {
  thread: std::thread::ThreadId,
  sequence: u64,
}

impl HasherStamp {
  fn next() -> Option<Self> {
    let sequence = NEXT_HASHER_STAMP.with(|cell| {
      let current = cell.get();
      let next = current.checked_add(1)?;
      cell.set(next);
      Some(current)
    })?;
    Some(Self {
      thread: std::thread::current().id(),
      sequence,
    })
  }
}

/// One single-window slice handed out by [`ParallelWindowHasher::next_batch`] for off-shard
/// parallel BLAKE3 hashing; [`WindowWork::hash`] drops `bytes` immediately on completion so peak
/// memory stays bounded to one wave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowWork {
  stamp: HasherStamp,
  window_index: usize,
  start_offset: u64,
  window: usize,
  bytes: Vec<u8>,
}

impl WindowWork {
  /// Byte length of this single window (`1..=window`).
  pub fn len(&self) -> usize {
    self.bytes.len()
  }

  /// Whether this window is empty (always false for valid work items).
  pub fn is_empty(&self) -> bool {
    self.bytes.is_empty()
  }

  /// Computes this window's standalone identity and optional non-root BLAKE3 chaining value,
  /// dropping the owned window slice immediately.
  pub fn hash(self) -> WindowDigest {
    let use_hazmat = is_blake3_subtree_window(self.window);
    let (window_id, subtree_cv) = hash_window_piece(self.start_offset, &self.bytes, use_hazmat);
    WindowDigest {
      stamp: self.stamp,
      window_index: self.window_index,
      len: self.bytes.len(),
      window: self.window,
      window_id,
      subtree_cv,
    }
  }
}

/// Verified per-window hash produced by [`WindowWork::hash`]. All fields are private so digests
/// cannot be forged or mixed across [`ParallelWindowHasher`] instances.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowDigest {
  stamp: HasherStamp,
  window_index: usize,
  len: usize,
  window: usize,
  window_id: ContentId,
  subtree_cv: Option<blake3::hazmat::ChainingValue>,
}

/// Wave-paced parallel window hasher that owns contiguous `bytes` immutably inside `slates-vcs`:
/// callers dispatch bounded waves of single-window [`WindowWork`] items across shards (or step
/// in place with zero copies via [`ParallelWindowHasher::hash_next_in_place`]) and obtain a
/// contiguous [`HashedWindows`] whose [`HashedWindows::into_bytes`] returns the original buffer
/// without reallocation.
#[derive(Debug)]
pub struct ParallelWindowHasher {
  stamp: HasherStamp,
  bytes: Vec<u8>,
  window: usize,
  window_count: usize,
  dispatched: usize,
  window_ids: Vec<ContentId>,
  subtree_cvs: Option<Vec<blake3::hazmat::ChainingValue>>,
}

impl ParallelWindowHasher {
  /// Begins wave-paced window hashing of non-empty `bytes` at `window` bytes per window.
  /// Returns `Err(bytes)` preserving the original buffer if `bytes` is empty, `window` is zero,
  /// or `HasherStamp::next()` is exhausted.
  pub fn new(bytes: Vec<u8>, window: usize) -> Result<Self, Vec<u8>> {
    let Some(window) = NonZeroUsize::new(window).map(NonZeroUsize::get) else {
      return Err(bytes);
    };
    if bytes.is_empty() {
      return Err(bytes);
    }
    let Some(stamp) = HasherStamp::next() else {
      return Err(bytes);
    };
    let window_count = bytes.len().div_ceil(window);
    let use_hazmat = is_blake3_subtree_window(window);
    Ok(Self {
      stamp,
      bytes,
      window,
      window_count,
      dispatched: 0,
      window_ids: Vec::with_capacity(window_count),
      subtree_cvs: use_hazmat.then(|| Vec::with_capacity(window_count)),
    })
  }

  /// Total number of windows in the owned payload.
  pub fn window_count(&self) -> usize {
    self.window_count
  }

  /// Windows not yet committed.
  pub fn remaining_windows(&self) -> usize {
    self.window_count.saturating_sub(self.window_ids.len())
  }

  /// Copies at most `max_windows` next windows into owned single-window [`WindowWork`] items.
  /// Returns `None` if a previous batch is still uncommitted or `max_windows == 0`.
  pub fn next_batch(&mut self, max_windows: usize) -> Option<Vec<WindowWork>> {
    if max_windows == 0 || self.dispatched != self.window_ids.len() {
      return None;
    }
    let take = max_windows.min(self.window_count.saturating_sub(self.dispatched));
    let mut batch = Vec::with_capacity(take);
    for offset_idx in 0..take {
      let window_index = self.dispatched.checked_add(offset_idx)?;
      let (start_offset, slice) = self.window_slice(window_index)?;
      batch.push(WindowWork {
        stamp: self.stamp,
        window_index,
        start_offset,
        window: self.window,
        bytes: slice.to_vec(),
      });
    }
    self.dispatched = self.dispatched.checked_add(take)?;
    Some(batch)
  }

  /// Validates and commits the exact [`WindowDigest`] batch returned for the in-flight wave.
  /// Leaves state unchanged and returns `None` on any stamp, order, length, or count mismatch.
  pub fn commit_batch(&mut self, digests: Vec<WindowDigest>) -> Option<()> {
    let expected = self.dispatched.checked_sub(self.window_ids.len())?;
    if digests.len() != expected {
      return None;
    }
    let base = self.window_ids.len();
    for (offset_idx, digest) in digests.iter().enumerate() {
      let expected_index = base.checked_add(offset_idx)?;
      let (_, slice) = self.window_slice(expected_index)?;
      if !self.digest_matches(digest, expected_index, slice.len()) {
        return None;
      }
    }
    for digest in digests {
      self.window_ids.push(digest.window_id);
      if let (Some(cvs), Some(cv)) = (self.subtree_cvs.as_mut(), digest.subtree_cv) {
        cvs.push(cv);
      }
    }
    Some(())
  }

  /// Hashes the next window directly from `self.bytes` in place with zero copying, advancing by
  /// one window. Returns `Some(true)` if a window was hashed, `Some(false)` when complete, or
  /// `None` if an uncommitted wave is still in flight.
  pub fn hash_next_in_place(&mut self) -> Option<bool> {
    if self.dispatched != self.window_ids.len() {
      return None;
    }
    if self.dispatched >= self.window_count {
      return Some(false);
    }
    let (start_offset, slice) = self.window_slice(self.dispatched)?;
    let use_hazmat = self.subtree_cvs.is_some();
    let (window_id, cv) = hash_window_piece(start_offset, slice, use_hazmat);
    self.window_ids.push(window_id);
    if let (Some(cvs), Some(cv)) = (self.subtree_cvs.as_mut(), cv) {
      cvs.push(cv);
    }
    self.dispatched = self.dispatched.checked_add(1)?;
    Some(true)
  }

  /// Finalizes all committed windows into a contiguous [`HashedWindows`], merging BLAKE3 subtree
  /// chaining values without re-hashing the bytes. Returns `Err(bytes)` preserving the original
  /// buffer if any window is missing or subtree merging fails.
  pub fn finish(self) -> Result<HashedWindows, Vec<u8>> {
    if self.window_ids.len() != self.window_count || self.dispatched != self.window_count {
      return Err(self.bytes);
    }
    let identity = if self.window_ids.len() == 1 {
      let Some(id) = self.window_ids.first().copied() else {
        return Err(self.bytes);
      };
      id
    } else if let Some(cvs) = self.subtree_cvs {
      let Some(id) = merge_blake3_cvs(cvs) else {
        return Err(self.bytes);
      };
      id
    } else {
      ContentId::of(&self.bytes)
    };
    let len = self.bytes.len();
    Ok(HashedWindows {
      backing: WindowBacking::Contiguous(self.bytes),
      len,
      identity,
      window: self.window,
      window_ids: self.window_ids,
    })
  }

  fn window_slice(&self, index: usize) -> Option<(u64, &[u8])> {
    let start = index.checked_mul(self.window)?;
    let end = start.saturating_add(self.window).min(self.bytes.len());
    let slice = self.bytes.get(start..end)?;
    if slice.is_empty() {
      return None;
    }
    let start_offset = u64::try_from(start).ok()?;
    Some((start_offset, slice))
  }

  fn digest_matches(
    &self,
    digest: &WindowDigest,
    expected_index: usize,
    expected_len: usize,
  ) -> bool {
    digest.stamp == self.stamp
      && digest.window == self.window
      && digest.window_index == expected_index
      && digest.len == expected_len
      && digest.subtree_cv.is_some() == self.subtree_cvs.is_some()
  }
}

/// A window waiting for its hash ([`JoinedHash`]).
#[derive(Debug)]
struct Waiting {
  /// Its bytes, read here until the store keeps them.
  bytes: Vec<u8>,
  /// What it charges the store meanwhile: its bytes, and the copy of them handed out where one was.
  charged: u64,
}

/// What a content's bytes are, which decides how its identity is hashed and what freeing it gives back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
  /// A window of an object's raw bytes, or a whole object of at most one window: the plain BLAKE3 of its bytes.
  Window,
  /// The identities of an object's windows, or of lists, in order; it holds each.
  List,
  /// An index's table ([`crate::table`]).
  Table,
  /// A derived value's node ([`crate::derived`], A-647): the contents it names, then its type's payload
  /// ([`DerivedNode`]). It holds each content it names, and freeing it gives them back.
  Derived,
}

impl ContentId {
  /// The identity of the window `bytes`: their plain BLAKE3.
  pub fn of(bytes: &[u8]) -> ContentId {
    ContentId(*blake3::hash(bytes).as_bytes())
  }

  /// The identity of a content of `form` whose bytes are `bytes`.
  pub fn named(form: Form, bytes: &[u8]) -> ContentId {
    let context = match form {
      Form::Window => return ContentId::of(bytes),
      Form::List => LIST_CONTEXT,
      Form::Table => TABLE_CONTEXT,
      Form::Derived => DERIVED_CONTEXT,
    };
    let mut hasher = blake3::Hasher::new_derive_key(context);
    hasher.update(bytes);
    ContentId(*hasher.finalize().as_bytes())
  }

  /// The identity whose bytes are `bytes`, or `None` when `bytes` is not an identity's length.
  pub fn from_slice(bytes: &[u8]) -> Option<ContentId> {
    <[u8; IDENTITY_BYTES]>::try_from(bytes).ok().map(ContentId)
  }
}

/// Why the store refused a request. Each leaves the store as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRefused {
  /// Keeping `need` more bytes would pass the budget, which has `room` left.
  OverBudget {
    /// The bytes the request needed.
    need: u64,
    /// The bytes the budget had left.
    room: u64,
  },
  /// The store holds no content of the identity named.
  NotHeld,
  /// A holder count, or a byte count, would pass `u64::MAX`.
  CountExhausted,
  /// A discharge named more bytes than were charged.
  NotCharged,
  /// `len` bytes are longer than one window: an object that long is put through [`ContentStore::put_object`], and no
  /// table is cut that long.
  PastWindow {
    /// The bytes' length.
    len: u64,
    /// The window.
    window: u64,
  },
  /// A window too short for a list of two identities, under which no object longer than a window could be named.
  WindowTooSmall {
    /// The window asked for.
    window: u64,
  },
  /// A derived node may not name `identity`, an index's table: a table's rows are given back by the index that frees
  /// it ([`crate::index`]), which a node's freeing could not do.
  NotNameable {
    /// The table named.
    identity: ContentId,
  },
  /// The storage the windows are kept in ([`WindowStorage`], A-727) refused to keep a window: its room, or the arena
  /// under it.
  Storage,
  /// `need` more bytes asked for in a step whose room its owner could not grow, since it asked inside a lend of the
  /// chunks the windows live in, where the pool they grow from is out of reach ([`ContentStore::set_budget_out_of_reach`]):
  /// refused whatever room is left, so the misuse fails at its first put, never only once the slack runs out.
  OutOfReach {
    /// The bytes the request needed.
    need: u64,
  },
  /// A window or list of the content could not be read ([`WindowMiss`]): let go and not brought back, or a node the
  /// store does not hold. Its reader brings it back where its path can, else refuses (main's ruling of 2026-11-27:
  /// never a short content read as whole).
  Missed(WindowMiss),
}

/// A window kept by a [`WindowStorage`]: the handle the storage names it by, opaque to the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct StoredWindow(pub u64);

/// Where a content store keeps its windows' bytes (A-727: repository bytes leave the partition snapshot). The store
/// keeps every window through it and its own metadata (lists, tables, derived nodes) in its own memory. The daemon's
/// storage keeps each window as a sealed chunk of the shard's repository arena in the anchor's content object, durable
/// there and read by copying it out (decrypted where the shard seals, A-99); [`HeapWindows`] keeps them in the
/// process's memory, for tests and tools.
pub trait WindowStorage: std::fmt::Debug {
  /// Keeps `bytes`, at most one window: the handle to read and release them by.
  ///
  /// # Errors
  /// [`ContentRefused::Storage`] when the storage cannot keep them; nothing is kept.
  fn put(&mut self, bytes: &[u8]) -> Result<StoredWindow, ContentRefused>;
  /// The bytes kept under `window`: borrowed where the storage can lend them, copied out where it cannot.
  fn read(&self, window: StoredWindow) -> Option<Cow<'_, [u8]>>;
  /// [`WindowStorage::read`], given what this storage keeps its windows in when none is lent to it now (A-760: a
  /// recovery's replay reads a work's named text read-only, the shard's chunk store in its place). A storage that keeps
  /// its windows itself reads them as [`WindowStorage::read`] does.
  fn read_in<'a>(
    &'a self,
    window: StoredWindow,
    _kept_in: &'a dyn std::any::Any,
  ) -> Option<Cow<'a, [u8]>> {
    self.read(window)
  }
  /// Copies `into.len()` bytes kept under `window` from `offset` into `into`, nothing else of the window copied (A-760:
  /// a read a slice long costs the slice); `kept_in` as [`WindowStorage::read_in`]. None past the window's bytes.
  fn read_range_in(
    &self,
    window: StoredWindow,
    (offset, into): (usize, &mut [u8]),
    kept_in: &dyn std::any::Any,
  ) -> Option<()> {
    let bytes = self.read_in(window, kept_in)?;
    let from = bytes.get(offset..offset.checked_add(into.len())?)?;
    into.copy_from_slice(from);
    Some(())
  }
  /// Lets the bytes kept under `window` go.
  fn release(&mut self, window: StoredWindow);

  /// Takes in `lent`, when it is what this storage keeps its windows in and none is lent to it now (A-727: the shard's
  /// chunk store, lent for one step), leaving what it held in its place: whether it took it. A storage that keeps its
  /// windows itself takes nothing.
  fn lend_in(&mut self, _lent: &mut dyn std::any::Any) -> bool {
    false
  }

  /// Hands back what [`WindowStorage::lend_in`] took, exchanging it with `lent` again: whether it held one.
  fn hand_back(&mut self, _lent: &mut dyn std::any::Any) -> bool {
    false
  }

  /// Names the window just kept under `window` by its identity (A-727 slice a3): what a storage that outlives the
  /// process keeps beside it, so a store made again after a restart takes it back by identity
  /// ([`WindowStorage::restored`]). A storage that does not outlive the process keeps nothing.
  fn named(&mut self, _window: StoredWindow, _identity: &ContentId) {}

  /// The windows this storage kept from before a restart (A-727 slice a3), each with its identity and length, handed
  /// over once to the store made over it, which holds them for no one until a holder puts them again
  /// ([`ContentStore::release_unheld`] frees the rest).
  fn restored(&mut self) -> Vec<(ContentId, StoredWindow, usize)> {
    Vec::new()
  }

  /// This storage as `Any`, for an owner that reads what its own storage type keeps (A-727 slice a3: the shard image's
  /// table of the windows); none for a storage that offers nothing.
  fn as_any(&self) -> Option<&dyn std::any::Any> {
    None
  }

  /// [`WindowStorage::as_any`], mutably.
  fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
    None
  }
}

/// The windows kept in the process's memory: the storage of a store made with [`ContentStore::new`], for tests and
/// tools; the daemon gives its store the shard's repository arena instead ([`ContentStore::with_storage`]).
#[derive(Debug, Default)]
pub struct HeapWindows {
  /// Each window's bytes, by handle.
  slots: BTreeMap<StoredWindow, Box<[u8]>>,
  /// The next handle.
  next: u64,
}

impl WindowStorage for HeapWindows {
  fn put(&mut self, bytes: &[u8]) -> Result<StoredWindow, ContentRefused> {
    let window = StoredWindow(self.next);
    self.next = self
      .next
      .checked_add(1)
      .ok_or(ContentRefused::CountExhausted)?;
    self.slots.insert(window, Box::from(bytes));
    Ok(window)
  }

  fn read(&self, window: StoredWindow) -> Option<Cow<'_, [u8]>> {
    self.slots.get(&window).map(|bytes| Cow::Borrowed(&**bytes))
  }

  fn release(&mut self, window: StoredWindow) {
    self.slots.remove(&window);
  }
}

/// The lists read at a cut, and where the read stopped short of its range ([`ContentStore::lists_at_cut`]).
pub type CutLists = (Vec<(ContentId, Box<[u8]>)>, Option<u64>);

/// Where a held content's bytes are: in the store's own memory (its lists, tables and derived nodes), or kept by its
/// window storage (its windows).
#[derive(Debug)]
enum Kept {
  /// In the store's memory.
  Here(Box<[u8]>),
  /// Kept by the window storage.
  Stored {
    /// The storage's handle.
    window: StoredWindow,
    /// The window's length.
    len: usize,
  },
  /// Let go (A-724 piece 4, [`ContentStore::let_go`]): a window whose bytes a landed changeset on the node's store
  /// holds, kept here no longer; a read of it finds nothing until [`ContentStore::bring_back`] or a put brings it back.
  Away {
    /// The window's length.
    len: usize,
    /// Its let-go number ([`AwayAt::number`]), the Aways family's coordinate (A-923).
    number: u64,
  },
}

/// What a content store holds ([`ContentStore::census`]): each kind of entry's count and bytes, by where its bytes are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContentCensus {
  /// Windows kept by the window storage (the shard's chunk store, or the heap where it has none).
  pub stored: u64,
  /// Their bytes.
  pub stored_bytes: u64,
  /// Windows let go (A-724 piece 4): kept on the node's store, not here.
  pub away: u64,
  /// Their bytes.
  pub away_bytes: u64,
  /// Windows kept in the store's own memory.
  pub here_windows: u64,
  /// Their bytes.
  pub here_window_bytes: u64,
  /// Lists, in the store's own memory.
  pub lists: u64,
  /// Their bytes.
  pub list_bytes: u64,
  /// Index tables, in the store's own memory.
  pub tables: u64,
  /// Their bytes.
  pub table_bytes: u64,
  /// Derived nodes, in the store's own memory.
  pub derived: u64,
  /// Their bytes.
  pub derived_bytes: u64,
  /// Objects named by their identity.
  pub objects: u64,
  /// The bytes counted against the store's budget.
  pub used: u64,
  /// The bytes structures beside it charged to it.
  pub charged: u64,
  /// Windows an unlanded holder pins against a let-go now ([`ContentStore::pin_unlanded`]): what a git push holds until
  /// its changeset lands, and Mercurial's kept revisions; none once every pinning holder landed or ended.
  pub pinned_unlanded: u64,
}

/// What the store has done, for the tests' non-vacuity checks and the owner's accounting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ContentCounters {
  /// Contents stored new.
  pub stored: u64,
  /// Puts answered by a content already held: bytes not stored again.
  pub deduplicated: u64,
  /// Contents freed with their last holder.
  pub freed: u64,
  /// Lists stored new: objects longer than a window held as their windows.
  pub lists: u64,
  /// Derived nodes stored new ([`ContentStore::put_derived`]).
  pub derived: u64,
  /// Windows let go to the node's store (A-724 piece 4, [`ContentStore::let_go`]).
  pub let_go: u64,
  /// Windows let go and brought back ([`ContentStore::bring_back`], or a put of the same bytes).
  pub brought_back: u64,
  /// Windows a let-go kept because an unlanded holder names them ([`ContentStore::pin_unlanded`]): the rule's
  /// non-vacuity counter.
  pub kept_unlanded: u64,
  /// Windows found let go as their unlanded holder pinned them ([`ContentStore::pin_unlanded`]): its bytes gone before
  /// it landed, the very fault the pin exists against, so a named bug signal and never a later unknown base.
  pub pinned_away: u64,
  /// Objects kept through a pre-computed [`Hashed`] or [`HashedWindows`] identity without whole-object
  /// BLAKE3 re-hashing (`put_object_hashed`, `put_object_whole_hashed`, `put_object_hashed_windows`).
  pub prehashed_object_puts: u64,
  /// Full aligned windows kept directly in [`ContentStore::put_window`] without copying through
  /// `writing.pending`.
  pub direct_window_writes: u64,
  /// Windows of an object put a window at a time kept under a hash computed elsewhere
  /// ([`ContentStore::keep_prehashed`]), none of their bytes hashed by the store.
  pub prehashed_windows: u64,
  /// Index tables put under the identity they were built with ([`ContentStore::put_prehashed_table`]), none of their
  /// bytes hashed by the store.
  pub prehashed_tables: u64,
  /// Multi-holder updates applied in a single lookup through [`ContentStore::hold_n`] (`count > 1`).
  pub batched_holds: u64,
  /// Let-go windows brought back via [`ContentStore::bring_back_hashed`] with a streaming
  /// pre-verified [`Hashed`] digest.
  pub hashed_bring_backs: u64,
}

/// What a put did: the content's identity, and whether its bytes were stored new or were held already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stored {
  /// The identity.
  pub identity: ContentId,
  /// Whether the bytes were stored new.
  pub fresh: bool,
}

/// One content: its bytes, its form and its holders.
#[derive(Debug)]
struct Held {
  kept: Kept,
  form: Form,
  holders: u64,
  /// Whether a landed changeset on the node's store holds its bytes ([`ContentStore::mark_landed`]): only such a
  /// window may be let go.
  landed: bool,
  /// How many objects that no landed changeset holds yet name it ([`ContentStore::pin_unlanded`]): while any does, no
  /// let-go takes it, whatever its holders.
  unlanded: u32,
  /// The store's read count at its last read ([`ContentStore::last_read`]): the coldest is let go first.
  last_read: core::cell::Cell<u64>,
}

impl Held {
  /// The bytes kept in the store's own memory: a list's, a table's or a derived node's; none for a window.
  fn here(&self) -> Option<&[u8]> {
    match &self.kept {
      Kept::Here(bytes) => Some(bytes),
      Kept::Stored { .. } | Kept::Away { .. } => None,
    }
  }

  /// Its length in bytes.
  fn len(&self) -> usize {
    match &self.kept {
      Kept::Here(bytes) => bytes.len(),
      Kept::Stored { len, .. } | Kept::Away { len, .. } => *len,
    }
  }
}

/// An object being put a window at a time ([`ContentStore::begin_object`]): the bytes short of a window, and the
/// identities of the windows (later, of the lists) kept so far, each holding one count.
#[derive(Debug, Default)]
pub struct Writing {
  /// The bytes of the window being filled.
  pending: Vec<u8>,
  /// The BLAKE3 of the object's bytes so far: its identity once finished. Unused where `joined` makes it.
  hasher: blake3::Hasher,
  /// The identities kept so far, in order.
  windows: Vec<ContentId>,
  /// Where its windows are hashed elsewhere ([`ContentStore::begin_object_prehashed`]): what they wait in, and what the
  /// object's identity is joined from.
  joined: Option<JoinedHash>,
}

/// An object's windows handed out to be hashed, and the whole object's hash as their chaining values make it
/// ([`ContentStore::put_window_prehashed`]).
#[derive(Debug)]
struct JoinedHash {
  /// Ties a window handed out to the object it is of.
  stamp: HasherStamp,
  /// Each kept window's chaining value at its place in the object, in order.
  subtree_cvs: Vec<blake3::hazmat::ChainingValue>,
  /// The windows handed out and not yet kept, in order.
  waiting: VecDeque<Waiting>,
  /// Buffers of windows since kept, for the windows to come: at most as many as waited at once.
  spare: Vec<Vec<u8>>,
  /// Whether the object's last window, shorter than the others, was handed out: no byte may follow it.
  ended: bool,
}

impl Writing {
  /// The windows kept so far.
  pub fn windows_kept(&self) -> usize {
    self.windows.len()
  }

  /// The identities of the windows kept so far, in order: what a writer whose object no store holds yet pins against a
  /// let-go as each is kept ([`ContentStore::pin_unlanded`]; a git push's pack, B10 of the landed let-go's lift).
  pub fn kept_windows(&self) -> &[ContentId] {
    &self.windows
  }

  /// The bytes of the window being filled: at most a window, what the writer itself holds.
  pub fn pending_len(&self) -> usize {
    self.pending.len()
  }

  /// Whether the object's first window is the one being filled.
  fn is_first_window(&self) -> bool {
    self.windows.is_empty() && self.waiting_windows() == 0
  }

  /// The windows handed out to be hashed and not yet kept ([`ContentStore::put_window_prehashed`]).
  pub fn waiting_windows(&self) -> usize {
    self
      .joined
      .as_ref()
      .map_or(0, |joined| joined.waiting.len())
  }

  /// The bytes of the window `after` windows past those kept: one waiting for its hash, then the one being filled.
  fn unkept(&self, after: usize) -> Option<&[u8]> {
    let waiting = self.waiting_windows();
    if after == waiting {
      return Some(&self.pending);
    }
    let joined = self.joined.as_ref()?;
    joined
      .waiting
      .get(after)
      .map(|waiting| waiting.bytes.as_slice())
  }

  /// The buffer the object's windows were filled in, taken out, emptied: what a writer that puts object after object
  /// hands the next one ([`ContentStore::begin_object_reusing`]). Taken from a writer not yet finished, its pending
  /// bytes go with it, so it is taken once the object is finished or before it is abandoned.
  pub fn take_buffer(&mut self) -> Vec<u8> {
    let mut buffer = std::mem::take(&mut self.pending);
    buffer.clear();
    buffer
  }
}

/// A paged family of the content store's, as a shard image's cut freezes it (A-870 piece 2, F2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutFamily {
  /// The lists, by identity.
  Lists,
  /// The names, by the object's identity.
  Names,
  /// The windows let go, by identity.
  Aways,
}

/// A window let go, as the shard image's Aways family pages it (A-923; goal 93, main's churn ruling (b) of 2026-11-25):
/// its let-go number, then its identity. Each let-go takes the store's next number, never reused, so a push's let-gos
/// lie together at the family's tail: keyed by identity, a hash, they lay one a page, and every publication re-read and
/// re-encoded each page a let-go or a bring-back touched (at 57k, about 4.3 GB of a push's 26.55 GB of system
/// allocations). The image carries the number, so a restart keeps each away where its page has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AwayAt {
  /// The let-go number: the Aways family's coordinate.
  pub number: u64,
  /// The window's identity.
  pub identity: ContentId,
}

/// Format: an away's bytes in the shard image's Aways family (A-923): its identity, then its length and its let-go
/// number, each a `u64`.
pub const AWAY_BYTES: usize = IDENTITY_BYTES + 2 * size_of::<u64>();

/// The content store's pre-images of an image cut, a family each ([`crate::preimage`]).
#[derive(Debug, Default)]
struct CutPreimages {
  /// The lists' bytes at the cut.
  lists: Preimages<ContentId, Box<[u8]>>,
  /// The names' roots at the cut.
  names: Preimages<ContentId, ContentId>,
  /// The windows let go at the cut, by length.
  aways: Preimages<AwayAt, u64>,
}

/// The content store (module docs).
#[derive(Debug)]
pub struct ContentStore {
  entries: EntryMap,
  /// The identity rule (main's ruling, 2026-11-20; R8): each object longer than a window by its identity, the BLAKE3 of
  /// its bytes, to the root of the tree this store cut it into, a node-local detail; and back.
  objects: HashMap<ContentId, ContentId, ContentIdBuildHasher>,
  /// [`ContentStore::objects`] inverted: a root to the identity of the object it roots.
  rooted: HashMap<ContentId, ContentId, ContentIdBuildHasher>,
  /// Ordered index of `Form::List` entries for O(log L + page) deterministic `lists_in` / `lists`.
  lists: BTreeSet<ContentId>,
  /// Ordered index of multi-window object identities (`objects` keys) for `names_in` / `names`.
  names: BTreeSet<ContentId>,
  /// The lists kept or freed since its owner last took the changes (A-727 slice a3b: the shard image carries them).
  lists_changed: BTreeSet<ContentId>,
  /// The objects named or unnamed since its owner last took the changes (A-727 slice a3b).
  names_changed: BTreeSet<ContentId>,
  /// The let-go numbers of the windows let go, brought back or freed away since its owner last took the changes (A-767
  /// C1 step 2b; A-923): the shard image carries every window let go, so a restart keeps it as let go, never as absent,
  /// and the pages these numbers lie in are those it re-encodes.
  away_changed: BTreeSet<u64>,
  /// The windows let go, by let-go number (A-923): the Aways family in its coordinates' order.
  aways_by_number: BTreeMap<u64, ContentId>,
  /// The next let-go number (A-923): one past every number taken, restored ones included.
  next_away: u64,
  /// The image cut's pre-images of the lists, names and windows let go (A-870 piece 2, F2; [`crate::preimage`]): each
  /// entry's value at the cut, kept before it changes in a page the cut has not yet encoded.
  cut: CutPreimages,
  /// Where the windows' bytes are kept (A-727).
  storage: Box<dyn WindowStorage>,
  /// The longest content the store holds: the content plane's window.
  window: NonZeroUsize,
  /// The identities one list names at most: the window over an identity's bytes, at least two.
  fanout: NonZeroUsize,
  budget: u64,
  /// Whether the budget is one its owner could not grow for the step ([`ContentStore::set_budget_out_of_reach`]): every
  /// put that needs a byte is refused [`ContentRefused::OutOfReach`] until the next [`ContentStore::set_budget`].
  out_of_reach: bool,
  /// The bytes of every content held.
  content_bytes: u64,
  /// The bytes structures beside the store charged to it.
  charged_bytes: u64,
  counters: ContentCounters,
  /// The miss-ratio curve of the repository a step is lent to, while it is (A-724 piece 2d; `crate::mrc`): each read
  /// noted in it ([`ContentStore::observe`]). A cell, since reads borrow the store shared; one shard's thread holds it.
  observing: core::cell::RefCell<Option<crate::mrc::Curve>>,
  /// Reads noted so far: the clock a content's last read is stamped by (A-724 piece 4).
  reads: core::cell::Cell<u64>,
}

/// Why a window was not let go ([`ContentStore::let_go`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LetGoRefused {
  /// The store holds no content of that identity.
  NotHeld,
  /// It is no window (a list, a table or a derived node: the store's own metadata, kept in memory).
  NotAWindow,
  /// No landed changeset holds its bytes yet ([`ContentStore::mark_landed`]): letting it go would lose it.
  NotLanded,
  /// More than one holder keeps it: content another repository holds is never let go for one past its grant.
  Shared,
  /// Already let go.
  Away,
  /// A holder of it cannot bring it back by its own read path ([`ContentStore::let_go_landed`]): it stays.
  Pinned {
    /// The holder that pins it.
    by: &'static str,
  },
  /// It holds no bytes (the empty window: an empty file's, or a Mercurial manifest kept as an empty delta): letting it go
  /// would free nothing, and a shard image carries no window let go of no length ([`ContentStore::restore_away`]), so
  /// one let go would be lost at a restart while a row still names it. It stays held.
  Empty,
  /// An object no landed changeset holds yet names it ([`ContentStore::pin_unlanded`]): letting it go would lose bytes
  /// that object still needs and no node's store keeps for it. It stays held.
  Unlanded,
}

/// A byte count as the store keeps it.
fn width(len: usize) -> Result<u64, ContentRefused> {
  u64::try_from(len).map_err(|_| ContentRefused::CountExhausted)
}

/// One node of an object's tree as planned: its identity, and its bytes, a window of the object's or a list's own.
#[derive(Debug)]
struct Node<'b> {
  identity: ContentId,
  bytes: NodeBytes<'b>,
}

/// A planned node's bytes.
#[derive(Debug)]
enum NodeBytes<'b> {
  /// A window of the object's bytes.
  Window(&'b [u8]),
  /// A list: the identities of the nodes a level below, `first..first + count` of that level.
  List { bytes: Vec<u8>, first: usize },
}

impl Node<'_> {
  fn bytes(&self) -> &[u8] {
    match &self.bytes {
      NodeBytes::Window(bytes) => bytes,
      NodeBytes::List { bytes, .. } => bytes,
    }
  }

  fn form(&self) -> Form {
    match self.bytes {
      NodeBytes::Window(_) => Form::Window,
      NodeBytes::List { .. } => Form::List,
    }
  }
}

/// An object's tree as planned (module docs): its levels from the windows up to the root alone.
#[derive(Debug)]
struct Tree<'b> {
  levels: Vec<Vec<Node<'b>>>,
}

impl<'b> Tree<'b> {
  /// The tree of `bytes` cut into `window`-byte windows and lists of at most `fanout` identities.
  fn plan(bytes: &'b [u8], window: NonZeroUsize, fanout: NonZeroUsize) -> Tree<'b> {
    let mut windows: Vec<Node<'b>> = bytes
      .chunks(window.get())
      .map(|piece| Node {
        identity: ContentId::of(piece),
        bytes: NodeBytes::Window(piece),
      })
      .collect();
    if windows.is_empty() {
      windows.push(Node {
        identity: ContentId::of(bytes),
        bytes: NodeBytes::Window(bytes),
      });
    }
    Tree::from_windows(windows, fanout)
  }

  /// The tree of `hashed`'s pre-hashed windows and lists of at most `fanout` identities, skipping
  /// all per-window BLAKE3 hashing.
  fn plan_prehashed(hashed: &'b HashedWindows, fanout: NonZeroUsize) -> Option<Tree<'b>> {
    let windows = hashed.window_nodes()?;
    if windows.is_empty() {
      return None;
    }
    Some(Tree::from_windows(windows, fanout))
  }

  /// Builds list levels above `windows`, `fanout` identities per list, up to one root node.
  fn from_windows(windows: Vec<Node<'b>>, fanout: NonZeroUsize) -> Tree<'b> {
    let mut levels = vec![windows];
    while let Some(below) = levels.last().filter(|below| below.len() > 1) {
      let above = Tree::lists_over(below, fanout);
      // A list names at least two identities, so each level is shorter than the one below it; the check keeps the
      // walk finite whatever a caller's window were.
      if above.len() >= below.len() {
        break;
      }
      levels.push(above);
    }
    Tree { levels }
  }

  /// The lists naming `below`, `fanout` identities a list at most.
  fn lists_over(below: &[Node<'_>], fanout: NonZeroUsize) -> Vec<Node<'b>> {
    below
      .chunks(fanout.get())
      .enumerate()
      .map(|(at, group)| {
        let mut bytes = Vec::with_capacity(group.len().saturating_mul(IDENTITY_BYTES));
        for node in group {
          bytes.extend_from_slice(&node.identity.0);
        }
        Node {
          identity: ContentId::named(Form::List, &bytes),
          bytes: NodeBytes::List {
            bytes,
            first: at.saturating_mul(fanout.get()),
          },
        }
      })
      .collect()
  }

  /// The root: the top level's one node.
  fn root(&self) -> Option<&Node<'b>> {
    self.levels.last().and_then(|top| top.first())
  }

  /// The nodes a list at `level` names: `(level - 1, position)` for each identity, in order.
  fn children(level: usize, node: &Node<'_>) -> impl Iterator<Item = (usize, usize)> + use<> {
    let below = level.checked_sub(1);
    let span = match (&node.bytes, below) {
      (NodeBytes::List { bytes, first }, Some(_)) => {
        let count = bytes.len().checked_div(IDENTITY_BYTES).unwrap_or(0);
        *first..first.saturating_add(count)
      }
      _ => 0..0,
    };
    span.map(move |position| (below.unwrap_or(0), position))
  }
}

/// The storage handle of a held window, none for content in the store's memory.
fn held_window(held: &Held) -> Option<StoredWindow> {
  match held.kept {
    Kept::Stored { window, .. } => Some(window),
    Kept::Here(_) | Kept::Away { .. } => None,
  }
}

/// What giving back a content's last count frees: its bytes and its form, or nothing while other holders remain.
/// What one count given back freed, if it was the last: the content's form, and its bytes where someone reads them (a
/// list's and a derived node's, what the cascade frees next; a table's, whose rows its holder gives back); a window's
/// bytes are no one's once it is freed, so none.
type Released = Option<(Option<Box<[u8]>>, Form)>;

/// What [`ContentStore::release`] did (goal 93, P7 finding (2): it read every freed window back out of its storage and
/// copied it for an answer no caller used).
#[derive(Debug, PartialEq, Eq)]
pub enum Freed {
  /// A holder is left: nothing was freed.
  Held,
  /// The content is freed with everything it named; its bytes are no one's.
  Gone,
  /// A table is freed: its bytes, whose rows its holder gives back (`crate::index`).
  Table(Box<[u8]>),
}

impl ContentStore {
  /// An empty store whose budget is `budget` bytes and whose window, the longest content it holds, is `window` bytes:
  /// the content plane's chunk the owner derived (module docs). Refused when the window cannot hold a list of two
  /// identities.
  pub fn new(budget: u64, window: usize) -> Result<ContentStore, ContentRefused> {
    let too_small = || ContentRefused::WindowTooSmall {
      window: u64::try_from(window).unwrap_or(u64::MAX),
    };
    let fanout = window
      .checked_div(IDENTITY_BYTES)
      .filter(|fanout| *fanout >= 2)
      .and_then(NonZeroUsize::new)
      .ok_or_else(too_small)?;
    let window = NonZeroUsize::new(window).ok_or_else(too_small)?;
    Ok(ContentStore {
      entries: EntryMap::new(),
      objects: HashMap::with_hasher(ContentIdBuildHasher),
      rooted: HashMap::with_hasher(ContentIdBuildHasher),
      lists: BTreeSet::new(),
      names: BTreeSet::new(),
      lists_changed: BTreeSet::new(),
      names_changed: BTreeSet::new(),
      away_changed: BTreeSet::new(),
      aways_by_number: BTreeMap::new(),
      next_away: 0,
      cut: CutPreimages::default(),
      storage: Box::new(HeapWindows::default()),
      window,
      fanout,
      budget,
      out_of_reach: false,
      content_bytes: 0,
      charged_bytes: 0,
      counters: ContentCounters::default(),
      observing: core::cell::RefCell::new(None),
      reads: core::cell::Cell::new(0),
    })
  }

  /// The window: the longest content the store holds.
  pub fn window(&self) -> usize {
    self.window.get()
  }

  /// Sets the budget the caller derived again. Nothing held is dropped; past it, new bytes are refused.
  pub fn set_budget(&mut self, budget: u64) {
    self.budget = budget;
    self.out_of_reach = false;
  }

  /// Sets `budget` as one its owner could not grow for the step: room was asked inside a lend of the chunks the windows
  /// live in, where the pool they grow from is out of reach (the server's `vcs_store::lent_state`). Every put that needs
  /// a byte is refused [`ContentRefused::OutOfReach`], whatever room is left, until the next
  /// [`ContentStore::set_budget`]; reads and frees go on.
  pub fn set_budget_out_of_reach(&mut self, budget: u64) {
    self.budget = budget;
    self.out_of_reach = true;
  }

  /// The budget.
  pub fn budget(&self) -> u64 {
    self.budget
  }

  /// The bytes counted against the budget: every content's, and every charge's.
  pub fn used(&self) -> u64 {
    self.content_bytes.saturating_add(self.charged_bytes)
  }

  /// The bytes the budget has left.
  pub fn room(&self) -> u64 {
    self.budget.saturating_sub(self.used())
  }

  /// Refuses `need` more bytes unless the budget has room for them once `freed` charged bytes are given back, and any
  /// byte at all while the budget is out of reach ([`ContentStore::set_budget_out_of_reach`]).
  pub(crate) fn admit(&self, need: u64, freed: u64) -> Result<(), ContentRefused> {
    if self.out_of_reach && need > 0 {
      return Err(ContentRefused::OutOfReach { need });
    }
    let room = self
      .budget
      .saturating_sub(self.used().saturating_sub(freed));
    if need > room {
      return Err(ContentRefused::OverBudget { need, room });
    }
    Ok(())
  }

  /// Refuses bytes longer than one window.
  fn within_window(&self, len: usize) -> Result<(), ContentRefused> {
    if len > self.window.get() {
      return Err(ContentRefused::PastWindow {
        len: width(len)?,
        window: width(self.window.get())?,
      });
    }
    Ok(())
  }

  /// Keeps the window `bytes`, or counts one more holder of the content already kept with their identity; the
  /// identity, held once more by the caller either way. Bytes longer than a window are refused
  /// ([`ContentRefused::PastWindow`]): an object that long is put through [`ContentStore::put_object`].
  pub fn put(&mut self, bytes: &[u8]) -> Result<ContentId, ContentRefused> {
    self.within_window(bytes.len())?;
    self.keep(Form::Window, bytes).map(|stored| stored.identity)
  }

  /// Keeps `bytes` as a content of `form`, or holds the one kept already, within the budget.
  fn keep(&mut self, form: Form, bytes: &[u8]) -> Result<Stored, ContentRefused> {
    let identity = ContentId::named(form, bytes);
    self.keep_with_id(identity, form, bytes)
  }

  /// Keeps `bytes` under its already-verified `identity` as a content of `form`, or holds the one
  /// kept already, within the budget.
  fn keep_with_id(
    &mut self,
    identity: ContentId,
    form: Form,
    bytes: &[u8],
  ) -> Result<Stored, ContentRefused> {
    if self.entries.contains_key(&identity) {
      // A window let go is brought back by its own bytes put again (A-724 piece 4).
      if self.is_away(&identity) {
        self.bring_back_verified(&identity, bytes)?;
      }
      self.hold(&identity)?;
      self.counters.deduplicated = self.counters.deduplicated.saturating_add(1);
      return Ok(Stored {
        identity,
        fresh: false,
      });
    }
    let need = width(bytes.len())?;
    self.admit(need, 0)?;
    self.insert_new(identity, form, bytes)?;
    Ok(Stored {
      identity,
      fresh: true,
    })
  }

  /// Inserts a content the store does not hold, its first holder the caller, its bytes already admitted.
  fn insert_new(
    &mut self,
    identity: ContentId,
    form: Form,
    bytes: &[u8],
  ) -> Result<(), ContentRefused> {
    let content_bytes = self
      .content_bytes
      .checked_add(width(bytes.len())?)
      .ok_or(ContentRefused::CountExhausted)?;
    if form == Form::List {
      self.before_list_change(identity);
    }
    let kept = if form == Form::Window {
      let window = self.storage.put(bytes)?;
      self.storage.named(window, &identity);
      Kept::Stored {
        window,
        len: bytes.len(),
      }
    } else {
      Kept::Here(Box::from(bytes))
    };
    self.entries.insert(
      identity,
      Held {
        kept,
        form,
        holders: 1,
        landed: false,
        unlanded: 0,
        last_read: core::cell::Cell::new(0),
      },
    );
    self.content_bytes = content_bytes;
    self.counters.stored = self.counters.stored.saturating_add(1);
    if form == Form::List {
      self.counters.lists = self.counters.lists.saturating_add(1);
      self.lists.insert(identity);
      self.lists_changed.insert(identity);
    }
    Ok(())
  }

  /// The identity an object of `bytes` is named by: the plain BLAKE3 of its bytes, whatever their length or the store's
  /// window (module docs, "The identity rule"); the root it is held under is the store's own ([`ContentStore::root_of`]).
  /// Nothing is stored.
  pub fn object_id(&self, bytes: &[u8]) -> ContentId {
    ContentId::of(bytes)
  }

  /// The node an object's identity names in this store, its root (module docs, "The identity rule"). Node-local: never
  /// sent or recorded.
  pub fn root_of(&self, identity: &ContentId) -> ContentId {
    self.resolve(identity)
  }

  /// `identity`, the BLAKE3 of an object's bytes, named for `root`, the tree this store keeps it as (module docs, "The
  /// identity rule"): a root that is the identity itself (an object of at most one window) needs no name. The identity.
  fn named_object(&mut self, identity: ContentId, root: ContentId) -> ContentId {
    if identity != root && !self.objects.contains_key(&identity) {
      self.before_name_change(identity);
      self.objects.insert(identity, root);
      self.rooted.insert(root, identity);
      self.names.insert(identity);
      self.names_changed.insert(identity);
    }
    identity
  }

  /// The node an identity names in this store: an object's root for an object longer than a window, else itself.
  #[inline]
  fn resolve(&self, identity: &ContentId) -> ContentId {
    if self.objects.is_empty() {
      return *identity;
    }
    *self.objects.get(identity).unwrap_or(identity)
  }

  /// Keeps an object's raw bytes as its windows and the lists naming them (module docs), every node the store holds
  /// already held once more instead of stored again; the root, held once more by the caller. The whole tree is admitted
  /// before any of it is kept: refused, nothing changed.
  ///
  /// A window the store holds let go stays let go: a put under a root or list held already holds it once more and
  /// keeps nothing below it, so a record's replay after a warm restart takes its holds and leaves the windows the image
  /// let go out of RAM (A-767 C1 step 2b). A put that must read whole is [`ContentStore::put_object_whole`].
  pub fn put_object(&mut self, bytes: &[u8]) -> Result<ContentId, ContentRefused> {
    self.put_object_inner(bytes, None, false)
  }

  /// [`ContentStore::put_object`] for bytes already hashed inside `slates-vcs` ([`Hashed::of`]):
  /// skips redundant whole-object BLAKE3 re-hashing and deduplicates already-held multi-window
  /// objects without re-hashing their windows.
  pub fn put_object_hashed(&mut self, hashed: Hashed<&[u8]>) -> Result<ContentId, ContentRefused> {
    self.put_object_inner(hashed.bytes, Some(hashed.identity), false)
  }

  /// [`ContentStore::put_object`] for an object whose whole-object and per-window identities were
  /// already verified inside `slates-vcs` ([`HashedWindows`]): when `hashed.window()` matches this
  /// store's window, skips both whole-object and per-window BLAKE3 hashing; otherwise re-windows
  /// while still reusing the window-independent whole-object identity (R8).
  pub fn put_object_hashed_windows(
    &mut self,
    hashed: &HashedWindows,
  ) -> Result<ContentId, ContentRefused> {
    if hashed.window != self.window.get() {
      if let Some(bytes) = hashed.as_contiguous() {
        return self.put_object_inner(bytes, Some(hashed.identity), false);
      }
      let joined = hashed.clone().into_bytes();
      return self.put_object_inner(&joined, Some(hashed.identity), false);
    }
    if hashed.len <= self.window.get() {
      let slice = hashed.as_contiguous().ok_or(ContentRefused::NotHeld)?;
      let stored = self.keep_with_id(hashed.identity, Form::Window, slice)?;
      self.counters.prehashed_object_puts = self.counters.prehashed_object_puts.saturating_add(1);
      return Ok(stored.identity);
    }
    if let Some(deduped) = self.try_dedup_multi_window(hashed.identity, false)? {
      return Ok(deduped);
    }
    let tree = Tree::plan_prehashed(hashed, self.fanout).ok_or(ContentRefused::NotHeld)?;
    let root = self.admit_and_keep_tree(&tree, false)?;
    self.counters.prehashed_object_puts = self.counters.prehashed_object_puts.saturating_add(1);
    Ok(self.named_object(hashed.identity, root))
  }

  /// [`ContentStore::put_object`], and each of its windows the store holds let go brought back from `bytes`, which are
  /// its own (codex-review, 2026-11-22): what a recovery that read a payload from the node's store puts, so the payload
  /// reads whole by its identity, as a put that answers its identity promises. The windows are brought back first, so a
  /// refusal takes no hold.
  pub fn put_object_whole(&mut self, bytes: &[u8]) -> Result<ContentId, ContentRefused> {
    self.put_object_inner(bytes, None, true)
  }

  /// [`ContentStore::put_object_whole`] for bytes already hashed inside `slates-vcs`
  /// ([`Hashed::of`]): avoids hashing the bytes a second time on the owner shard when a worker shard
  /// computed the BLAKE3 identity in parallel.
  pub fn put_object_whole_hashed(
    &mut self,
    hashed: Hashed<&[u8]>,
  ) -> Result<ContentId, ContentRefused> {
    self.put_object_inner(hashed.bytes, Some(hashed.identity), true)
  }

  /// Unified object put path: handles single-window puts without double-hashing, deduplicates
  /// pre-hashed multi-window objects when already held, and skips whole-object re-hashing when
  /// `prehashed` is supplied.
  fn put_object_inner(
    &mut self,
    bytes: &[u8],
    prehashed: Option<ContentId>,
    whole: bool,
  ) -> Result<ContentId, ContentRefused> {
    if bytes.len() <= self.window.get() {
      return match prehashed {
        Some(identity) => {
          let stored = self.keep_with_id(identity, Form::Window, bytes)?;
          self.counters.prehashed_object_puts =
            self.counters.prehashed_object_puts.saturating_add(1);
          Ok(stored.identity)
        }
        None => self.put(bytes),
      };
    }
    if let Some(identity) = prehashed
      && let Some(deduped) = self.try_dedup_multi_window(identity, whole)?
    {
      return Ok(deduped);
    }
    let root = self.put_object_root(bytes, whole)?;
    let identity = match prehashed {
      Some(identity) => {
        self.counters.prehashed_object_puts = self.counters.prehashed_object_puts.saturating_add(1);
        identity
      }
      None => ContentId::of(bytes),
    };
    Ok(self.named_object(identity, root))
  }

  /// Fast path for a pre-hashed multi-window object already present in this store: skips window
  /// re-hashing and tree planning whenever its root is held (and, if `whole`, no window is away).
  fn try_dedup_multi_window(
    &mut self,
    identity: ContentId,
    whole: bool,
  ) -> Result<Option<ContentId>, ContentRefused> {
    let Some(&root) = self.objects.get(&identity) else {
      return Ok(None);
    };
    if !self.entries.contains_key(&root) || (whole && !self.holds_whole(&identity)) {
      return Ok(None);
    }
    self.hold(&root)?;
    self.counters.deduplicated = self.counters.deduplicated.saturating_add(1);
    self.counters.prehashed_object_puts = self.counters.prehashed_object_puts.saturating_add(1);
    Ok(Some(identity))
  }

  /// [`ContentStore::put_object`]'s tree: its root; `whole`, each of its windows held let go brought back from `bytes`
  /// ([`ContentStore::put_object_whole`]).
  fn put_object_root(&mut self, bytes: &[u8], whole: bool) -> Result<ContentId, ContentRefused> {
    if bytes.len() <= self.window.get() {
      return self.put(bytes);
    }
    let tree = Tree::plan(bytes, self.window, self.fanout);
    self.admit_and_keep_tree(&tree, whole)
  }

  /// Brings back any away windows (when `whole`), admits every new node of `tree` against the
  /// budget, and inserts the tree, returning its root identity.
  fn admit_and_keep_tree(
    &mut self,
    tree: &Tree<'_>,
    whole: bool,
  ) -> Result<ContentId, ContentRefused> {
    let top = tree.levels.len().saturating_sub(1);
    let root = tree.root().ok_or(ContentRefused::NotHeld)?.identity;
    // A window the store holds let go comes back from these bytes, which are its own, where the put must read whole: a
    // put under a root or list held already holds it once more and keeps nothing below it, so a payload read from disk
    // after a recovery put back only its new windows and read none of the rest (codex-review, 2026-11-22). First, so a
    // refusal here leaves no hold taken.
    if whole {
      self.bring_back_planned(tree)?;
    }
    let need = self.new_bytes(tree, top)?;
    self.admit(need, 0)?;
    self.keep_tree(tree, top)?;
    Ok(root)
  }

  /// Brings back each of `tree`'s windows the store holds let go ([`ContentStore::bring_back`]), from the planned bytes,
  /// whose identities the plan has named already: no window is hashed again.
  fn bring_back_planned(&mut self, tree: &Tree<'_>) -> Result<(), ContentRefused> {
    for node in tree.levels.first().into_iter().flatten() {
      if self.is_away(&node.identity) {
        self.bring_back_verified(&node.identity, node.bytes())?;
      }
    }
    Ok(())
  }

  /// Starts an object put a window at a time ([`ContentStore::put_window`], [`ContentStore::finish_object`]): what an
  /// intake streams, its bytes arriving in pieces it never holds whole (§4.17.1 "A push's intake", rule 1; Subversion's
  /// commit texts, A-727 slice c). The same object [`ContentStore::put_object`] keeps, the same root, its windows kept as
  /// each fills. For an object whose length is not known until its last piece; one whose length is known begins with
  /// [`ContentStore::begin_object_of_length`].
  pub fn begin_object(&self) -> Writing {
    Writing::default()
  }

  /// Starts an object put a window at a time as [`ContentStore::begin_object`] does, each window it keeps that the store
  /// holds let go brought back from the bytes it is handed, as [`ContentStore::put_object_whole`] brings one back: what a
  /// replay reading a let-go pack from the node's store puts, so the object it names reads whole by its identity.
  /// (`keep_with_id` brings back let-go windows on put unconditionally.)
  pub fn begin_object_whole(&self) -> Writing {
    Writing::default()
  }

  /// The bytes of `writing`, an object put a window at a time and not yet finished, from `offset` to the end of the
  /// window that holds them: lent from the window the store keeps (or copied out, as [`ContentStore::bytes_of`]), or
  /// borrowed from a window that waits for its hash or from its pending bytes. None past what it has taken, or where that window is let go.
  pub fn writing_piece<'s>(&'s self, writing: &'s Writing, offset: u64) -> Option<Cow<'s, [u8]>> {
    let offset = usize::try_from(offset).ok()?;
    let window = self.window.get();
    let (index, within) = (offset.checked_div(window)?, offset.checked_rem(window)?);
    let piece = match writing.windows.get(index) {
      Some(identity) => match self.bytes_of(identity)? {
        Cow::Borrowed(bytes) => Cow::Borrowed(bytes.get(within..)?),
        Cow::Owned(bytes) => Cow::Owned(bytes.get(within..)?.to_vec()),
      },
      None => Cow::Borrowed(
        writing
          .unkept(index.checked_sub(writing.windows.len())?)?
          .get(within..)?,
      ),
    };
    (!piece.is_empty()).then_some(piece)
  }

  /// Starts an object of `len` bytes put a window at a time, as [`ContentStore::begin_object`] does, its window's buffer
  /// reserved once now at the window or `len` if shorter, so no piece grows or moves it (goal 93, svn finding (2)):
  /// begun empty, the buffer doubled from the first piece, and a 256 KiB text put in 65 KB copy slices made allocations
  /// of 65, 130, 260 and 520 KB, 3.7 times the text, each below the large-path floor the system allocator keeps
  /// (A-742). An object longer than `len` stays correct, its buffer growing past the reservation as an unsized one would.
  pub fn begin_object_of_length(&self, len: u64) -> Writing {
    let window = self.window.get();
    Writing {
      pending: Vec::with_capacity(usize::try_from(len).map_or(window, |len| len.min(window))),
      ..Writing::default()
    }
  }

  /// Starts an object of `len` bytes (none: not known) as [`ContentStore::begin_object_of_length`] does, its window's
  /// buffer `buffer`, a previous object's ([`Writing::take_buffer`]): a writer that puts object after object (an
  /// import's texts) owns one buffer and hands it from each to the next, so no object allocates one of its own (P7
  /// finding (2), main 01a20182's routing of 2026-11-22 07:38: one buffer a text was among the import's churners).
  /// Where it is shorter than the object needs (the window, or `len` if shorter), it is grown once, to the window, so
  /// it grows at most once over the writer's life.
  pub fn begin_object_reusing(&self, len: Option<u64>, mut buffer: Vec<u8>) -> Writing {
    let window = self.window.get();
    let wanted = len.map_or(window, |len| {
      usize::try_from(len).map_or(window, |len| len.min(window))
    });
    buffer.clear();
    if buffer.capacity() < wanted {
      buffer.reserve_exact(window);
    }
    Writing {
      pending: buffer,
      ..Writing::default()
    }
  }

  /// Takes `bytes`, the object's next piece of any length: every window it fills is kept at once (one holder, which the
  /// list naming it takes over), the rest held for the next piece, so the writer holds less than a window. When
  /// `writing.pending` is empty and `bytes` starts with one or more full windows, each full window is hashed and kept
  /// directly from `bytes` without copying through `writing.pending` ([`ContentCounters::direct_window_writes`]).
  /// Refused (the budget, the storage), what the object kept so far stays held by `writing`, for
  /// [`ContentStore::abandon_object`].
  ///
  /// # Errors
  /// [`ContentStore::put`]'s.
  pub fn put_window(&mut self, writing: &mut Writing, bytes: &[u8]) -> Result<(), ContentRefused> {
    if writing.joined.is_some() {
      return self.put_window_joined(writing, bytes);
    }
    let window = self.window.get();
    let mut rest = bytes;
    while !rest.is_empty() {
      if writing.pending.is_empty() && rest.len() >= window {
        let (full, left) = rest.split_at(window);
        let identity = self.put_stream_direct(writing, full)?;
        writing.windows.push(identity);
        self.counters.direct_window_writes = self.counters.direct_window_writes.saturating_add(1);
        rest = left;
        continue;
      }
      let room = window.saturating_sub(writing.pending.len());
      let (taken, left) = rest.split_at(room.min(rest.len()));
      writing.pending.extend_from_slice(taken);
      writing.hasher.update(taken);
      rest = left;
      if writing.pending.len() == window {
        let identity = self.put_stream_pending(writing)?;
        writing.windows.push(identity);
        writing.pending.clear();
      }
    }
    Ok(())
  }

  /// [`ContentStore::put_window`] for an object begun to have its windows hashed elsewhere: those still waiting for
  /// their hash are hashed here first, then each window `bytes` fill, where it lies, a copy made of none.
  fn put_window_joined(
    &mut self,
    writing: &mut Writing,
    bytes: &[u8],
  ) -> Result<(), ContentRefused> {
    self.takes_more(writing, bytes)?;
    self.keep_waiting_here(writing)?;
    let window = self.window.get();
    let mut rest = bytes;
    while !rest.is_empty() {
      if writing.pending.is_empty() && rest.len() >= window {
        let (full, left) = rest.split_at(window);
        self.keep_next_here(writing, full)?;
        self.counters.direct_window_writes = self.counters.direct_window_writes.saturating_add(1);
        rest = left;
        continue;
      }
      let room = window.saturating_sub(writing.pending.len());
      let (taken, left) = rest.split_at(room.min(rest.len()));
      writing.pending.extend_from_slice(taken);
      rest = left;
      if writing.pending.len() == window {
        self.keep_pending_here(writing)?;
      }
    }
    Ok(())
  }

  /// Refuses `bytes` after the last window of an object whose windows are hashed elsewhere was handed out
  /// ([`ContentStore::end_prehashed`]).
  fn takes_more(&self, writing: &Writing, bytes: &[u8]) -> Result<(), ContentRefused> {
    let ended = writing.joined.as_ref().is_some_and(|joined| joined.ended);
    if ended && !bytes.is_empty() {
      return Err(ContentRefused::PastWindow {
        len: width(bytes.len())?,
        window: width(self.window.get())?,
      });
    }
    Ok(())
  }

  /// Starts an object put a window at a time as [`ContentStore::begin_object_whole`] does, its windows hashed
  /// elsewhere: [`ContentStore::put_window_prehashed`] hands each out as it fills, and [`ContentStore::keep_prehashed`]
  /// keeps it under the hash that comes back. Each window is hashed once for its own identity and once at its place in
  /// the object, and the object's identity is joined from those, so nothing hashes the object's bytes in order. Where
  /// the store's window is no subtree of BLAKE3's ([`is_blake3_subtree_window`]), an object begun as
  /// [`ContentStore::begin_object_whole`]'s, which hands no window out.
  pub fn begin_object_prehashed(&self) -> Writing {
    let joined = is_blake3_subtree_window(self.window.get())
      .then(HasherStamp::next)
      .flatten()
      .map(|stamp| JoinedHash {
        stamp,
        subtree_cvs: Vec::new(),
        waiting: VecDeque::new(),
        spare: Vec::new(),
        ended: false,
      });
    Writing {
      joined,
      ..Writing::default()
    }
  }

  /// Takes `bytes`, the object's next piece of any length, as [`ContentStore::put_window`] does, hashing none of them:
  /// each window they fill is handed out in the answer, in order, to be hashed anywhere ([`WindowWork::hash`]) and its
  /// hash handed to [`ContentStore::keep_prehashed`] in that order. Until then its bytes are read as any of the
  /// object's are ([`ContentStore::writing_piece`]), and they and the copy handed out are charged to the store. A
  /// budget with no room for the copies is no refusal: the windows waiting are hashed and kept here, as
  /// [`ContentStore::put_window`] keeps them, so whatever it takes this takes. A window whose hash never comes back is
  /// hashed by whatever ends the object ([`ContentStore::finish_object`]). Refused, the object is given back with
  /// [`ContentStore::abandon_object`].
  ///
  /// # Errors
  /// [`ContentStore::put`]'s; [`ContentRefused::PastWindow`] for bytes after the object's last window was handed out
  /// ([`ContentStore::end_prehashed`]).
  pub fn put_window_prehashed(
    &mut self,
    writing: &mut Writing,
    bytes: &[u8],
  ) -> Result<Vec<WindowWork>, ContentRefused> {
    if writing.joined.is_none() {
      return self.put_window(writing, bytes).map(|()| Vec::new());
    }
    self.takes_more(writing, bytes)?;
    let window = self.window.get();
    let mut works = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
      let filled = writing.pending.len();
      if filled == 0 && !writing.is_first_window() {
        // Known longer than a window, so this window's buffer is filled whole or is the object's last.
        writing.pending.reserve_exact(window);
      }
      let (taken, left) = rest.split_at(window.saturating_sub(filled).min(rest.len()));
      writing.pending.extend_from_slice(taken);
      rest = left;
      if writing.pending.len() == window {
        works.extend(self.hand_out(writing)?);
      }
    }
    Ok(works)
  }

  /// Hands out the object's last window, shorter than the others, once every byte of it is put, to be hashed and kept
  /// as [`ContentStore::put_window_prehashed`]'s are. None where the object ends on a window's edge, and where one
  /// window holds it whole, whose one hash is the object's too.
  ///
  /// # Errors
  /// [`ContentStore::put`]'s.
  pub fn end_prehashed(
    &mut self,
    writing: &mut Writing,
  ) -> Result<Option<WindowWork>, ContentRefused> {
    let whole = writing.pending.is_empty() || writing.is_first_window();
    let Some(joined) = writing.joined.as_mut().filter(|_| !whole) else {
      return Ok(None);
    };
    joined.ended = true;
    self.hand_out(writing)
  }

  /// Moves the window `writing` filled to those waiting for their hash, and makes the work that hashes it over a copy of
  /// its bytes; none where the store has no room for the copy, the window then hashed and kept here, behind those
  /// waiting before it.
  fn hand_out(&mut self, writing: &mut Writing) -> Result<Option<WindowWork>, ContentRefused> {
    let len = width(writing.pending.len())?;
    let window = self.window.get();
    let window_index = writing
      .windows
      .len()
      .saturating_add(writing.waiting_windows());
    let start_offset = self.offset_of_window(window_index)?;
    if writing.joined.is_none() {
      return Err(ContentRefused::NotHeld);
    }
    // Every check is made: what is charged from here on is noted with the window it is for, and given back with it.
    if self.charge(len).is_err() {
      // What waits charges copies the store need not hold: kept, it charges its own bytes alone.
      self.keep_waiting_here(writing)?;
      self.charge(len)?;
    }
    let Some(joined) = writing.joined.as_mut() else {
      self.discharge(len)?;
      return Err(ContentRefused::NotHeld);
    };
    let has_room = self.charge(len).is_ok();
    let next = joined.spare.pop().unwrap_or_default();
    let bytes = std::mem::replace(&mut writing.pending, next);
    let work = has_room.then(|| WindowWork {
      stamp: joined.stamp,
      window_index,
      start_offset,
      window,
      bytes: bytes.clone(),
    });
    let charged = len.saturating_add(if has_room { len } else { 0 });
    joined.waiting.push_back(Waiting { bytes, charged });
    if work.is_none() {
      self.keep_waiting_here(writing)?;
    }
    Ok(work)
  }

  /// Where an object's window `index` begins in it.
  fn offset_of_window(&self, index: usize) -> Result<u64, ContentRefused> {
    width(index)?
      .checked_mul(width(self.window.get())?)
      .ok_or(ContentRefused::CountExhausted)
  }

  /// Keeps the oldest window of `writing` waiting for its hash under `digest`, the hash of the very window
  /// [`ContentStore::put_window_prehashed`] handed out for it, hashing nothing. The hash of a window kept here
  /// meanwhile, the store short of room, changes nothing.
  ///
  /// # Errors
  /// [`ContentRefused::NotHeld`] for another window's hash, or another object's, the window left waiting;
  /// [`ContentStore::put`]'s.
  pub fn keep_prehashed(
    &mut self,
    writing: &mut Writing,
    digest: WindowDigest,
  ) -> Result<(), ContentRefused> {
    let joined = writing.joined.as_ref().ok_or(ContentRefused::NotHeld)?;
    if digest.stamp == joined.stamp && digest.window_index < writing.windows.len() {
      return Ok(());
    }
    let oldest = joined.waiting.front().ok_or(ContentRefused::NotHeld)?;
    let is_its_own = digest.stamp == joined.stamp
      && digest.window_index == writing.windows.len()
      && digest.len == oldest.bytes.len()
      && digest.window == self.window.get();
    let subtree_cv = digest
      .subtree_cv
      .filter(|_| is_its_own)
      .ok_or(ContentRefused::NotHeld)?;
    self.keep_oldest(writing, (digest.window_id, subtree_cv))?;
    self.counters.prehashed_windows = self.counters.prehashed_windows.saturating_add(1);
    Ok(())
  }

  /// Hashes each window of `writing` still waiting for its hash here, and keeps it: what a writer whose windows' hashes
  /// never came back falls to.
  fn keep_waiting_here(&mut self, writing: &mut Writing) -> Result<(), ContentRefused> {
    while let Some(oldest) = writing
      .joined
      .as_ref()
      .and_then(|joined| joined.waiting.front())
    {
      let offset = self.offset_of_window(writing.windows.len())?;
      let (identity, subtree_cv) = hash_window_piece(offset, &oldest.bytes, true);
      let subtree_cv = subtree_cv.ok_or(ContentRefused::NotHeld)?;
      self.keep_oldest(writing, (identity, subtree_cv))?;
    }
    Ok(())
  }

  /// Keeps the oldest window waiting under its `identity`, its chaining value noted for the object's: the store counts
  /// its bytes among its contents in place of their charge. Refused, the window waits on as it did, charged as it was,
  /// so the windows after it keep their places.
  fn keep_oldest(
    &mut self,
    writing: &mut Writing,
    (identity, subtree_cv): (ContentId, blake3::hazmat::ChainingValue),
  ) -> Result<(), ContentRefused> {
    let joined = writing.joined.as_mut().ok_or(ContentRefused::NotHeld)?;
    let oldest = joined.waiting.front().ok_or(ContentRefused::NotHeld)?;
    let stored = self.keep_in_place_of(oldest.charged, (identity, &oldest.bytes))?;
    writing.windows.push(stored.identity);
    joined.subtree_cvs.push(subtree_cv);
    if let Some(Waiting { mut bytes, .. }) = joined.waiting.pop_front() {
      bytes.clear();
      joined.spare.push(bytes);
    }
    Ok(())
  }

  /// Keeps the window `bytes` under its `identity` ([`ContentStore::keep_with_id`]) in place of the `charged` bytes the
  /// store was charged for it. Refused, the charge stands.
  fn keep_in_place_of(
    &mut self,
    charged: u64,
    (identity, bytes): (ContentId, &[u8]),
  ) -> Result<Stored, ContentRefused> {
    let before = self.charged_bytes;
    self.discharge(charged)?;
    let kept = self.keep_with_id(identity, Form::Window, bytes);
    if kept.is_err() {
      self.charged_bytes = before;
    }
    kept
  }

  /// Hashes `bytes`, the next window of an object whose windows are hashed elsewhere, here and keeps it: every window
  /// before it is kept already.
  fn keep_next_here(&mut self, writing: &mut Writing, bytes: &[u8]) -> Result<(), ContentRefused> {
    let offset = self.offset_of_window(writing.windows.len())?;
    let (identity, subtree_cv) = hash_window_piece(offset, bytes, true);
    let joined = writing.joined.as_mut().ok_or(ContentRefused::NotHeld)?;
    let subtree_cv = subtree_cv.ok_or(ContentRefused::NotHeld)?;
    let stored = self.keep_with_id(identity, Form::Window, bytes)?;
    writing.windows.push(stored.identity);
    joined.subtree_cvs.push(subtree_cv);
    Ok(())
  }

  /// [`ContentStore::keep_next_here`] of the window `writing` filled, its buffer kept for the next. Refused, the
  /// window stays the one being filled.
  fn keep_pending_here(&mut self, writing: &mut Writing) -> Result<(), ContentRefused> {
    let mut bytes = std::mem::take(&mut writing.pending);
    let kept = self.keep_next_here(writing, &bytes);
    if kept.is_ok() {
      bytes.clear();
    }
    writing.pending = bytes;
    kept
  }

  /// Keeps what is left of an object whose windows are hashed elsewhere, those whose hash never came back and its last,
  /// hashed here, and joins its identity from its windows' chaining values: nothing hashes the object in order.
  fn finish_joined(&mut self, writing: &mut Writing) -> Result<ContentId, ContentRefused> {
    self.keep_waiting_here(writing)?;
    if writing.windows.is_empty() {
      let identity = ContentId::of(&writing.pending);
      let stored = self.keep_with_id(identity, Form::Window, &writing.pending)?;
      writing.windows.push(stored.identity);
      writing.pending.clear();
      return Ok(identity);
    }
    if !writing.pending.is_empty() {
      self.keep_pending_here(writing)?;
    }
    if let [only] = writing.windows.as_slice() {
      return Ok(*only);
    }
    writing
      .joined
      .as_mut()
      .and_then(|joined| merge_blake3_cvs(std::mem::take(&mut joined.subtree_cvs)))
      .ok_or(ContentRefused::NotHeld)
  }

  /// Keeps one aligned full window directly from `full` without copying through `writing.pending`,
  /// reusing `writing.hasher` for window 0 to avoid hashing the first window twice.
  fn put_stream_direct(
    &mut self,
    writing: &mut Writing,
    full: &[u8],
  ) -> Result<ContentId, ContentRefused> {
    writing.hasher.update(full);
    if writing.windows.is_empty() {
      let identity = ContentId(*writing.hasher.finalize().as_bytes());
      return self
        .keep_with_id(identity, Form::Window, full)
        .map(|stored| stored.identity);
    }
    self.put(full)
  }

  /// Keeps the full window buffered in `writing.pending`, reusing `writing.hasher` for window 0
  /// to avoid hashing the first window twice.
  fn put_stream_pending(&mut self, writing: &Writing) -> Result<ContentId, ContentRefused> {
    if writing.windows.is_empty() {
      let identity = ContentId(*writing.hasher.finalize().as_bytes());
      return self
        .keep_with_id(identity, Form::Window, &writing.pending)
        .map(|stored| stored.identity);
    }
    self.put(&writing.pending)
  }

  /// Ends the object: its last window kept, then the lists naming its windows, `fanout` a list, level by level, as
  /// [`ContentStore::put_object`] plans them; the root, held once more by the caller. A list the store holds already is
  /// held once more and gives back the holds its pieces took, as `put_object` holds a node found held.
  ///
  /// # Errors
  /// [`ContentStore::put`]'s; refused, what was kept stays held by `writing`'s identities, which the caller abandons.
  pub fn finish_object(&mut self, writing: &mut Writing) -> Result<ContentId, ContentRefused> {
    let identity = if writing.joined.is_some() {
      self.finish_joined(writing)?
    } else {
      ContentId(*writing.hasher.finalize().as_bytes())
    };
    let root = self.finish_root(writing, identity)?;
    Ok(self.named_object(identity, root))
  }

  /// [`ContentStore::finish_object`]'s tree: its root.
  fn finish_root(
    &mut self,
    writing: &mut Writing,
    object_identity: ContentId,
  ) -> Result<ContentId, ContentRefused> {
    if writing.windows.is_empty() {
      let identity = self
        .keep_with_id(object_identity, Form::Window, &writing.pending)?
        .identity;
      writing.windows.push(identity);
      writing.pending.clear();
    } else if !writing.pending.is_empty() {
      let identity = self.put(&writing.pending)?;
      writing.windows.push(identity);
      writing.pending.clear();
    }
    let mut level = std::mem::take(&mut writing.windows);
    while level.len() > 1 {
      let mut above = Vec::with_capacity(level.len().div_ceil(self.fanout.get()));
      for (at, group) in level.chunks(self.fanout.get()).enumerate() {
        let mut bytes = Vec::with_capacity(group.len().saturating_mul(IDENTITY_BYTES));
        for identity in group {
          bytes.extend_from_slice(&identity.0);
        }
        let stored = match self.keep(Form::List, &bytes) {
          Ok(stored) => stored,
          Err(refused) => {
            // The lists made so far hold their pieces; the pieces no list names yet hold themselves.
            let unlisted = level
              .get(at.saturating_mul(self.fanout.get())..)
              .unwrap_or_default();
            above.extend_from_slice(unlisted);
            writing.windows = above;
            return Err(refused);
          }
        };
        if !stored.fresh {
          for identity in group {
            self.release(identity)?;
          }
        }
        above.push(stored.identity);
      }
      level = above;
    }
    level.pop().ok_or(ContentRefused::NotHeld)
  }

  /// Gives back what an unfinished object kept: its windows' and lists' holds, the charge of those waiting for their
  /// hash, its pending bytes dropped.
  pub fn abandon_object(&mut self, writing: Writing) {
    for identity in &writing.windows {
      let _ = self.release(identity);
    }
    for waiting in writing.joined.iter().flat_map(|joined| &joined.waiting) {
      let _ = self.discharge(waiting.charged);
    }
  }

  /// The bytes of the nodes of `tree` that the store holds none of, reached from the root through new nodes alone, each
  /// identity counted once.
  fn new_bytes(&self, tree: &Tree<'_>, top: usize) -> Result<u64, ContentRefused> {
    let mut counted: BTreeSet<ContentId> = BTreeSet::new();
    let mut need: u64 = 0;
    let mut walk = vec![(top, 0_usize)];
    while let Some((level, position)) = walk.pop() {
      let Some(node) = tree.levels.get(level).and_then(|nodes| nodes.get(position)) else {
        continue;
      };
      if self.entries.contains_key(&node.identity) || !counted.insert(node.identity) {
        continue;
      }
      need = need
        .checked_add(width(node.bytes().len())?)
        .ok_or(ContentRefused::CountExhausted)?;
      walk.extend(Tree::children(level, node));
    }
    Ok(need)
  }

  /// Keeps the admitted tree: a node held already is held once more by its parent's naming (the caller's, for the root);
  /// a new one is stored with that one holder, and a new list's nodes are kept in turn.
  fn keep_tree(&mut self, tree: &Tree<'_>, top: usize) -> Result<(), ContentRefused> {
    let mut walk = vec![(top, 0_usize)];
    while let Some((level, position)) = walk.pop() {
      let Some(node) = tree.levels.get(level).and_then(|nodes| nodes.get(position)) else {
        continue;
      };
      if self.entries.contains_key(&node.identity) {
        self.hold(&node.identity)?;
        self.counters.deduplicated = self.counters.deduplicated.saturating_add(1);
        continue;
      }
      self.insert_new(node.identity, node.form(), node.bytes())?;
      walk.extend(Tree::children(level, node));
    }
    Ok(())
  }

  /// Keeps an index's tables ([`crate::index`]) as one step: each is held once more, stored new or found held already,
  /// in place of `discharged` bytes a structure beside the store charged and now gives back, and with `charged` bytes
  /// it charges now. Every table is checked against the window, hashed once, and admitted against the budget before
  /// anything changes: refused, nothing changed.
  pub fn put_tables(
    &mut self,
    tables: &[&[u8]],
    discharged: u64,
    charged: u64,
  ) -> Result<Vec<Stored>, ContentRefused> {
    let left_charged = self
      .charged_bytes
      .checked_sub(discharged)
      .ok_or(ContentRefused::NotCharged)?;
    let next_charged = left_charged
      .checked_add(charged)
      .ok_or(ContentRefused::CountExhausted)?;
    if let [table] = tables {
      self.within_window(table.len())?;
      let identity = ContentId::named(Form::Table, table);
      return self
        .put_one_table((identity, table), (discharged, charged, next_charged))
        .map(|put| vec![put]);
    }
    let (ids, need) = self.plan_tables(tables, charged)?;
    self.admit(need, discharged)?;
    self.charged_bytes = next_charged;
    let mut stored = Vec::with_capacity(tables.len());
    for (identity, table) in ids.into_iter().zip(tables) {
      stored.push(self.keep_admitted_with_id(identity, Form::Table, table)?);
    }
    Ok(stored)
  }

  /// [`ContentStore::put_tables`] of one table hashed where it was built ([`crate::index::PrebuiltTable`]), so nothing
  /// hashes it again: held once more, stored new or found held already, in place of `discharged` bytes charged and with
  /// `charged` more. Refused, nothing changed.
  ///
  /// # Errors
  /// [`ContentStore::put_tables`]'s.
  pub fn put_prehashed_table(
    &mut self,
    table: &crate::index::PrebuiltTable,
    discharged: u64,
    charged: u64,
  ) -> Result<Stored, ContentRefused> {
    let next_charged = self
      .charged_bytes
      .checked_sub(discharged)
      .ok_or(ContentRefused::NotCharged)?
      .checked_add(charged)
      .ok_or(ContentRefused::CountExhausted)?;
    let (identity, bytes) = table.hashed();
    self.within_window(bytes.len())?;
    let put = self.put_one_table((identity, bytes), (discharged, charged, next_charged))?;
    self.counters.prehashed_tables = self.counters.prehashed_tables.saturating_add(1);
    Ok(put)
  }

  /// Zero-collection fast path of [`Self::put_tables`] for a single `table` hashed to `identity`
  /// (the steady-state path of `SortedRunBuilder::flush_table`, `Index::seal_step`, and
  /// `Index::merge_step`): checks `is_away` and holder overflow, admits, and keeps.
  fn put_one_table(
    &mut self,
    (identity, table): (ContentId, &[u8]),
    (discharged, charged, next_charged): (u64, u64, u64),
  ) -> Result<Stored, ContentRefused> {
    let table_need = match self.entries.get(&identity) {
      Some(held) => {
        held
          .holders
          .checked_add(1)
          .ok_or(ContentRefused::CountExhausted)?;
        if matches!(held.kept, Kept::Away { .. }) {
          width(table.len())?
        } else {
          0
        }
      }
      None => width(table.len())?,
    };
    let need = charged
      .checked_add(table_need)
      .ok_or(ContentRefused::CountExhausted)?;
    self.admit(need, discharged)?;
    self.charged_bytes = next_charged;
    self.keep_admitted_with_id(identity, Form::Table, table)
  }

  /// Validates every table in `tables`, hashes each once, accounts for duplicate identities (both
  /// new bytes and cumulative holder overflow) plus any away entries, and returns `(ids, need)`.
  fn plan_tables(
    &self,
    tables: &[&[u8]],
    charged: u64,
  ) -> Result<(Vec<ContentId>, u64), ContentRefused> {
    let mut ids = Vec::with_capacity(tables.len());
    let mut counts: BTreeMap<ContentId, (u64, usize)> = BTreeMap::new();
    for table in tables {
      self.within_window(table.len())?;
      let identity = ContentId::named(Form::Table, table);
      ids.push(identity);
      let entry = counts.entry(identity).or_insert((0, table.len()));
      entry.0 = entry
        .0
        .checked_add(1)
        .ok_or(ContentRefused::CountExhausted)?;
    }
    let mut need = charged;
    for (identity, (count, len)) in counts {
      let extra = match self.entries.get(&identity) {
        Some(held) => {
          held
            .holders
            .checked_add(count)
            .ok_or(ContentRefused::CountExhausted)?;
          if matches!(held.kept, Kept::Away { .. }) {
            width(len)?
          } else {
            0
          }
        }
        None => width(len)?,
      };
      need = need
        .checked_add(extra)
        .ok_or(ContentRefused::CountExhausted)?;
    }
    Ok((ids, need))
  }

  /// [`ContentStore::keep_with_id`] for bytes whose room was admitted already and whose `identity`
  /// was computed once in [`Self::put_tables`].
  fn keep_admitted_with_id(
    &mut self,
    identity: ContentId,
    form: Form,
    bytes: &[u8],
  ) -> Result<Stored, ContentRefused> {
    if self.entries.contains_key(&identity) {
      // A window let go is brought back by its own bytes put again (A-724 piece 4).
      if self.is_away(&identity) {
        self.bring_back_verified(&identity, bytes)?;
      }
      self.hold(&identity)?;
      self.counters.deduplicated = self.counters.deduplicated.saturating_add(1);
      return Ok(Stored {
        identity,
        fresh: false,
      });
    }
    self.insert_new(identity, form, bytes)?;
    Ok(Stored {
      identity,
      fresh: true,
    })
  }

  /// Counts one more holder of the content `identity` names.
  pub fn hold(&mut self, identity: &ContentId) -> Result<(), ContentRefused> {
    self.hold_n(identity, 1)
  }

  /// Counts `count` more holders of the content `identity` names in a single lookup. Refuses
  /// `NotHeld` if absent or `CountExhausted` if `holders + count > u64::MAX`, leaving state
  /// unchanged.
  pub fn hold_n(&mut self, identity: &ContentId, count: u64) -> Result<(), ContentRefused> {
    let identity = &self.resolve(identity);
    let held = self
      .entries
      .get_mut(identity)
      .ok_or(ContentRefused::NotHeld)?;
    held.holders = held
      .holders
      .checked_add(count)
      .ok_or(ContentRefused::CountExhausted)?;
    if count > 1 {
      self.counters.batched_holds = self.counters.batched_holds.saturating_add(1);
    }
    Ok(())
  }

  /// Keeps a derived value's node ([`Form::Derived`], A-647): `names`, the contents it names, each of which the store
  /// must hold, then `payload`, its type's own bytes, at most one window in all ([`DerivedNode`] is the layout). Stored
  /// new, it holds each content it names once for each time it names it, so they live as long as it does, and freeing
  /// it gives them back ([`ContentStore::release`]); held already, it is held once more. Either way the caller holds it
  /// once more. A table is never named ([`ContentRefused::NotNameable`]). Refused, nothing changed.
  pub fn put_derived(
    &mut self,
    names: &[ContentId],
    payload: &[u8],
  ) -> Result<Stored, ContentRefused> {
    let bytes = encode_derived(names, payload).ok_or(ContentRefused::CountExhausted)?;
    self.within_window(bytes.len())?;
    let identity = ContentId::named(Form::Derived, &bytes);
    if self.entries.contains_key(&identity) {
      self.hold(&identity)?;
      self.counters.deduplicated = self.counters.deduplicated.saturating_add(1);
      return Ok(Stored {
        identity,
        fresh: false,
      });
    }
    self.can_name(names)?;
    self.admit(width(bytes.len())?, 0)?;
    self.insert_new(identity, Form::Derived, &bytes)?;
    for name in names {
      self.hold(name)?;
    }
    self.counters.derived = self.counters.derived.saturating_add(1);
    Ok(Stored {
      identity,
      fresh: true,
    })
  }

  /// Refuses `names` unless the store holds each, none is a table, and each count can take one more for every time it
  /// is named.
  fn can_name(&self, names: &[ContentId]) -> Result<(), ContentRefused> {
    let mut times: BTreeMap<ContentId, u64> = BTreeMap::new();
    for name in names {
      let count = times.entry(*name).or_insert(0);
      *count = count.checked_add(1).ok_or(ContentRefused::CountExhausted)?;
    }
    for (name, times) in &times {
      let held = self
        .entries
        .get(&self.resolve(name))
        .ok_or(ContentRefused::NotHeld)?;
      if held.form == Form::Table {
        return Err(ContentRefused::NotNameable { identity: *name });
      }
      held
        .holders
        .checked_add(*times)
        .ok_or(ContentRefused::CountExhausted)?;
    }
    Ok(())
  }

  /// The derived node `identity` names, read in place; `None` when the store holds no derived node of it.
  pub fn derived(&self, identity: &ContentId) -> Option<DerivedNode<'_>> {
    let identity = &self.resolve(identity);
    let held = self
      .entries
      .get(identity)
      .filter(|held| held.form == Form::Derived)?;
    DerivedNode::open(held.here()?)
  }

  /// Gives back one holder's count of `identity`: whether that was its last holder, which frees it. A freed list gives
  /// back what it named, and a freed derived node what it names, and each list or node freed by that what it names,
  /// until nothing more is freed; past a refusal there the rest is given back still, and the first refusal is the
  /// answer. The cascade is one call, as long as what it frees (slicing it is owed with A-581's). A freed window is
  /// never read back (goal 93, P7 finding (2): every one was copied out of its storage for an answer no caller used).
  pub fn release(&mut self, identity: &ContentId) -> Result<Freed, ContentRefused> {
    let identity = &self.resolve(identity);
    let Some((bytes, form)) = self.release_one(identity)? else {
      return Ok(Freed::Held);
    };
    let mut named: Vec<ContentId> = Vec::new();
    given_back(form, bytes.as_deref().unwrap_or_default(), &mut named);
    let mut first = Ok(());
    while let Some(next) = named.pop() {
      // A derived node names an object by its identity; a list names its own windows and lists.
      let next = self.resolve(&next);
      match self.release_one(&next) {
        Ok(Some((freed, form))) => {
          given_back(form, freed.as_deref().unwrap_or_default(), &mut named)
        }
        Ok(None) => {}
        Err(refused) => first = first.and(Err(refused)),
      }
    }
    first.map(|()| match (form, bytes) {
      (Form::Table, Some(bytes)) => Freed::Table(bytes),
      _ => Freed::Gone,
    })
  }

  /// One count of `identity` given back; its form, and its bytes where the cascade reads them ([`Released`]), when it was
  /// the last.
  fn release_one(&mut self, identity: &ContentId) -> Result<Released, ContentRefused> {
    let held = self
      .entries
      .get_mut(identity)
      .ok_or(ContentRefused::NotHeld)?;
    if held.holders > 1 {
      held.holders = held.holders.saturating_sub(1);
      return Ok(None);
    }
    // Only the families the entry is in change with it, so no other family keeps a marker for it.
    let (list, away) = (
      held.form == Form::List,
      matches!(held.kept, Kept::Away { .. }),
    );
    if list {
      self.before_list_change(*identity);
    }
    if away && let Some(at) = self.away_at(identity) {
      self.before_away_change(at);
    }
    if let Some(named) = self.rooted.get(identity).copied() {
      self.before_name_change(named);
    }
    let Some(freed) = self.entries.remove(identity) else {
      return Err(ContentRefused::NotHeld);
    };
    if let Kept::Away { number, .. } = freed.kept {
      self.aways_by_number.remove(&number);
      self.away_changed.insert(number);
    }
    // A freed root takes its object's name with it (module docs, "The identity rule").
    if let Some(named) = self.rooted.remove(identity) {
      self.objects.remove(&named);
      self.names.remove(&named);
      self.names_changed.insert(named);
    }
    if freed.form == Form::List {
      self.lists.remove(identity);
      self.lists_changed.insert(*identity);
    }
    let len = width(freed.len())?;
    self.content_bytes = self.content_bytes.saturating_sub(len);
    self.counters.freed = self.counters.freed.saturating_add(1);
    // Only a list's, a derived node's and a table's bytes are read: they name what is given back next.
    let named = matches!(freed.form, Form::List | Form::Derived | Form::Table);
    let bytes = self.freed_bytes(freed.kept, named);
    Ok(Some((bytes, freed.form)))
  }

  /// A freed entry's bytes where the cascade reads them (`named`), its storage window let go either way.
  fn freed_bytes(&mut self, kept: Kept, named: bool) -> Option<Box<[u8]>> {
    match kept {
      Kept::Here(bytes) => named.then_some(bytes),
      // Its bytes are the node's store's: nothing kept here to free or to give back.
      Kept::Away { .. } => None,
      Kept::Stored { window, .. } => {
        let bytes = if named {
          self.storage.read(window).map(|read| Box::from(&*read))
        } else {
          None
        };
        self.storage.release(window);
        bytes
      }
    }
  }

  /// The bytes of the content `identity` names: a window's, a list's identities, or a table's. Lists and tables are the
  /// store's own metadata and stay in its memory, so they are lent; an object's windows are read through
  /// [`ContentStore::windows`] and [`ContentStore::window_at`], which answer a `Cow` (A-727: a window kept as a sealed
  /// chunk of the shard's arena is copied out to be read).
  pub fn get(&self, identity: &ContentId) -> Option<&[u8]> {
    let identity = &self.resolve(identity);
    let held = self.entries.get(identity)?;
    self.note(identity, held);
    held.here()
  }

  /// The bytes of an immutable index table (`Form::Table`) named `identity`, read directly without
  /// consulting the multi-window `objects` map or polluting the evictable-window miss-ratio curve.
  pub fn get_table(&self, identity: &ContentId) -> Option<&[u8]> {
    let held = self.entries.get(identity)?;
    if held.form != Form::Table {
      return None;
    }
    let tick = self.reads.get().saturating_add(1);
    self.reads.set(tick);
    held.last_read.set(tick);
    held.here()
  }

  /// Lends `curve` to the store, every read noted in it until the next call, and gives back the curve it held: what a
  /// repository's step reads is that repository's working set (A-724 piece 2d, §4.17.5 "Learned demand"). The caller
  /// brackets a step with it, putting back what it took, so a step inside a step restores its outer curve.
  pub fn observe(&self, curve: Option<crate::mrc::Curve>) -> Option<crate::mrc::Curve> {
    match self.observing.try_borrow_mut() {
      Ok(mut slot) => core::mem::replace(&mut *slot, curve),
      // Borrowed only inside a read's note, which never calls this: the curve goes back to its caller unlent.
      Err(_) => curve,
    }
  }

  /// Marks the window `identity` names as held by a landed changeset on the node's store (A-724 piece 4): its owner
  /// calls this once the changeset carrying it is durable there, after which the window may be let go
  /// ([`ContentStore::let_go`]). Whether the store holds such a window.
  pub fn mark_landed(&mut self, identity: &ContentId) -> bool {
    let identity = self.resolve(identity);
    match self.entries.get_mut(&identity) {
      Some(held) if held.form == Form::Window => {
        held.landed = true;
        true
      }
      _ => false,
    }
  }

  /// Pins every window of the object `identity` names (its layout, let go or not) for an unlanded holder of it: an object
  /// a write kept that no landed changeset on the node's store holds yet (goal 93, main's ruling (B) of 2026-11-24: a
  /// landed segment's let-go took a window a later, unlanded revision of the same push shared by content, and that one's
  /// next reader found it away and asked a store that keeps no row of it). While pinned, no let-go takes the window,
  /// whatever its holders ([`LetGoRefused::Unlanded`]); its holder unpins it once it lands, or however its write ends
  /// ([`ContentStore::unpin_unlanded`]). The windows pinned.
  ///
  /// A window found let go as it is pinned is pinned all the same (a put brings it back with its count) and counted
  /// `pinned_away`: its unlanded holder's bytes were already gone, the fault the pin exists against.
  ///
  /// # Errors
  /// `NotHeld` where the store holds no such object or a window of it: nothing pinned. `CountExhausted` where a
  /// window's count would pass its width: nothing pinned.
  pub fn pin_unlanded(&mut self, identity: &ContentId) -> Result<usize, ContentRefused> {
    if !self.contains(identity) {
      return Err(ContentRefused::NotHeld);
    }
    let windows: Vec<ContentId> = self
      .object_layout(identity)
      .into_iter()
      .map(|(window, _)| self.resolve(&window))
      .collect();
    let mut refused = None;
    for window in &windows {
      match self.entries.get(window) {
        None => refused = Some(ContentRefused::NotHeld),
        Some(held) if held.unlanded == u32::MAX => {
          refused = refused.or(Some(ContentRefused::CountExhausted));
        }
        Some(_) => {}
      }
    }
    if let Some(refused) = refused {
      return Err(refused);
    }
    let mut pinned = 0usize;
    let mut away = 0u64;
    for window in &windows {
      if let Some(held) = self.entries.get_mut(window)
        && held.form == Form::Window
      {
        held.unlanded = held.unlanded.saturating_add(1);
        pinned = pinned.saturating_add(1);
        if matches!(held.kept, Kept::Away { .. }) {
          away = away.saturating_add(1);
        }
      }
    }
    self.counters.pinned_away = self.counters.pinned_away.saturating_add(away);
    Ok(pinned)
  }

  /// Unpins every window of the object `identity` names, once each, as [`ContentStore::pin_unlanded`] pinned them: its
  /// unlanded holder landed, or its write ended. A window no longer pinned may be let go again.
  ///
  /// Precondition: unpin before the holder releases the object. A pinned window freed (its last holder released) takes
  /// its count with it and a window put again starts at none, so an unpin after the release would find no count, or
  /// take a later pinner's.
  pub fn unpin_unlanded(&mut self, identity: &ContentId) {
    let windows: Vec<ContentId> = self
      .object_layout(identity)
      .into_iter()
      .map(|(window, _)| self.resolve(&window))
      .collect();
    for window in &windows {
      if let Some(held) = self.entries.get_mut(window)
        && held.form == Form::Window
      {
        held.unlanded = held.unlanded.saturating_sub(1);
      }
    }
  }

  /// Lets go the bytes of the window `identity` names, past its repository's memory grant (A-724 piece 4, §4.17.5
  /// "The cold trigger"): only a window a landed changeset holds ([`ContentStore::mark_landed`]) and one holder alone
  /// keeps, so content another repository holds is never let go here. Its entry stays (its holders, form and length),
  /// its bytes leave the window storage, and a read of it finds nothing until it is brought back
  /// ([`ContentStore::bring_back`], or a put of the same bytes). The bytes freed.
  ///
  /// # Errors
  /// [`LetGoRefused`] by kind, the store unchanged.
  pub fn let_go(&mut self, identity: &ContentId) -> Result<u64, LetGoRefused> {
    let (identity, window, len) = self.lettable(identity)?;
    Ok(self.released_away(identity, window, len))
  }

  /// Lets go again the window `at` names, brought back by a reader that had to read its object whole and was not its
  /// holder ([`ContentStore::aways_of`] before the put that brought it back, [`ContentStore::put_object_whole`]): at
  /// its own let-go number, so the reader leaves the store, and the image that carries the number, as it found them
  /// (A-767 C1; main's ruling of 2026-11-27 11:09, a recovery's remake of a git green's map). The bytes freed.
  ///
  /// # Errors
  /// As [`ContentStore::let_go`]; `Away` where another window holds the number now.
  pub fn let_go_again(&mut self, at: AwayAt) -> Result<u64, LetGoRefused> {
    if self.aways_by_number.contains_key(&at.number) {
      return Err(LetGoRefused::Away);
    }
    let (identity, window, len) = self.lettable(&at.identity)?;
    Ok(self.released_away_at(
      AwayAt {
        number: at.number,
        identity,
      },
      window,
      len,
    ))
  }

  /// The windows of the object `identity` names that the store holds let go, each at its let-go number, in the object's
  /// order: what a reader that brings them back to read the object whole notes first, to let each go again at the same
  /// number once it ends ([`ContentStore::let_go_again`]). None for an object held whole or not held.
  pub fn aways_of(&self, identity: &ContentId) -> Vec<AwayAt> {
    let mut aways = Vec::new();
    if !self.contains(identity) {
      return aways;
    }
    let mut walk = self.windows(identity);
    while let Some(window) = walk.next_window() {
      if let Some(Kept::Away { number, .. }) = self.entries.get(&window).map(|held| &held.kept) {
        aways.push(AwayAt {
          number: *number,
          identity: window,
        });
      }
    }
    aways
  }

  /// What [`ContentStore::let_go`] lets go of `identity`: the window's identity, where it is kept and its length;
  /// refused as it refuses.
  fn lettable(
    &mut self,
    identity: &ContentId,
  ) -> Result<(ContentId, StoredWindow, usize), LetGoRefused> {
    let identity = self.resolve(identity);
    let held = self
      .entries
      .get_mut(&identity)
      .ok_or(LetGoRefused::NotHeld)?;
    let (window, len) = match held.kept {
      Kept::Stored { window, len } if held.form == Form::Window => (window, len),
      Kept::Away { .. } => return Err(LetGoRefused::Away),
      _ => return Err(LetGoRefused::NotAWindow),
    };
    if !held.landed {
      return Err(LetGoRefused::NotLanded);
    }
    if len == 0 {
      return Err(LetGoRefused::Empty);
    }
    if held.unlanded > 0 {
      self.counters.kept_unlanded = self.counters.kept_unlanded.saturating_add(1);
      return Err(LetGoRefused::Unlanded);
    }
    if held.holders > 1 {
      return Err(LetGoRefused::Shared);
    }
    Ok((identity, window, len))
  }

  /// Lets go of the window `identity` names, marked landed ([`ContentStore::mark_landed`]: a landed changeset on the
  /// node's store holds its bytes), whatever its holders count, unless `pinned_by` names a holder of it that cannot bring
  /// it back by its own read path (main 01a20182's ruling of 2026-11-22 06:58: a landed window may go only where every
  /// holder of it can). What [`ContentStore::let_go`] refuses `Shared` this lets go: the holders are a landed push's own
  /// (its staged pack, its repository's pack), each a reader that brings the window back by its pack's identity. The
  /// store keeps no holder's kind, so its owner names the pinning one (a home, read by the window's identity alone, by
  /// where the identity's home is: `slates-server`'s homes), which holds across a restart. The bytes freed.
  ///
  /// # Errors
  /// `NotHeld`, `NotAWindow`, `Away`, `NotLanded` and `Empty` as [`ContentStore::let_go`]; `Pinned` naming the holder.
  pub fn let_go_landed(
    &mut self,
    identity: &ContentId,
    pinned_by: Option<&'static str>,
  ) -> Result<u64, LetGoRefused> {
    let (identity, window, len) = self.landed_lettable(identity, pinned_by)?;
    Ok(self.released_away(identity, window, len))
  }

  /// Lets go again the landed window `at` names at its own let-go number, by [`ContentStore::let_go_landed`]'s rule
  /// (whatever its holders, never one an unlanded object names or `pinned_by` names a pinning holder of): a warm
  /// restart's replay read a landed pack whose windows the image held let go, so it lets each go again where the image
  /// had it (A-923: the number is the Aways family's page coordinate; main 01a20182's ruling of 2026-11-27 17:22). The
  /// bytes freed.
  ///
  /// # Errors
  /// As [`ContentStore::let_go_landed`]; `Away` where another window holds the number now.
  pub fn let_go_landed_again(
    &mut self,
    at: AwayAt,
    pinned_by: Option<&'static str>,
  ) -> Result<u64, LetGoRefused> {
    if self.aways_by_number.contains_key(&at.number) {
      return Err(LetGoRefused::Away);
    }
    let (identity, window, len) = self.landed_lettable(&at.identity, pinned_by)?;
    Ok(self.released_away_at(
      AwayAt {
        number: at.number,
        identity,
      },
      window,
      len,
    ))
  }

  /// The landed window `identity` names, where [`ContentStore::let_go_landed`]'s rule lets it go: its identity, where
  /// it is kept and its length; the refusal otherwise.
  fn landed_lettable(
    &mut self,
    identity: &ContentId,
    pinned_by: Option<&'static str>,
  ) -> Result<(ContentId, StoredWindow, usize), LetGoRefused> {
    let identity = self.resolve(identity);
    let held = self
      .entries
      .get_mut(&identity)
      .ok_or(LetGoRefused::NotHeld)?;
    let (window, len) = match held.kept {
      Kept::Stored { window, len } if held.form == Form::Window => (window, len),
      Kept::Away { .. } => return Err(LetGoRefused::Away),
      _ => return Err(LetGoRefused::NotAWindow),
    };
    if !held.landed {
      return Err(LetGoRefused::NotLanded);
    }
    if len == 0 {
      return Err(LetGoRefused::Empty);
    }
    // Whatever its holders, never a window an unlanded object names (goal 93, main's ruling (B) of 2026-11-24).
    if held.unlanded > 0 {
      self.counters.kept_unlanded = self.counters.kept_unlanded.saturating_add(1);
      return Err(LetGoRefused::Unlanded);
    }
    if let Some(by) = pinned_by {
      return Err(LetGoRefused::Pinned { by });
    }
    Ok((identity, window, len))
  }

  /// Every window of the object `identity` names marked landed and let go ([`ContentStore::let_go_landed`]), each but
  /// those `pinned_by` names a pinning holder of and those an unlanded object names ([`ContentStore::pin_unlanded`]): the
  /// bytes freed and the windows kept.
  pub fn let_go_object_landed(
    &mut self,
    identity: &ContentId,
    pinned_by: &dyn Fn(&ContentId) -> Option<&'static str>,
  ) -> (u64, u64) {
    let (mut freed, mut pinned) = (0u64, 0u64);
    for window in self.object_windows(identity) {
      if !self.mark_landed(&window) {
        continue;
      }
      match self.let_go_landed(&window, pinned_by(&window)) {
        Ok(bytes) => freed = freed.saturating_add(bytes),
        Err(LetGoRefused::Pinned { .. } | LetGoRefused::Unlanded) => {
          pinned = pinned.saturating_add(1)
        }
        Err(_) => {}
      }
    }
    (freed, pinned)
  }

  /// The windows of the object `identity` names, in order: itself where it is one window.
  fn object_windows(&self, identity: &ContentId) -> Vec<ContentId> {
    let mut windows = Vec::new();
    let mut walk = self.windows(identity);
    while let Some(window) = walk.next_window() {
      windows.push(window);
    }
    windows
  }

  /// Marks the window `identity` (kept as `window`, `len` bytes) let go, its storage given back: the bytes freed.
  fn released_away(&mut self, identity: ContentId, window: StoredWindow, len: usize) -> u64 {
    let at = AwayAt {
      number: self.next_away,
      identity,
    };
    self.released_away_at(at, window, len)
  }

  /// [`ContentStore::released_away`] at the let-go number `at` names: the bytes freed.
  fn released_away_at(&mut self, at: AwayAt, window: StoredWindow, len: usize) -> u64 {
    let identity = at.identity;
    self.before_away_change(at);
    if let Some(held) = self.entries.get_mut(&identity) {
      held.kept = Kept::Away {
        len,
        number: at.number,
      };
      self.next_away = self.next_away.max(at.number.saturating_add(1));
      self.aways_by_number.insert(at.number, identity);
      self.away_changed.insert(at.number);
    }
    self.storage.release(window);
    let freed = u64::try_from(len).unwrap_or(u64::MAX);
    self.content_bytes = self.content_bytes.saturating_sub(freed);
    self.counters.let_go = self.counters.let_go.saturating_add(1);
    freed
  }

  /// Brings back a window let go, from `bytes` its reader read from the node's store (A-724 piece 4; the tools'
  /// read-through, w-git's and w-hg's): they must be the window's own, by its identity and length, and fit the budget.
  /// The window is stamped the store's newest read ([`ContentStore::last_read`]): brought back for a read in progress,
  /// it is the warmest, so the coldest-first let-go takes it last.
  ///
  /// # Errors
  /// `NotHeld` for a window not let go here or for bytes that are not its own (by identity or length); the budget's
  /// refusal past it, as a put's.
  pub fn bring_back(&mut self, identity: &ContentId, bytes: &[u8]) -> Result<(), ContentRefused> {
    let identity = self.resolve(identity);
    let (len, number) = match self.entries.get(&identity).map(|held| &held.kept) {
      Some(Kept::Away { len, number }) => (*len, *number),
      _ => return Err(ContentRefused::NotHeld),
    };
    if bytes.len() != len || ContentId::named(Form::Window, bytes) != identity {
      return Err(ContentRefused::NotHeld);
    }
    self.bring_back_checked(identity, (len, number), bytes)
  }

  /// [`ContentStore::bring_back`] for bytes already hashed inside `slates-vcs` ([`Hashed::of`] or
  /// [`HashedWindowBuilder::finish`]): checks length, away state, and exact plain-BLAKE3 identity
  /// equality without re-hashing `hashed.bytes()` on the owner shard.
  pub fn bring_back_hashed(
    &mut self,
    identity: &ContentId,
    hashed: Hashed<&[u8]>,
  ) -> Result<(), ContentRefused> {
    let resolved = self.resolve(identity);
    let (len, number) = match self.entries.get(&resolved).map(|held| &held.kept) {
      Some(Kept::Away { len, number }) => (*len, *number),
      _ => return Err(ContentRefused::NotHeld),
    };
    if hashed.bytes.len() != len || hashed.identity != resolved {
      return Err(ContentRefused::NotHeld);
    }
    self.bring_back_checked(resolved, (len, number), hashed.bytes)?;
    self.counters.hashed_bring_backs = self.counters.hashed_bring_backs.saturating_add(1);
    Ok(())
  }

  /// [`ContentStore::bring_back`] when `identity` was already computed as `ContentId::of(bytes)`
  /// inside `slates-vcs`: checks length, resolution, and away state without re-hashing `bytes`.
  fn bring_back_verified(
    &mut self,
    identity: &ContentId,
    bytes: &[u8],
  ) -> Result<(), ContentRefused> {
    let resolved = self.resolve(identity);
    if resolved != *identity {
      return Err(ContentRefused::NotHeld);
    }
    let (len, number) = match self.entries.get(&resolved).map(|held| &held.kept) {
      Some(Kept::Away { len, number }) => (*len, *number),
      _ => return Err(ContentRefused::NotHeld),
    };
    if bytes.len() != len {
      return Err(ContentRefused::NotHeld);
    }
    self.bring_back_checked(resolved, (len, number), bytes)
  }

  /// Inserts verified `bytes` back into storage for an away window `(len, number)`.
  fn bring_back_checked(
    &mut self,
    identity: ContentId,
    (len, number): (usize, u64),
    bytes: &[u8],
  ) -> Result<(), ContentRefused> {
    let need = width(len)?;
    self.admit(need, 0)?;
    let window = self.storage.put(bytes)?;
    self.storage.named(window, &identity);
    self.before_away_change(AwayAt { number, identity });
    // Brought back for a read in progress: the warmest of the store's content, never the coldest, so a let-go ordered
    // by last read (`vcs_share::read_backs`) takes the windows read before it first, not this one before its reader
    // reads it (git/git v2.0.0's clone thrash, 2026-11-28: the tick of the reader's miss, before its wait on the node's
    // store, was older than every read another reader made meanwhile). No read is noted in the curve: the reader's read
    // is.
    let tick = self.next_read_tick();
    if let Some(held) = self.entries.get_mut(&identity) {
      held.kept = Kept::Stored { window, len };
      held.last_read.set(tick);
    }
    self.aways_by_number.remove(&number);
    self.away_changed.insert(number);
    self.content_bytes = self.content_bytes.saturating_add(need);
    self.counters.brought_back = self.counters.brought_back.saturating_add(1);
    Ok(())
  }

  /// Marks every window of the object `identity` names landed and lets go each one it alone holds (A-767 C1 step 2b: a
  /// Mercurial import's file revisions, once the changeset carrying them is durable on the node's store): the bytes
  /// freed. A window another holder keeps stays, as [`ContentStore::let_go`] keeps it (`Shared`), and one let go already
  /// stays away; the object's lists stay, so its windows' identities and lengths are still its own and a reader brings
  /// it back by its bytes ([`ContentStore::bring_back_object`]).
  pub fn let_go_object(&mut self, identity: &ContentId) -> u64 {
    let mut windows = Vec::new();
    let mut walk = self.windows(identity);
    while let Some(window) = walk.next_window() {
      windows.push(window);
    }
    let mut freed = 0u64;
    for window in &windows {
      if self.mark_landed(window)
        && let Ok(bytes) = self.let_go(window)
      {
        freed = freed.saturating_add(bytes);
      }
    }
    freed
  }

  /// Brings back every window let go of the object `identity` names ([`ContentStore::put_object`]'s identity), from
  /// `bytes`, the object's whole bytes its reader read from the node's store (A-767 C1: a Mercurial push's work reading a
  /// text an import let go): they must be the object's own, by its identity; each window is checked and admitted as
  /// [`ContentStore::bring_back`] checks and admits one, and a window held already is passed over. How many came back.
  ///
  /// # Errors
  /// `NotHeld` for bytes that are not the object's; a window's refusal as [`ContentStore::bring_back`]'s, the windows
  /// before it brought back.
  pub fn bring_back_object(
    &mut self,
    identity: &ContentId,
    bytes: &[u8],
  ) -> Result<u64, ContentRefused> {
    if ContentId::of(bytes) != *identity {
      return Err(ContentRefused::NotHeld);
    }
    let mut back = 0u64;
    for piece in bytes.chunks(self.window.get()) {
      let window = ContentId::of(piece);
      if self.is_away(&window) {
        self.bring_back_verified(&window, piece)?;
        back = back.saturating_add(1);
      }
    }
    Ok(back)
  }

  /// Whether the window `identity` names was let go ([`ContentStore::let_go`]) and not brought back.
  pub fn is_away(&self, identity: &ContentId) -> bool {
    let identity = self.resolve(identity);
    matches!(
      self.entries.get(&identity).map(|held| &held.kept),
      Some(Kept::Away { .. })
    )
  }

  /// Whether any window of the object `identity` names is currently resident in storage and marked
  /// landed (i.e. was brought back from the node's store and can be let go again on idle).
  pub fn has_resident_landed_window(&self, identity: &ContentId) -> bool {
    let mut walk = self.windows(identity);
    while let Some(window) = walk.next_window() {
      let resolved = self.resolve(&window);
      if let Some(held) = self.entries.get(&resolved)
        && held.landed
        && matches!(held.kept, Kept::Stored { .. })
      {
        return true;
      }
    }
    false
  }

  /// The store's read count at the last read of the content `identity` names (0 for none since it was kept): the
  /// coldest of a repository's windows is the one with the least ([`ContentStore::let_go`]'s caller orders by it).
  pub fn last_read(&self, identity: &ContentId) -> Option<u64> {
    let identity = self.resolve(identity);
    self.entries.get(&identity).map(|held| held.last_read.get())
  }

  /// The store's read count advanced by one: the tick the newest read, or bring-back, is stamped with.
  fn next_read_tick(&self) -> u64 {
    let tick = self.reads.get().saturating_add(1);
    self.reads.set(tick);
    tick
  }

  /// One read of `held`, named `identity`, noted in the curve lent ([`ContentStore::observe`]): its key the identity's
  /// first eight bytes (uniform, BLAKE3's), its length the content's. Only evictable content windows (`Form::Window`)
  /// feed the miss-ratio curve (§4.17.5 "Learned demand"), because index tables, lists, and derived nodes are pinned
  /// store metadata that are never let go and would otherwise drown out window reuse distances.
  fn note(&self, identity: &ContentId, held: &Held) {
    held.last_read.set(self.next_read_tick());
    if held.form == Form::Window
      && let Ok(mut slot) = self.observing.try_borrow_mut()
      && let Some(curve) = slot.as_mut()
      && let Some(key) = identity.0.first_chunk::<{ size_of::<u64>() }>()
    {
      curve.read(
        u64::from_le_bytes(*key),
        u64::try_from(held.len()).unwrap_or(u64::MAX),
      );
    }
  }

  /// The bytes of the content `identity` names, whatever its form: a window's from the window storage (borrowed where
  /// it lends them, copied out where it cannot, A-727), a list's, table's or derived node's from the store's memory.
  pub fn bytes_of(&self, identity: &ContentId) -> Option<Cow<'_, [u8]>> {
    let identity = &self.resolve(identity);
    let held = self.entries.get(identity)?;
    self.note(identity, held);
    match &held.kept {
      Kept::Here(bytes) => Some(Cow::Borrowed(bytes)),
      Kept::Stored { window, .. } => self.storage.read(*window),
      Kept::Away { .. } => None,
    }
  }

  /// Lends `lent` to the window storage for one step (A-727): whether it took it ([`WindowStorage::lend_in`]). The
  /// lender hands it back with [`ContentStore::hand_back`] once the step ends.
  pub fn lend_in(&mut self, lent: &mut dyn std::any::Any) -> bool {
    self.storage.lend_in(lent)
  }

  /// Hands back what [`ContentStore::lend_in`] lent: whether the storage held one.
  pub fn hand_back(&mut self, lent: &mut dyn std::any::Any) -> bool {
    self.storage.hand_back(lent)
  }

  /// A store whose windows are kept by `storage` (A-727: the daemon's shard repository arena), otherwise as
  /// [`ContentStore::new`] makes one.
  ///
  /// # Errors
  /// As [`ContentStore::new`].
  pub fn with_storage(
    budget: u64,
    window: usize,
    storage: Box<dyn WindowStorage>,
  ) -> Result<ContentStore, ContentRefused> {
    let mut store = ContentStore::new(budget, window)?;
    store.storage = storage;
    // The windows the storage kept from before a restart (A-727 slice a3), held for no one until a holder puts them.
    for (identity, kept, len) in store.storage.restored() {
      let bytes = width(len)?;
      store.content_bytes = store
        .content_bytes
        .checked_add(bytes)
        .ok_or(ContentRefused::CountExhausted)?;
      store.entries.insert(
        identity,
        Held {
          kept: Kept::Stored { window: kept, len },
          form: Form::Window,
          holders: 0,
          landed: false,
          unlanded: 0,
          last_read: core::cell::Cell::new(0),
        },
      );
    }
    Ok(store)
  }

  /// Frees every window the storage kept from before a restart that no holder put again (A-727 slice a3): what the
  /// owner calls once the records are replayed, since a window no record names is held by no one. The count freed.
  pub fn release_unheld(&mut self) -> u64 {
    let unheld: Vec<ContentId> = self
      .entries
      .iter()
      .filter(|(_, held)| held.holders == 0)
      .map(|(identity, _)| *identity)
      .collect();
    let freed_before = self.counters.freed;
    for identity in unheld {
      // Held by no one: one count stands in for the holder it never had, so release frees it, and a list gives back
      // the windows it names (a3b), each freed with its last.
      if let Some(held) = self.entries.get_mut(&identity) {
        if held.holders != 0 {
          continue;
        }
        held.holders = 1;
      }
      let _ = self.release(&identity);
    }
    self.counters.freed.saturating_sub(freed_before)
  }

  /// The identities whose first eight bytes, read big-endian, lie in `lo..=hi`: one page of a shard image's paged
  /// families (A-870), in identity order.
  fn identities_in(lo: u64, hi: u64) -> core::ops::RangeInclusive<ContentId> {
    let mut first = [0u8; IDENTITY_BYTES];
    let mut last = [u8::MAX; IDENTITY_BYTES];
    first[..8].copy_from_slice(&lo.to_be_bytes());
    last[..8].copy_from_slice(&hi.to_be_bytes());
    ContentId(first)..=ContentId(last)
  }

  /// [`ContentStore::lists`] whose identities' first eight bytes lie in `lo..=hi` (A-870: one page of the shard image).
  pub fn lists_in(&self, lo: u64, hi: u64) -> impl Iterator<Item = (ContentId, &[u8])> + '_ {
    self
      .lists
      .range(Self::identities_in(lo, hi))
      .filter_map(|identity| {
        let held = self.entries.get(identity)?;
        Some((*identity, held.here()?))
      })
  }

  /// [`ContentStore::names`] whose identities' first eight bytes lie in `lo..=hi` (A-870).
  pub fn names_in(&self, lo: u64, hi: u64) -> impl Iterator<Item = (ContentId, ContentId)> + '_ {
    self
      .names
      .range(Self::identities_in(lo, hi))
      .filter_map(|identity| Some((*identity, *self.objects.get(identity)?)))
  }

  /// [`ContentStore::aways`] whose let-go numbers lie in `lo..=hi` (A-870; A-923), in their order.
  pub fn aways_in(&self, lo: u64, hi: u64) -> impl Iterator<Item = (AwayAt, u64)> + '_ {
    self
      .aways_by_number
      .range(lo..=hi)
      .filter_map(|(number, identity)| {
        let at = AwayAt {
          number: *number,
          identity: *identity,
        };
        Some((at, self.away_now(&at)?))
      })
  }

  /// The window `identity` let go, as the Aways family keys it ([`AwayAt`]): none where it is not let go.
  fn away_at(&self, identity: &ContentId) -> Option<AwayAt> {
    match self.entries.get(identity).map(|held| &held.kept) {
      Some(Kept::Away { number, .. }) => Some(AwayAt {
        number: *number,
        identity: *identity,
      }),
      _ => None,
    }
  }

  /// The list `identity` as [`ContentStore::lists_in`] reads it, its bytes copied: none where it is no list kept here.
  fn list_now(&self, identity: &ContentId) -> Option<Box<[u8]>> {
    self
      .entries
      .get(identity)
      .filter(|held| held.form == Form::List)
      .and_then(Held::here)
      .map(Box::from)
  }

  /// The window `at` names let go at its number, as [`ContentStore::aways_in`] reads it: its length, none where it is
  /// not let go or was let go at another number.
  fn away_now(&self, at: &AwayAt) -> Option<u64> {
    match self.entries.get(&at.identity).map(|held| &held.kept) {
      Some(Kept::Away { len, number }) if *number == at.number => {
        Some(u64::try_from(*len).unwrap_or(u64::MAX))
      }
      _ => None,
    }
  }

  /// Before the list `identity` is kept or freed: its value at the cut kept where its page is frozen (F2).
  fn before_list_change(&mut self, identity: ContentId) {
    let now = self.list_now(&identity);
    self.cut.lists.before(identity, || now, |bytes| bytes.len());
  }

  /// Before the name `identity` is made or dropped: its root at the cut kept where its page is frozen (F2).
  fn before_name_change(&mut self, identity: ContentId) {
    let now = self.objects.get(&identity).copied();
    self.cut.names.before(identity, || now, |_| IDENTITY_BYTES);
  }

  /// Before the window `at` names is let go at its number, brought back or freed: whether it was let go there at the
  /// cut, and its length, kept where its page is frozen (F2).
  fn before_away_change(&mut self, at: AwayAt) {
    let now = self.away_now(&at);
    self
      .cut
      .aways
      .before(at, || now, |_| core::mem::size_of::<u64>());
  }

  /// Freezes `family`'s coordinates `lo..=hi`, a page of the shard image's cut (A-870 piece 2, F2): an entry there
  /// keeps its value at the cut before it changes, until the page is thawed ([`ContentStore::thaw`]).
  pub fn freeze(&mut self, family: CutFamily, (lo, hi): (u64, u64)) {
    match family {
      CutFamily::Lists => self.cut.lists.freeze(lo, hi),
      CutFamily::Names => self.cut.names.freeze(lo, hi),
      CutFamily::Aways => self.cut.aways.freeze(lo, hi),
    }
  }

  /// Thaws `family`'s coordinates `lo..=hi`, a page of the cut now encoded: its pre-images dropped.
  pub fn thaw(&mut self, family: CutFamily, (lo, hi): (u64, u64)) {
    match family {
      CutFamily::Lists => self.cut.lists.thaw(lo, hi),
      CutFamily::Names => self.cut.names.thaw(lo, hi),
      CutFamily::Aways => self.cut.aways.thaw(lo, hi),
    }
  }

  /// The cut ended, its publication committed: every range thawed and pre-image dropped. How many were left (none
  /// where every page was thawed as it was encoded).
  pub fn end_cut(&mut self) -> usize {
    self
      .cut
      .lists
      .end()
      .saturating_add(self.cut.names.end())
      .saturating_add(self.cut.aways.end())
  }

  /// The pre-images kept since this was last asked, the counts started again.
  pub fn take_cut_counts(&mut self) -> PreimageCounts {
    self
      .cut
      .lists
      .take_counts()
      .and(self.cut.names.take_counts())
      .and(self.cut.aways.take_counts())
  }

  /// [`ContentStore::lists_in`] as at the cut: the lists now with their pre-images laid over them (F2), read until
  /// their bytes (each `head`, an identity and the list's) pass `cap`; where the read stopped short of the range, the
  /// coordinate it stopped at (`crate::preimage::Preimages::overlay_within`). `head` is what the page an entry is
  /// encoded into spends on it beyond its bytes: a read that left it out held more than its cap, 1.9 times it for the
  /// windows let go (A-923, main's ruling of 2026-11-25: a broken bound).
  pub fn lists_at_cut(&self, (lo, hi): (u64, u64), (cap, head): (usize, usize)) -> CutLists {
    self.cut.lists.overlay_within(
      (lo, hi),
      self
        .lists_in(lo, hi)
        .map(|(identity, bytes)| (identity, Box::from(bytes))),
      (cap, &|_, bytes| {
        head
          .saturating_add(IDENTITY_BYTES)
          .saturating_add(bytes.len())
      }),
    )
  }

  /// [`ContentStore::names_in`] as at the cut (F2), read until their bytes (each `head` and two identities) pass `cap`
  /// (`head` as [`ContentStore::lists_at_cut`]'s).
  pub fn names_at_cut(
    &self,
    (lo, hi): (u64, u64),
    (cap, head): (usize, usize),
  ) -> (Vec<(ContentId, ContentId)>, Option<u64>) {
    self.cut.names.overlay_within(
      (lo, hi),
      self.names_in(lo, hi),
      (cap, &|_, _| {
        head.saturating_add(IDENTITY_BYTES.saturating_mul(2))
      }),
    )
  }

  /// [`ContentStore::aways_in`] as at the cut (F2), read until their bytes (each `head` and [`AWAY_BYTES`]) pass `cap`
  /// (`head` as [`ContentStore::lists_at_cut`]'s).
  pub fn aways_at_cut(
    &self,
    (lo, hi): (u64, u64),
    (cap, head): (usize, usize),
  ) -> (Vec<(AwayAt, u64)>, Option<u64>) {
    self.cut.aways.overlay_within(
      (lo, hi),
      self.aways_in(lo, hi),
      (cap, &|_, _| head.saturating_add(AWAY_BYTES)),
    )
  }

  /// The lists the store keeps, each with its bytes (A-727 slice a3b): what the shard image carries whole beside the
  /// windows, so an object longer than a window is whole again after a restart before any record is replayed.
  pub fn lists(&self) -> impl Iterator<Item = (ContentId, &[u8])> + '_ {
    self.lists.iter().filter_map(|identity| {
      let held = self.entries.get(identity)?;
      Some((*identity, held.here()?))
    })
  }

  /// Each object longer than a window, by its identity, with the root this store cut it into (A-727 slice a3b).
  pub fn names(&self) -> impl Iterator<Item = (ContentId, ContentId)> + '_ {
    self
      .names
      .iter()
      .filter_map(|identity| Some((*identity, *self.objects.get(identity)?)))
  }

  /// The lists and names kept or let go since the owner last took them ([`ContentStore::clear_changes`]): each list
  /// with its bytes, none once freed; each name with its root, none once unnamed (A-727 slice a3b: a delta carries them).
  pub fn changes(&self) -> Changes<'_> {
    let lists = self
      .lists_changed
      .iter()
      .map(|identity| {
        let bytes = self
          .entries
          .get(identity)
          .filter(|held| held.form == Form::List)
          .and_then(Held::here);
        (*identity, bytes)
      })
      .collect();
    let names = self
      .names_changed
      .iter()
      .map(|identity| (*identity, self.objects.get(identity).copied()))
      .collect();
    (lists, names)
  }

  /// Forgets the changes a committed publication carried.
  pub fn clear_changes(&mut self) {
    self.lists_changed.clear();
    self.names_changed.clear();
    self.away_changed.clear();
  }

  /// Every window let go ([`ContentStore::let_go`]) and not brought back, with its length: what a shard image carries
  /// whole, so a restart keeps each as let go (A-767 C1 step 2b, main's ruling (a) of 2026-11-22 02:52).
  pub fn aways(&self) -> impl Iterator<Item = (AwayAt, u64)> + '_ {
    self.aways_in(0, u64::MAX)
  }

  /// The let-go numbers of the windows let go, brought back or freed since the owner last took the changes (A-923): the
  /// Aways family's coordinates a delta re-encodes the pages of.
  pub fn away_changes(&self) -> Vec<u64> {
    self.away_changed.iter().copied().collect()
  }

  /// Takes back the windows let go that a shard image carried ([`ContentStore::aways`]), before its lists
  /// ([`ContentStore::restore_nodes`], which hold the nodes they name): each an entry of no bytes and its length, landed,
  /// held by no one until a list or a row holds it again, read as nothing until brought back by its own bytes. One the
  /// store holds already, or of no length or past a window, is left out: the image recorded it, so the store never
  /// infers one (a window the image never named stays absent, a reader's typed `NotHeld`). Each keeps the let-go number
  /// the image recorded (A-923), so it lies where its page has it; one whose number another holds is left out too, and
  /// the next let-go takes a number past every one restored. The count left out.
  pub fn restore_away(&mut self, aways: Vec<(AwayAt, u64)>) -> u64 {
    let mut refused = 0u64;
    for (AwayAt { number, identity }, len) in aways {
      let len = usize::try_from(len)
        .ok()
        .filter(|len| *len > 0 && *len <= self.window.get());
      let Some(len) = len.filter(|_| {
        !self.entries.contains_key(&identity) && !self.aways_by_number.contains_key(&number)
      }) else {
        refused = refused.saturating_add(1);
        continue;
      };
      self.aways_by_number.insert(number, identity);
      self.next_away = self.next_away.max(number.saturating_add(1));
      self.entries.insert(
        identity,
        Held {
          kept: Kept::Away { len, number },
          form: Form::Window,
          holders: 0,
          landed: true,
          unlanded: 0,
          last_read: core::cell::Cell::new(0),
        },
      );
    }
    refused
  }
  /// Takes back the windows let go that an image written before A-923 carried, with no let-go number (main's ruling of
  /// 2026-11-25: a migration, read at restore alone): each as [`ContentStore::restore_away`] takes one, numbered after
  /// every away taken back so far in the order given, the image's, and noted changed at its number and at the
  /// coordinate its entry had (its identity's, the Aways family's before A-923), so the next publication writes it in
  /// the numbered form and removes the old entry's page. Refused away, a window brought back by bytes finds nothing to
  /// bring back, and a list naming it is refused, so a text read through either is lost (measured before this pass).
  /// After called with `restore_away`'s: the numbered come first. The count left out.
  pub fn restore_away_renumbered(&mut self, aways: Vec<(ContentId, u64)>) -> u64 {
    let mut refused = 0u64;
    for (identity, len) in aways {
      let at = AwayAt {
        number: self.next_away,
        identity,
      };
      if self.restore_away(vec![(at, len)]) > 0 {
        refused = refused.saturating_add(1);
        continue;
      }
      self.away_changed.insert(at.number);
      self
        .away_changed
        .insert(crate::preimage::Paged::coordinate(&identity));
    }
    refused
  }

  /// Takes back the lists and names a shard image carried (A-727 slice a3b), after the windows its storage restored
  /// ([`ContentStore::with_storage`]): each list held by no one until a holder puts or holds its object again, holding
  /// once each node it names, as it did; each name whose root the store holds. A list whose bytes are not its identity's
  /// or not a list's, or that names a node the store does not hold, and a name whose root it does not hold, are left
  /// out. The count left out.
  pub fn restore_nodes(
    &mut self,
    lists: Vec<(ContentId, Vec<u8>)>,
    names: Vec<(ContentId, ContentId)>,
  ) -> u64 {
    let mut refused = 0u64;
    let mut kept = Vec::new();
    for (identity, bytes) in lists {
      let whole = ContentId::named(Form::List, &bytes) == identity
        && bytes.len() % IDENTITY_BYTES == 0
        && !bytes.is_empty()
        && !self.entries.contains_key(&identity);
      if !whole {
        refused = refused.saturating_add(1);
        continue;
      }
      self.content_bytes = self
        .content_bytes
        .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
      self.entries.insert(
        identity,
        Held {
          kept: Kept::Here(bytes.into_boxed_slice()),
          form: Form::List,
          holders: 0,
          landed: false,
          unlanded: 0,
          last_read: core::cell::Cell::new(0),
        },
      );
      self.lists.insert(identity);
      kept.push(identity);
    }
    // Each list holds the nodes it names, once for each time it names them, as it did before the restart.
    for identity in kept {
      let named: Vec<ContentId> = self
        .entries
        .get(&identity)
        .and_then(Held::here)
        .map(|bytes| {
          bytes
            .as_chunks::<IDENTITY_BYTES>()
            .0
            .iter()
            .filter_map(|chunk| ContentId::from_slice(chunk))
            .collect()
        })
        .unwrap_or_default();
      for node in named {
        match self.entries.get_mut(&node) {
          Some(held) => held.holders = held.holders.saturating_add(1),
          None => refused = refused.saturating_add(1),
        }
      }
    }
    for (identity, root) in names {
      if self.entries.contains_key(&root) && !self.objects.contains_key(&identity) {
        self.objects.insert(identity, root);
        self.rooted.insert(root, identity);
        self.names.insert(identity);
      } else {
        refused = refused.saturating_add(1);
      }
    }
    refused
  }

  /// The storage the windows are kept in (A-727 slice a3: its owner images it).
  pub fn storage(&self) -> &dyn WindowStorage {
    &*self.storage
  }

  /// [`ContentStore::storage`], mutably.
  pub fn storage_mut(&mut self) -> &mut dyn WindowStorage {
    &mut *self.storage
  }

  /// The length in bytes of the content `identity` names, whatever its form, read without its bytes.
  pub fn len_of(&self, identity: &ContentId) -> Option<u64> {
    let identity = &self.resolve(identity);
    self
      .entries
      .get(identity)
      .and_then(|held| u64::try_from(held.len()).ok())
  }

  /// The bytes the store holds under the content `identity` names, its whole tree: each window and each list naming
  /// them, as held now (an object one window long, that window alone). What letting it go gives back where no other
  /// content shares a node of it; [`ContentStore::len_of`] is the root node's alone (main 01a20182's ruling of
  /// 2026-11-24: a git fragment kept as a tree was weighed at its root's length, a few dozen bytes).
  pub fn tree_bytes(&self, identity: &ContentId) -> u64 {
    let mut total = 0_u64;
    let mut pending = vec![self.resolve(identity)];
    while let Some(node) = pending.pop() {
      let Some(held) = self.entries.get(&node) else {
        continue;
      };
      total = total.saturating_add(u64::try_from(held.len()).unwrap_or(u64::MAX));
      if held.form == Form::List
        && let Some(list) = held.here()
      {
        pending.extend(
          list
            .as_chunks::<IDENTITY_BYTES>()
            .0
            .iter()
            .copied()
            .map(ContentId),
        );
      }
    }
    total
  }

  /// The form of the content `identity` names.
  pub fn form(&self, identity: &ContentId) -> Option<Form> {
    let identity = &self.resolve(identity);
    self.entries.get(identity).map(|held| held.form)
  }

  /// An object's windows in order, read from its root ([`ContentStore::put_object`]). Where the store no longer holds
  /// the tree whole, the walk yields a typed miss ([`WindowMiss`]) at the first window or list it cannot read, and
  /// nothing after (main's ruling of 2026-11-27): until then it ended early without a word, and a reader that did not
  /// hold the object's length against what it read took a short object for a whole one (the 57k hg push's intake hang,
  /// docs/bugs/2026-11-27-a-file-base-framed-without-its-let-go-block-was-asked-again-without-end.md).
  pub fn windows(&self, root: &ContentId) -> Windows<'_> {
    let root = &self.resolve(root);
    Windows {
      store: self,
      stack: Vec::new(),
      root: Some(*root),
      missed: false,
    }
  }

  /// The bytes of the object `identity` names (its whole length `len`) from `offset` to the end of the store's window
  /// holding `offset`: a read's next run (A-727; w-reaper's referenced files, A-645 P3; the svn reads), lent where the
  /// storage lends its window (a chunk in the clear: nothing copied, nothing allocated). None at or past `len`, for a
  /// length the store can tell is not the object's, or where the store does not hold the path down whole.
  pub fn run_at(&self, identity: &ContentId, len: u64, offset: u64) -> Option<Cow<'_, [u8]>> {
    if offset >= len {
      return None;
    }
    // `len` is the object's whole length, as its holder records it: the tree a window is found down is cut from it.
    // What the store can check of it, it does: an object of one window is that window, its length the window's; a
    // longer one is a tree, its length past one window. A wrong length would find another tree's windows: refused.
    let window = u64::try_from(self.window.get()).ok()?;
    let fits = match self.form(identity)? {
      Form::Window => self.len_of(identity) == Some(len),
      Form::List => len > window,
      Form::Table | Form::Derived => false,
    };
    if !fits {
      return None;
    }
    let index = offset.checked_div(window)?;
    let start = index.saturating_mul(window);
    let from = usize::try_from(offset.saturating_sub(start)).ok()?;
    match self.window_at(identity, len, index)? {
      Cow::Borrowed(bytes) => bytes.get(from..).map(Cow::Borrowed),
      Cow::Owned(bytes) => bytes.get(from..).map(|rest| Cow::Owned(rest.to_vec())),
    }
  }

  /// The window `index` of an object `len` bytes long whose root is `root` ([`ContentStore::put_object`]), read down
  /// the one list a level that names it (A-639): the object was cut into windows of this store's window and lists of
  /// its fanout, so the list naming window `index` at each level is that level's digit of `index` in the fanout's base.
  /// A reader that resumes at a window reads the lists above it alone, never the windows before it. `None` past the
  /// object's last window, or where the store does not hold the path down whole.
  pub fn window_at(&self, root: &ContentId, len: u64, index: u64) -> Option<Cow<'_, [u8]>> {
    self.window_at_in(root, len, (index, &()))
  }

  /// Copies `into.len()` bytes of window `index` of the object `root` (`len` bytes long) from `offset` in the window
  /// into `into`, its storage reading from `kept_in` where none is lent to it now (A-760: a named run read a slice a
  /// step, no more of the window copied). None past the window's bytes or for a window not held.
  pub fn window_range_in(
    &self,
    (root, len, index): (&ContentId, u64, u64),
    (offset, into): (usize, &mut [u8]),
    kept_in: &dyn std::any::Any,
  ) -> Option<()> {
    let root = &self.resolve(root);
    let window = u64::try_from(self.window.get()).ok()?;
    let fanout = u64::try_from(self.fanout.get()).ok()?;
    let windows = len.div_ceil(window).max(1);
    if index >= windows {
      return None;
    }
    let height = list_levels(windows, fanout)?;
    let identity = self.window_identity(root, (height, fanout), index)?;
    let held = self
      .entries
      .get(&identity)
      .filter(|held| held.form == Form::Window)?;
    self.note(&identity, held);
    match held_window(held) {
      Some(stored) => self.storage.read_range_in(stored, (offset, into), kept_in),
      None => {
        let here = held.here()?;
        into.copy_from_slice(here.get(offset..offset.checked_add(into.len())?)?);
        Some(())
      }
    }
  }

  /// [`ContentStore::window_at`], its storage reading from `kept_in` where none is lent to it now
  /// ([`WindowStorage::read_in`], A-760).
  pub fn window_at_in<'a>(
    &'a self,
    root: &ContentId,
    len: u64,
    (index, kept_in): (u64, &'a dyn std::any::Any),
  ) -> Option<Cow<'a, [u8]>> {
    let root = &self.resolve(root);
    let window = u64::try_from(self.window.get()).ok()?;
    let fanout = u64::try_from(self.fanout.get()).ok()?;
    let windows = len.div_ceil(window).max(1);
    if index >= windows {
      return None;
    }
    let height = list_levels(windows, fanout)?;
    let identity = self.window_identity(root, (height, fanout), index)?;
    let held = self
      .entries
      .get(&identity)
      .filter(|held| held.form == Form::Window)?;
    self.note(&identity, held);
    match held_window(held) {
      Some(window) => self.storage.read_in(window, kept_in),
      None => held.here().map(Cow::Borrowed),
    }
  }

  /// The window of the object `root` (`len` bytes long) that holds byte `offset`, where it is let go
  /// ([`ContentStore::let_go`]): its identity and its range in the object, for a reader that met it to have its bytes
  /// brought back ([`ContentStore::bring_back`]) before it reads on. `None` where that window is held, or the store does
  /// not hold the path down to it.
  pub fn away_window(
    &self,
    root: &ContentId,
    len: u64,
    offset: u64,
  ) -> Option<(ContentId, u64, u64)> {
    let root = &self.resolve(root);
    let window = u64::try_from(self.window.get()).ok()?;
    let fanout = u64::try_from(self.fanout.get()).ok()?;
    let windows = len.div_ceil(window).max(1);
    let index = offset.checked_div(window)?;
    if index >= windows {
      return None;
    }
    let height = list_levels(windows, fanout)?;
    let identity = self.window_identity(root, (height, fanout), index)?;
    let Kept::Away { len: away, .. } = self.entries.get(&identity)?.kept else {
      return None;
    };
    let start = index.checked_mul(window)?;
    Some((identity, start, u64::try_from(away).ok()?))
  }

  /// The number of the let-go that gave back the window holding byte `offset` of the object `root` names (`len` bytes
  /// long), where that window is let go. Each let-go numbers its window afresh (`next_away`), so a window brought back
  /// and let go again has a new number: a reader that met it once tells a second let-go from the same one met again
  /// (`slates_git::away`, the push readers' one rule: the same let-go twice with nothing brought back between ends the
  /// read typed). `None` where the window is held, or the store does not hold the path down to it.
  pub fn away_number(&self, root: &ContentId, len: u64, offset: u64) -> Option<u64> {
    let (identity, _, _) = self.away_window(root, len, offset)?;
    match self.entries.get(&identity)?.kept {
      Kept::Away { number, .. } => Some(number),
      _ => None,
    }
  }

  /// The window holding byte `offset` of the object `root` names (`len` bytes long), let go or held: its identity and its
  /// range in the object, for a reader that keeps it while it reads (A-760 (b) 4d). `None` past the object's end, or
  /// where the store does not hold the path down to it.
  pub fn window_holding(
    &self,
    root: &ContentId,
    len: u64,
    offset: u64,
  ) -> Option<(ContentId, u64, u64)> {
    let root = &self.resolve(root);
    let window = u64::try_from(self.window.get()).ok()?;
    let fanout = u64::try_from(self.fanout.get()).ok()?;
    let windows = len.div_ceil(window).max(1);
    let index = offset.checked_div(window)?;
    if index >= windows {
      return None;
    }
    let height = list_levels(windows, fanout)?;
    let identity = self.window_identity(root, (height, fanout), index)?;
    let start = index.checked_mul(window)?;
    Some((identity, start, len.saturating_sub(start).min(window)))
  }

  /// The identity (the plain BLAKE3 of its bytes) of the object this store keeps as `root`: the name the node's store
  /// keys it by. A root that is a window is its own identity.
  pub fn object_identity(&self, root: &ContentId) -> ContentId {
    self.rooted.get(root).copied().unwrap_or(*root)
  }

  /// The identity of window `index` under `root`, read down the one list a level of a tree `height` lists deep, each of
  /// `fanout` children: at each level the child is that level's digit of `index` in the fanout's base.
  fn window_identity(
    &self,
    root: &ContentId,
    (height, fanout): (u32, u64),
    index: u64,
  ) -> Option<ContentId> {
    let mut identity = *root;
    for level in (0..height).rev() {
      let span = fanout.checked_pow(level)?;
      let child = index.checked_div(span)?.checked_rem(fanout)?;
      let list = self
        .entries
        .get(&identity)
        .filter(|held| held.form == Form::List)?;
      let from = usize::try_from(child).ok()?.checked_mul(IDENTITY_BYTES)?;
      let to = from.checked_add(IDENTITY_BYTES)?;
      identity = list.here()?.get(from..to).and_then(ContentId::from_slice)?;
    }
    Some(identity)
  }

  /// An object's bytes, read whole from its root, or `None` when the store does not hold its tree whole.
  pub fn object_bytes(&self, root: &ContentId, len: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for window in self.windows(root) {
      bytes.extend_from_slice(&window.ok()?);
    }
    (u64::try_from(bytes.len()).ok()? == len).then_some(bytes)
  }

  /// Whether `identity` is a plain-BLAKE3 object identity in this store (either a named
  /// multi-window object or a held single window), never a raw `List`/`Table`/`Derived` key.
  fn is_plain_object_identity(&self, identity: &ContentId) -> bool {
    self.objects.contains_key(identity)
      || self
        .entries
        .get(identity)
        .is_some_and(|held| held.form == Form::Window)
  }

  /// Reads the whole object named by plain BLAKE3 `identity` (`len` bytes) together with its
  /// verified [`ContentId`] as [`Hashed<Vec<u8>>`], skipping any whole-object BLAKE3 re-hash.
  /// Returns `None` if `identity` is not a plain-BLAKE3 object identity held whole in this store
  /// or its length does not equal `len`.
  pub fn object_hashed(&self, identity: &ContentId, len: u64) -> Option<Hashed<Vec<u8>>> {
    if !self.is_plain_object_identity(identity) {
      return None;
    }
    let bytes = self.object_bytes(&self.resolve(identity), len)?;
    Some(Hashed {
      bytes,
      identity: *identity,
    })
  }

  /// Reads the whole object named by plain BLAKE3 `identity` (`len` bytes) together with its
  /// verified whole-object [`ContentId`] and every window's verified [`ContentId`] at this store's
  /// window size as [`HashedWindows`], skipping both whole-object and per-window BLAKE3 re-hashing
  /// when transferring the object to another shard on the same node.
  pub fn object_hashed_windows(&self, identity: &ContentId, len: u64) -> Option<HashedWindows> {
    if !self.is_plain_object_identity(identity) {
      return None;
    }
    let expected = usize::try_from(len).ok()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(expected).ok()?;
    let window_size = self.window.get();
    let mut window_ids = Vec::with_capacity(expected.div_ceil(window_size).max(1));
    let mut walk = self.windows(identity);
    while let Some(step) = walk.next_with_id() {
      let (window_id, piece) = step.ok()?;
      bytes.extend_from_slice(&piece);
      window_ids.push(window_id);
    }
    if bytes.len() != expected || window_ids.is_empty() {
      return None;
    }
    Some(HashedWindows {
      backing: WindowBacking::Contiguous(bytes),
      len: expected,
      identity: *identity,
      window: window_size,
      window_ids,
    })
  }

  /// The windows of the object `identity` names, in order, each with its offset in the object (itself at 0 where it is
  /// one window), let go or not: where a home that holds the object finds each window in the pack it landed in (goal 93
  /// item 2b(b)).
  pub fn object_layout(&self, identity: &ContentId) -> Vec<(ContentId, u64)> {
    let mut offset = 0u64;
    self
      .object_windows(identity)
      .into_iter()
      .map(|window| {
        let at = offset;
        offset = offset.saturating_add(self.len_of(&window).unwrap_or(0));
        (window, at)
      })
      .collect()
  }

  /// Whether the store holds the object `identity` names whole in memory: held, and none of its windows let go
  /// ([`ContentStore::let_go`]). A reader that needs its bytes and finds it not whole reads it again from where it was
  /// landed, and its put brings the windows let go back.
  ///
  /// Its windows are walked in place, none collected: a look allocates nothing for an object of one window, and only its
  /// walk's list stack for a longer one (main's churn of hg's 57k push at e51d998bf: 1.27 GB of window lists under this
  /// look, one a call; `push_heap`'s `a_holds_whole_look_allocates_nothing`: 128 B a look before).
  pub fn holds_whole(&self, identity: &ContentId) -> bool {
    if !self.contains(identity) {
      return false;
    }
    let mut walk = self.windows(identity);
    while let Some(window) = walk.next_window() {
      if self.is_away(&window) {
        return false;
      }
    }
    true
  }

  /// Whether the store holds the content `identity` names.
  pub fn contains(&self, identity: &ContentId) -> bool {
    let identity = &self.resolve(identity);
    self.entries.contains_key(identity)
  }

  /// The holders of the content `identity` names: zero when the store holds none.
  pub fn holders(&self, identity: &ContentId) -> u64 {
    let identity = &self.resolve(identity);
    self.entries.get(identity).map_or(0, |held| held.holders)
  }

  /// The contents held.
  pub fn len(&self) -> usize {
    self.entries.len()
  }

  /// Whether the store holds no content.
  pub fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// Every content's identity, in no set order.
  pub fn identities(&self) -> impl Iterator<Item = &ContentId> + '_ {
    self.entries.keys()
  }

  /// Counts `bytes` a structure beside the store keeps against the budget.
  pub fn charge(&mut self, bytes: u64) -> Result<(), ContentRefused> {
    self.admit(bytes, 0)?;
    self.charged_bytes = self
      .charged_bytes
      .checked_add(bytes)
      .ok_or(ContentRefused::CountExhausted)?;
    Ok(())
  }

  /// Gives back `bytes` an earlier [`ContentStore::charge`] counted.
  pub fn discharge(&mut self, bytes: u64) -> Result<(), ContentRefused> {
    self.charged_bytes = self
      .charged_bytes
      .checked_sub(bytes)
      .ok_or(ContentRefused::NotCharged)?;
    Ok(())
  }

  /// The bytes charged now.
  pub fn charged(&self) -> u64 {
    self.charged_bytes
  }

  /// What the store holds, by where its bytes are and what they are (the memory status's gauges, main's ruling of
  /// 2026-11-22 03:46): a walk of every entry, so only a memory status asks.
  pub fn census(&self) -> ContentCensus {
    let mut census = ContentCensus {
      objects: u64::try_from(self.objects.len()).unwrap_or(u64::MAX),
      used: self.used(),
      charged: self.charged_bytes,
      ..ContentCensus::default()
    };
    for held in self.entries.values() {
      if held.unlanded > 0 {
        census.pinned_unlanded = census.pinned_unlanded.saturating_add(1);
      }
      let len = u64::try_from(held.len()).unwrap_or(u64::MAX);
      let (count, bytes) = match (&held.kept, held.form) {
        (Kept::Away { .. }, _) => (&mut census.away, &mut census.away_bytes),
        (Kept::Stored { .. }, _) => (&mut census.stored, &mut census.stored_bytes),
        (Kept::Here(_), Form::Window) => (&mut census.here_windows, &mut census.here_window_bytes),
        (Kept::Here(_), Form::List) => (&mut census.lists, &mut census.list_bytes),
        (Kept::Here(_), Form::Table) => (&mut census.tables, &mut census.table_bytes),
        (Kept::Here(_), Form::Derived) => (&mut census.derived, &mut census.derived_bytes),
      };
      *count = count.saturating_add(1);
      *bytes = bytes.saturating_add(len);
    }
    census
  }

  /// What the store has done.
  pub fn counters(&self) -> ContentCounters {
    self.counters
  }

  /// The reads so far of a content whose name the store keeps, each a content's bytes or a window of an object, let go
  /// or not (a let-go window's read finds no bytes): the clock its coldest windows are found by. A read of a name it
  /// does not keep is not counted.
  pub fn reads(&self) -> u64 {
    self.reads.get()
  }
}

/// The contents a freed content of `form` held, which freeing it gives back: a list's identities, a derived node's
/// names. A window names nothing, and a table's rows are given back by the index that freed it ([`crate::index`]).
fn given_back(form: Form, bytes: &[u8], named: &mut Vec<ContentId>) {
  match form {
    Form::List => named.extend(
      bytes
        .as_chunks::<IDENTITY_BYTES>()
        .0
        .iter()
        .copied()
        .map(ContentId),
    ),
    Form::Derived => named.extend(
      DerivedNode::open(bytes)
        .into_iter()
        .flat_map(|node| node.names()),
    ),
    Form::Window | Form::Table => {}
  }
}

/// A derived node's bytes ([`Form::Derived`]): the count of the contents it names (four bytes, little-endian), their
/// identities, then the payload. `None` when there are more names than the count holds.
pub fn encode_derived(names: &[ContentId], payload: &[u8]) -> Option<Vec<u8>> {
  let count = u32::try_from(names.len()).ok()?;
  let len = names
    .len()
    .checked_mul(IDENTITY_BYTES)?
    .checked_add(NAMES_COUNT_BYTES)?
    .checked_add(payload.len())?;
  let mut bytes = Vec::with_capacity(len);
  bytes.extend_from_slice(&count.to_le_bytes());
  for name in names {
    bytes.extend_from_slice(&name.0);
  }
  bytes.extend_from_slice(payload);
  Some(bytes)
}

/// A derived node read in place from its bytes ([`encode_derived`]): the contents it names, in order, and its type's
/// payload.
#[derive(Clone, Copy, Debug)]
pub struct DerivedNode<'a> {
  names: &'a [[u8; IDENTITY_BYTES]],
  payload: &'a [u8],
}

impl<'a> DerivedNode<'a> {
  /// The node `bytes` hold, or `None` when they are not a node's: shorter than a count, or than the names it counts.
  pub fn open(bytes: &'a [u8]) -> Option<DerivedNode<'a>> {
    let (count, rest) = bytes.split_first_chunk::<NAMES_COUNT_BYTES>()?;
    let count = usize::try_from(u32::from_le_bytes(*count)).ok()?;
    let (names, payload) = rest.split_at_checked(count.checked_mul(IDENTITY_BYTES)?)?;
    Some(DerivedNode {
      names: names.as_chunks::<IDENTITY_BYTES>().0,
      payload,
    })
  }

  /// The contents it names.
  pub fn len(&self) -> usize {
    self.names.len()
  }

  /// Whether it names no content.
  pub fn is_empty(&self) -> bool {
    self.names.is_empty()
  }

  /// The content it names at `at`.
  pub fn name(&self, at: usize) -> Option<ContentId> {
    self.names.get(at).copied().map(ContentId)
  }

  /// The contents it names, in order.
  pub fn names(&self) -> impl Iterator<Item = ContentId> + use<'a> {
    self.names.iter().copied().map(ContentId)
  }

  /// Its type's payload.
  pub fn payload(&self) -> &'a [u8] {
    self.payload
  }
}

/// Why an object's window could not be read ([`ContentStore::windows`]): a typed miss, never a short object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMiss {
  /// The window was let go ([`ContentStore::let_go`]) and not brought back: its bytes are the node's store's to give.
  Away(ContentId),
  /// The store holds no entry for this node of the tree, or could not read it.
  Unread(ContentId),
}

impl WindowMiss {
  /// The node of the tree that could not be read.
  pub fn identity(&self) -> ContentId {
    match self {
      WindowMiss::Away(identity) | WindowMiss::Unread(identity) => *identity,
    }
  }
}

/// An object's windows in order ([`ContentStore::windows`]), or a typed miss at the first it cannot read.
#[derive(Debug)]
pub struct Windows<'s> {
  store: &'s ContentStore,
  /// The lists being read, each with the offset of the next identity it names.
  stack: Vec<(&'s [u8], usize)>,
  /// The root, until it is read.
  root: Option<ContentId>,
  /// Whether a miss was yielded: nothing is read after it.
  missed: bool,
}

impl Windows<'_> {
  /// The next identity to read: the root first, then the top list's next one; `None` once every list is read.
  fn next_identity(&mut self) -> Option<ContentId> {
    if let Some(root) = self.root.take() {
      return Some(root);
    }
    loop {
      let (list, at) = self.stack.last_mut()?;
      let end = at.checked_add(IDENTITY_BYTES)?;
      if let Some(identity) = list.get(*at..end).and_then(ContentId::from_slice) {
        *at = end;
        return Some(identity);
      }
      self.stack.pop();
    }
  }

  /// The next window's identity, its lists walked through and none read: what [`ContentStore::let_go_object`] lets
  /// go; `None` once every list is read, or at a content the store does not hold.
  fn next_window(&mut self) -> Option<ContentId> {
    loop {
      let identity = self.next_identity()?;
      let held = self.store.entries.get(&identity)?;
      if held.form != Form::List {
        return Some(identity);
      }
      self.stack.push((held.here()?, 0));
    }
  }
}

impl<'s> Iterator for Windows<'s> {
  type Item = Result<Cow<'s, [u8]>, WindowMiss>;

  fn next(&mut self) -> Option<Result<Cow<'s, [u8]>, WindowMiss>> {
    if self.missed {
      return None;
    }
    let read = self.read_next()?;
    self.missed = read.is_err();
    Some(read)
  }
}

/// One window yielded by [`Windows`] together with its verified window identity.
type WindowWithId<'s> = Result<(ContentId, Cow<'s, [u8]>), WindowMiss>;

impl<'s> Windows<'s> {
  /// The next window's identity and bytes, or the miss at the first node of the tree it cannot read;
  /// none once every list is read or after a miss.
  fn next_with_id(&mut self) -> Option<WindowWithId<'s>> {
    if self.missed {
      return None;
    }
    let read = self.read_next_with_id()?;
    self.missed = read.is_err();
    Some(read)
  }

  /// The next window's bytes, or the miss at the first node of the tree it cannot read; none once every list is read.
  fn read_next(&mut self) -> Option<Result<Cow<'s, [u8]>, WindowMiss>> {
    self
      .read_next_with_id()
      .map(|res| res.map(|(_, bytes)| bytes))
  }

  /// The next window's `(identity, bytes)`, or the miss at the first unreadable node.
  fn read_next_with_id(&mut self) -> Option<WindowWithId<'s>> {
    loop {
      let identity = self.next_identity()?;
      let Some(held) = self.store.entries.get(&identity) else {
        return Some(Err(WindowMiss::Unread(identity)));
      };
      if held.form != Form::List {
        let piece = match &held.kept {
          Kept::Here(bytes) => Ok(Cow::Borrowed(&**bytes)),
          Kept::Stored { window, .. } => self
            .store
            .storage
            .read(*window)
            .ok_or(WindowMiss::Unread(identity)),
          Kept::Away { .. } => Err(WindowMiss::Away(identity)),
        };
        return Some(piece.map(|bytes| (identity, bytes)));
      }
      let Some(list) = held.here() else {
        return Some(Err(WindowMiss::Unread(identity)));
      };
      self.stack.push((list, 0));
    }
  }
}

/// How many levels of lists sit above `windows` windows, each list naming `fanout` children: none for one window.
fn list_levels(windows: u64, fanout: u64) -> Option<u32> {
  let mut height = 0_u32;
  let mut nodes = windows;
  while nodes > 1 {
    nodes = nodes.div_ceil(fanout);
    height = height.checked_add(1)?;
  }
  Some(height)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The window the store tests cut at: two identities, so every list names at most two and trees grow tall quickly.
  const NARROW: usize = 2 * IDENTITY_BYTES;

  /// Three puts of `bytes` and one of other bytes: the repeated bytes one content, held three times, stored once.
  fn put_three_times(store: &mut ContentStore, bytes: &[u8]) -> ContentId {
    let first = store.put(bytes).unwrap();
    let again = store.put(bytes).unwrap();
    let third = store.put(bytes).unwrap();
    let other = store.put(b"other").unwrap();
    assert_eq!((first, first), (again, third));
    assert_ne!(first, other);
    assert_eq!((store.len(), store.holders(&first)), (2, 3));
    assert_eq!(store.used(), 13 + 5);
    assert_eq!(
      (store.counters().deduplicated, store.counters().stored),
      (2, 2)
    );
    first
  }

  /// A-581, §4.17.1 "Objects" item 1. Do: put the same bytes three times and other bytes once, then release the first
  /// three times. Expect: one content for the repeated bytes with three holders and its bytes counted once, two
  /// deduplicated puts counted, and the content freed only with its third release, answered freed then.
  #[test]
  fn the_same_bytes_put_three_times_are_one_content_freed_with_its_last_holder() {
    let mut store = ContentStore::new(1 << 20, 1 << 10).unwrap();
    let bytes: &[u8] = b"fn main() {}\n";
    let first = put_three_times(&mut store, bytes);
    assert_eq!(store.release(&first).unwrap(), Freed::Held);
    assert_eq!(store.release(&first).unwrap(), Freed::Held);
    assert_eq!(store.bytes_of(&first).as_deref(), Some(bytes));
    assert_eq!(
      store.release(&first).unwrap(),
      Freed::Gone,
      "freed with its last holder"
    );
    assert!(!store.contains(&first));
    assert_eq!(store.used(), 5);
    assert_eq!(store.release(&first), Err(ContentRefused::NotHeld));
  }

  /// A full budget: eight bytes held twice and two charged, nothing left.
  fn full_store() -> (ContentStore, ContentId) {
    let mut store = ContentStore::new(10, NARROW).unwrap();
    let eight = store.put(b"12345678").unwrap();
    let past = Err(ContentRefused::OverBudget { need: 3, room: 2 });
    assert_eq!(store.put(b"abc").map(drop), past);
    assert_eq!(store.charge(3), past);
    assert_eq!((store.len(), store.used()), (1, 8));
    assert_eq!(store.put(b"12345678"), Ok(eight));
    assert_eq!(store.holders(&eight), 2);
    store.charge(2).unwrap();
    assert_eq!(store.room(), 0);
    (store, eight)
  }

  /// A-581. Do: fill a budget, then put past it, charge past it, and lower it under what is held. Expect: each refusal
  /// names the need and the room and changes nothing; a repeated put still counts a holder (it needs no bytes); a
  /// lowered budget drops nothing and refuses new bytes until a release makes room.
  #[test]
  fn a_put_or_a_charge_past_the_budget_is_refused_and_changes_nothing() {
    let (mut store, eight) = full_store();
    store.set_budget(4);
    assert_eq!(store.bytes_of(&eight).as_deref(), Some(&b"12345678"[..]));
    assert_eq!(
      store.put(b"x"),
      Err(ContentRefused::OverBudget { need: 1, room: 0 })
    );
    store.discharge(2).unwrap();
    assert_eq!(store.discharge(1), Err(ContentRefused::NotCharged));
    store.release(&eight).unwrap();
    store.release(&eight).unwrap();
    assert_eq!(store.used(), 0);
    assert!(store.put(b"x").is_ok());
  }

  /// The guard on room asked inside a lend (main 01a20182's ruling of 2026-11-23 21:30). Do: set a budget out of reach
  /// with room left; put new bytes, charge, put bytes held already, release; set the budget again and put. Expect: the
  /// put and the charge refused `OutOfReach` with their need, whatever room is left, nothing changed; the put of held
  /// bytes (it needs none) and the release go on; once the budget is set again the put is taken.
  #[test]
  fn a_budget_out_of_reach_refuses_every_byte_by_its_own_kind_until_it_is_set_again() {
    let mut store = ContentStore::new(64, NARROW).unwrap();
    let held = store.put(b"held").unwrap();
    store.set_budget_out_of_reach(64);
    assert!(store.room() > 3, "room left, so the kind alone refuses");
    assert_eq!(
      store.put(b"new"),
      Err(ContentRefused::OutOfReach { need: 3 })
    );
    assert_eq!(store.charge(1), Err(ContentRefused::OutOfReach { need: 1 }));
    assert_eq!((store.len(), store.used()), (1, 4));
    assert_eq!(store.put(b"held"), Ok(held));
    assert_eq!(store.release(&held), Ok(Freed::Held));
    store.set_budget(64);
    assert!(store.put(b"new").is_ok());
  }

  /// Five windows of `NARROW` bytes, the first and the third equal, and a short sixth: an object two levels of lists
  /// tall under the narrow window.
  fn six_windows() -> Vec<u8> {
    let mut bytes = Vec::new();
    for fill in *b"abacd" {
      bytes.extend(std::iter::repeat_n(fill, NARROW));
    }
    bytes.extend_from_slice(b"tail");
    bytes
  }

  /// An object of `six_windows` put and checked: its windows named by plain BLAKE3, the repeated one held twice by its
  /// list, three levels of lists, nothing longer than the window, its bytes read back. Its root.
  fn put_six_windows(store: &mut ContentStore, bytes: &[u8]) -> ContentId {
    let root = store.put_object(bytes).unwrap();
    assert_eq!(root, store.object_id(bytes));
    // The identity rule: the object's identity is the BLAKE3 of its bytes; its root, a list, is the store's own.
    assert_eq!(root, ContentId::of(bytes));
    assert_eq!(store.form(&root), Some(Form::List));
    let windows: Vec<&[u8]> = bytes.chunks(NARROW).collect();
    assert_eq!(store.holders(&ContentId::of(windows[0])), 2);
    assert!(
      windows
        .iter()
        .all(|window| store.form(&ContentId::of(window)) == Some(Form::Window))
    );
    // Five distinct windows, three lists over six identities, two over three, one root.
    assert_eq!((store.len(), store.counters().lists), (5 + 3 + 2 + 1, 6));
    assert!(
      store
        .identities()
        .all(|id| store.bytes_of(id).unwrap().len() <= NARROW)
    );
    let len = u64::try_from(bytes.len()).unwrap();
    assert_eq!(store.object_bytes(&root, len).as_deref(), Some(bytes));
    root
  }

  /// A-581, §4.17.1 "Objects" item 1, D-6. Do: put an object of six windows, the first and third equal, under a window
  /// of two identities; read it back; put one of its windows alone; release everything. Expect: its windows are the
  /// plain BLAKE3 of each window of its bytes, cut at `0, w, 2w, …`, the repeated window kept once and held twice by its
  /// list; three levels of lists up to one root, which is no window's identity; the bytes read back whole, and not under
  /// another length; the window put alone is the object's own content (deduplicated, held once more); no content longer
  /// than the window; and an empty store once the object and the window are released.
  #[test]
  fn an_object_longer_than_a_window_is_held_as_its_windows_once_each() {
    let mut store = ContentStore::new(1 << 20, NARROW).unwrap();
    let bytes = six_windows();
    let root = put_six_windows(&mut store, &bytes);
    let len = u64::try_from(bytes.len()).unwrap();
    assert_eq!(store.object_bytes(&root, len + 1), None);
    let fourth = &bytes[3 * NARROW..4 * NARROW];
    let deduplicated = store.counters().deduplicated;
    assert_eq!(store.put(fourth).unwrap(), ContentId::of(fourth));
    assert_eq!(store.counters().deduplicated, deduplicated + 1);
    assert_eq!(store.holders(&ContentId::of(fourth)), 2);
    store.release(&root).unwrap();
    assert_eq!(store.len(), 1);
    assert_eq!(
      store.bytes_of(&ContentId::of(fourth)).as_deref(),
      Some(fourth)
    );
    store.release(&ContentId::of(fourth)).unwrap();
    assert!(store.is_empty() && store.used() == 0);
  }

  /// A-581, §4.2. Do: put a long object twice, then a long object into a budget one byte short of its tree, and bytes
  /// past the window through `put`, and make a store whose window holds no list of two. Expect: the second put of the
  /// object holds its root once more and nothing else; the short budget refuses the whole tree with nothing stored;
  /// `put` refuses bytes past the window by kind; the narrow window is refused by kind.
  #[test]
  fn an_objects_tree_is_admitted_whole_or_not_at_all() {
    let bytes = six_windows();
    let mut roomy = ContentStore::new(1 << 20, NARROW).unwrap();
    let root = roomy.put_object(&bytes).unwrap();
    let (len, used) = (roomy.len(), roomy.used());
    assert_eq!(roomy.put_object(&bytes).unwrap(), root);
    assert_eq!(
      (roomy.len(), roomy.used(), roomy.holders(&root)),
      (len, used, 2)
    );
    let mut short = ContentStore::new(used - 1, NARROW).unwrap();
    assert_eq!(
      short.put_object(&bytes),
      Err(ContentRefused::OverBudget {
        need: used,
        room: used - 1
      })
    );
    assert!(short.is_empty());
    assert_eq!(
      short.put(&bytes[..NARROW + 1]),
      Err(ContentRefused::PastWindow {
        len: u64::try_from(NARROW + 1).unwrap(),
        window: u64::try_from(NARROW).unwrap()
      })
    );
    assert_eq!(
      ContentStore::new(1, NARROW - 1).unwrap_err(),
      ContentRefused::WindowTooSmall {
        window: u64::try_from(NARROW - 1).unwrap()
      }
    );
  }

  /// A-581. Do: put, as an object, the very bytes of a list the store holds, and as a table the same bytes. Expect:
  /// neither is taken for the list: each has an identity of its own, the window reads back as the bytes sent, and
  /// releasing it frees it alone, leaving the list's object whole.
  #[test]
  fn bytes_that_spell_a_list_or_a_table_are_a_content_of_their_own() {
    let mut store = ContentStore::new(1 << 20, NARROW).unwrap();
    let bytes = six_windows();
    let root = store.put_object(&bytes).unwrap();
    let list = store.get(&root).unwrap().to_vec();
    let spelled = store.put(&list).unwrap();
    assert_ne!(spelled, root);
    assert_eq!(store.form(&spelled), Some(Form::Window));
    assert_eq!(
      store.object_bytes(&spelled, 64).as_deref(),
      Some(list.as_slice())
    );
    let table = store.put_tables(&[list.as_slice()], 0, 0).unwrap();
    assert!(table[0].fresh && table[0].identity != spelled && table[0].identity != root);
    store.release(&spelled).unwrap();
    let len = u64::try_from(bytes.len()).unwrap();
    assert_eq!(store.object_bytes(&root, len), Some(bytes));
    store.release(&table[0].identity).unwrap();
    store.release(&root).unwrap();
    assert!(store.is_empty());
  }

  /// A-581. Do: put three tables in place of a charge, one of them twice in the batch, then put a batch whose room is
  /// one byte short, a batch with a table past the window, and a discharge past the charge. Expect: the first batch
  /// stores two contents, holds the repeated table twice and swaps the charge; each refused batch changes nothing.
  #[test]
  fn tables_are_put_as_one_step_in_place_of_a_charge() {
    let mut store = ContentStore::new(100, NARROW).unwrap();
    store.charge(40).unwrap();
    let (a, b) = (vec![1_u8; 20], vec![2_u8; 30]);
    let stored = store
      .put_tables(&[a.as_slice(), b.as_slice(), a.as_slice()], 40, 5)
      .unwrap();
    assert_eq!(
      stored.iter().map(|put| put.fresh).collect::<Vec<_>>(),
      vec![true, true, false]
    );
    assert_eq!(store.holders(&stored[0].identity), 2);
    assert_eq!((store.used(), store.charged()), (55, 5));
    let before = (store.len(), store.used(), store.charged());
    assert_eq!(
      store.put_tables(&[&[3_u8; 41]], 0, 5),
      Err(ContentRefused::OverBudget { need: 46, room: 45 })
    );
    assert!(matches!(
      store.put_tables(&[&[4_u8; NARROW + 1]], 0, 0),
      Err(ContentRefused::PastWindow { .. })
    ));
    assert_eq!(store.put_tables(&[], 6, 0), Err(ContentRefused::NotCharged));
    assert_eq!((store.len(), store.used(), store.charged()), before);
  }

  /// A-639 (a stream resumes an object at a window). Do: keep objects from empty to tens of windows long under a narrow
  /// window, whose lists of two grow tall trees, and a wider one; read each window by its index. Expect: every window
  /// the in-order walk yields, at its index; nothing past the last; nothing for an object the store never held.
  #[test]
  fn a_window_read_by_its_index_is_the_walks_window() {
    for window in [NARROW, 3 * IDENTITY_BYTES] {
      let mut store = ContentStore::new(1 << 24, window).unwrap();
      for len in [
        0,
        1,
        window - 1,
        window,
        window + 1,
        7 * window + 3,
        33 * window,
      ] {
        let bytes: Vec<u8> = (0..len).map(|at| u8::try_from(at % 251).unwrap()).collect();
        let root = store.put_object(&bytes).unwrap();
        let walked: Vec<std::borrow::Cow<'_, [u8]>> =
          store.windows(&root).collect::<Result<_, _>>().unwrap();
        let whole = u64::try_from(len).unwrap();
        for (index, expected) in walked.iter().enumerate() {
          let at = u64::try_from(index).unwrap();
          assert_eq!(
            store.window_at(&root, whole, at),
            Some(expected.clone()),
            "{len} {index}"
          );
        }
        let past = u64::try_from(walked.len()).unwrap();
        assert_eq!(store.window_at(&root, whole, past), None);
      }
      let never = ContentId::of(b"never kept");
      assert_eq!(store.window_at(&never, 10, 0), None);
    }
  }
  /// A storage that never lends: every read is a copy, as the daemon's arena storage reads a sealed chunk (A-727).
  #[derive(Debug, Default)]
  struct CopyingWindows {
    inner: HeapWindows,
  }

  impl WindowStorage for CopyingWindows {
    fn put(&mut self, bytes: &[u8]) -> Result<StoredWindow, ContentRefused> {
      self.inner.put(bytes)
    }

    fn read(&self, window: StoredWindow) -> Option<Cow<'_, [u8]>> {
      self
        .inner
        .read(window)
        .map(|bytes| Cow::Owned(bytes.into_owned()))
    }

    fn release(&mut self, window: StoredWindow) {
      self.inner.release(window);
    }
  }

  /// A-727 slice a2 (the window storage seam). Do: in a store whose storage copies every read out, put an object of
  /// five windows twice and a one-window object, read both back whole and window by window, then release the long
  /// object's two holds. Expect: the second put answered by the first's root; the lists in the store's own memory, lent
  /// by `get`, the windows not; every window read copied out (`Cow::Owned`) and equal to the bytes put; and the long
  /// object gone with its last hold while the short one stays readable.
  #[test]
  fn windows_kept_by_a_storage_that_copies_out_read_and_free_as_the_heap_store_does() {
    let mut store =
      ContentStore::with_storage(1 << 20, NARROW, Box::new(CopyingWindows::default())).unwrap();
    let long: Vec<u8> = (0..5 * NARROW)
      .map(|at| u8::try_from(at % 251).unwrap())
      .collect();
    let root = store.put_object(&long).unwrap();
    assert_eq!(store.put_object(&long).unwrap(), root);
    let short = store.put_object(b"short").unwrap();
    let len = u64::try_from(long.len()).unwrap();
    assert_eq!(store.object_bytes(&root, len), Some(long.clone()));
    assert!(
      store
        .windows(&root)
        .all(|window| matches!(window, Ok(Cow::Owned(_))))
    );
    assert!(
      store.get(&root).is_some(),
      "the long object's root is a list, lent from the store's memory"
    );
    assert!(
      store.get(&short).is_none(),
      "a window is kept by the storage, not lent by get"
    );
    assert_eq!(store.bytes_of(&short).as_deref(), Some(&b"short"[..]));
    store.release(&root).unwrap();
    assert_eq!(store.object_bytes(&root, len), Some(long));
    store.release(&root).unwrap();
    assert_eq!(store.object_bytes(&root, len), None);
    assert_eq!(store.bytes_of(&short).as_deref(), Some(&b"short"[..]));
  }

  thread_local! {
    /// The windows [`CountingWindows`] read out on this thread.
    static WINDOW_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
  }

  /// A storage that counts the windows read out of it (goal 93, P7 finding (2): what a release reads back).
  #[derive(Debug, Default)]
  struct CountingWindows {
    inner: HeapWindows,
  }

  impl WindowStorage for CountingWindows {
    fn put(&mut self, bytes: &[u8]) -> Result<StoredWindow, ContentRefused> {
      self.inner.put(bytes)
    }

    fn read(&self, window: StoredWindow) -> Option<Cow<'_, [u8]>> {
      WINDOW_READS.with(|reads| reads.set(reads.get() + 1));
      self.inner.read(window)
    }

    fn release(&mut self, window: StoredWindow) {
      self.inner.release(window);
    }
  }

  /// Goal 93, P7 finding (2) (main 01a20182's routing of 2026-11-22 ~14:20: `release_one`'s copy, 11.5 MB of the import's
  /// sampled allocations). Do: in a store whose windows a storage keeps, put an object of five windows twice, release
  /// it twice. Expect: the first release frees nothing and reads nothing; the second frees the object (answered true),
  /// every list and window it held, and reads no window back out of the storage: a freed window's bytes are no one's.
  /// Failing first: each freed window was read out and copied into a buffer only `release`'s answer carried, which no
  /// caller used.
  #[test]
  fn a_released_objects_windows_are_freed_without_being_read_back() {
    let reads = || WINDOW_READS.with(std::cell::Cell::get);
    let mut store =
      ContentStore::with_storage(1 << 20, NARROW, Box::new(CountingWindows::default())).unwrap();
    let bytes: Vec<u8> = (0..5 * NARROW)
      .map(|at| u8::try_from(at % 251).unwrap())
      .collect();
    let root = store.put_object(&bytes).unwrap();
    assert_eq!(store.put_object(&bytes).unwrap(), root);
    let before = reads();
    assert_eq!(
      store.release(&root).unwrap(),
      Freed::Held,
      "freed with a holder left"
    );
    assert_eq!(
      store.release(&root).unwrap(),
      Freed::Gone,
      "not freed with its last holder"
    );
    assert_eq!(reads() - before, 0, "windows read back as they were freed");
    assert_eq!(store.len(), 0, "something of the object is still held");
  }

  /// A storage that kept windows from before a restart (A-727 slice a3): the windows `kept` names, by identity, handed
  /// to the store made over it.
  #[derive(Debug, Default)]
  struct RestoredWindows {
    inner: HeapWindows,
    kept: Vec<(ContentId, StoredWindow, usize)>,
    named: Vec<(StoredWindow, ContentId)>,
  }

  impl WindowStorage for RestoredWindows {
    fn put(&mut self, bytes: &[u8]) -> Result<StoredWindow, ContentRefused> {
      self.inner.put(bytes)
    }

    fn read(&self, window: StoredWindow) -> Option<Cow<'_, [u8]>> {
      self.inner.read(window)
    }

    fn release(&mut self, window: StoredWindow) {
      self.inner.release(window);
    }

    fn named(&mut self, window: StoredWindow, identity: &ContentId) {
      self.named.push((window, *identity));
    }

    fn restored(&mut self) -> Vec<(ContentId, StoredWindow, usize)> {
      std::mem::take(&mut self.kept)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
      Some(self)
    }
  }

  /// A-727 slice a3 (windows kept across a restart). Do: give a storage three windows it kept before a restart; make a
  /// store over it; put one of them again and a new one; free the windows no holder put again. Expect: the three held
  /// for no one and counted in what the store holds, readable by identity; the put again answered by the window kept,
  /// stored nothing new and held once; the new one stored and named to the storage by its identity; then the two no
  /// one put freed, released from the storage, and the store holding the two that are held.
  #[test]
  fn windows_kept_from_before_a_restart_are_held_again_by_a_put_and_the_rest_freed() {
    let mut storage = RestoredWindows::default();
    let windows: [&[u8]; 3] = [
      b"kept and put again",
      b"kept, never named again",
      b"kept too",
    ];
    for bytes in windows {
      let window = storage.inner.put(bytes).unwrap();
      storage
        .kept
        .push((ContentId::of(bytes), window, bytes.len()));
    }
    let mut store = ContentStore::with_storage(1 << 20, NARROW, Box::new(storage)).unwrap();
    assert_kept_held_for_no_one(&store, windows);
    let stored = store.counters().stored;
    assert_eq!(store.put(windows[0]).unwrap(), ContentId::of(windows[0]));
    assert_eq!(
      store.counters().stored,
      stored,
      "the window kept answers the put"
    );
    assert_eq!(store.holders(&ContentId::of(windows[0])), 1);
    let fresh = store.put(b"new since the restart").unwrap();
    assert_eq!(store.release_unheld(), 2);
    assert_eq!(store.len(), 2);
    assert_eq!(store.bytes_of(&ContentId::of(windows[1])), None);
    assert_eq!(
      store.bytes_of(&ContentId::of(windows[0])).as_deref(),
      Some(windows[0])
    );
    assert_eq!(
      store.bytes_of(&fresh).as_deref(),
      Some(&b"new since the restart"[..])
    );
    assert_only_the_new_window_named(&store, fresh);
  }

  /// The windows kept before the restart, held for no one, counted in what `store` holds and readable by identity.
  fn assert_kept_held_for_no_one(store: &ContentStore, windows: [&[u8]; 3]) {
    let held: u64 = windows
      .iter()
      .map(|bytes| u64::try_from(bytes.len()).unwrap())
      .sum();
    assert_eq!((store.len(), store.used()), (3, held));
    for bytes in windows {
      assert_eq!(store.holders(&ContentId::of(bytes)), 0);
      assert_eq!(
        store.bytes_of(&ContentId::of(bytes)).as_deref(),
        Some(bytes)
      );
    }
  }

  /// Only `fresh`, the window stored since the restart, was named to the storage, by its identity.
  fn assert_only_the_new_window_named(store: &ContentStore, fresh: ContentId) {
    let named = store
      .storage()
      .as_any()
      .and_then(|any| any.downcast_ref::<RestoredWindows>())
      .map(|storage| {
        storage
          .named
          .iter()
          .map(|(_, identity)| *identity)
          .collect::<Vec<_>>()
      });
    assert_eq!(
      named,
      Some(vec![fresh]),
      "only the new window is named, by its identity"
    );
  }

  /// Every identity `store` holds, with its holders and its form, in deterministic identity order.
  fn held(store: &ContentStore) -> Vec<(ContentId, u64, Option<Form>)> {
    let mut rows: Vec<(ContentId, u64, Option<Form>)> = store
      .identities()
      .map(|identity| (*identity, store.holders(identity), store.form(identity)))
      .collect();
    rows.sort_by_key(|(identity, _, _)| *identity);
    rows
  }

  /// A-727 slice c (an object put a window at a time: §4.17.1 "A push's intake", rule 1). Do: for objects of 0, 1, a
  /// window less one, a window, a window and one, and seven windows and five bytes, put each into one store whole
  /// (`put_object`) and into another a piece at a time (pieces of 1, 3 and 61 bytes, and whole), each twice. Expect the
  /// same root, the same contents with the same holders and forms, the same bytes used, the object's bytes read back;
  /// and an object abandoned part-way leaves its store as it was.
  #[test]
  fn an_object_put_a_window_at_a_time_is_the_object_put_whole() {
    let bytes: Vec<u8> = (0..7 * NARROW + 5)
      .map(|at| u8::try_from(at * 7 % 251).unwrap())
      .collect();
    for len in [0, 1, NARROW - 1, NARROW, NARROW + 1, bytes.len()] {
      let object = &bytes[..len];
      for piece in [1, 3, 61, len.max(1)] {
        assert_put_by_pieces_is_put_whole(object, piece);
      }
    }
    let mut store = ContentStore::new(1 << 20, NARROW).unwrap();
    let mut writing = store.begin_object();
    store
      .put_window(&mut writing, &bytes[..3 * NARROW + 2])
      .unwrap();
    assert_eq!(writing.windows_kept(), 3);
    store.abandon_object(writing);
    assert_eq!((store.len(), store.used()), (0, 0));
  }

  /// The identity rule (main's ruling, 2026-11-20; R8): an object's identity is a pure function of its bytes, plain
  /// BLAKE3, whatever window the store cuts it at (a node's window is `16 x` its base page). Do: put the same object of
  /// 40 windows of the narrower store, its bytes streamed in odd pieces too, into a store of a 64-byte window and one of
  /// a 256-byte window; read it back by the identity each answered; release it. Expect: both answers, `object_id`'s and
  /// the streamed put's, the BLAKE3 of the bytes; each store reading the object whole by it and holding it twice (put
  /// and streamed); released twice, gone from both.
  #[test]
  fn an_objects_identity_is_the_blake3_of_its_bytes_whatever_the_stores_window() {
    let bytes: Vec<u8> = (0..40 * 64)
      .map(|at| u8::try_from(at * 7 % 251).unwrap())
      .collect();
    let pure = ContentId::of(&bytes);
    for window in [64, 256] {
      let mut store = ContentStore::new(1 << 20, window).unwrap();
      assert_eq!(store.object_id(&bytes), pure, "window {window}");
      assert_eq!(store.put_object(&bytes).unwrap(), pure, "window {window}");
      let mut writing = store.begin_object();
      for piece in bytes.chunks(37) {
        store.put_window(&mut writing, piece).unwrap();
      }
      assert_eq!(
        store.finish_object(&mut writing).unwrap(),
        pure,
        "window {window}"
      );
      let len = u64::try_from(bytes.len()).unwrap();
      assert_eq!(store.object_bytes(&pure, len), Some(bytes.clone()));
      assert_eq!(store.holders(&pure), 2);
      store.release(&pure).unwrap();
      store.release(&pure).unwrap();
      assert_eq!(store.object_bytes(&pure, len), None);
      assert_eq!(store.len(), 0, "window {window}: nothing left");
    }
  }

  /// Goal 93, svn finding (2) (main 01a20182, 2026-11-22 03:46 PST; Ada's rule: what the design can avoid, it does not
  /// allocate). Do: begin an object of half a window, and one of three windows and a half, each with its length, and
  /// put it in pieces of a quarter window. Expect: the window's buffer reserved once, at the begin, at the window or the
  /// object's length if shorter, never grown or moved by a piece; the object the one put whole. Failing first: the
  /// buffer grew by doubling from the first piece, so a 256 KiB text put in 65 KB copy slices made allocations of 65,
  /// 130, 260 and 520 KB: 97.5 MB for 26.2 MB of text, 400 allocations, in w-svn's attribution
  /// (`svn_commit::store_step_from`).
  #[test]
  fn an_object_begun_with_its_length_reserves_its_windows_buffer_once() {
    for len in [NARROW / 2, 3 * NARROW + NARROW / 2] {
      let bytes: Vec<u8> = (0..len)
        .map(|at| u8::try_from(at * 7 % 251).unwrap())
        .collect();
      let mut whole = ContentStore::new(1 << 20, NARROW).unwrap();
      let mut streamed = ContentStore::new(1 << 20, NARROW).unwrap();
      let mut writing = streamed.begin_object_of_length(u64::try_from(len).unwrap());
      let reserved = (writing.pending.capacity(), writing.pending.as_ptr());
      assert_eq!(reserved.0, len.min(NARROW), "{len}: reserved at the begin");
      for piece in bytes.chunks(NARROW / 4) {
        streamed.put_window(&mut writing, piece).unwrap();
        assert_eq!(
          (writing.pending.capacity(), writing.pending.as_ptr()),
          reserved,
          "{len}: a piece neither grows nor moves the window's buffer"
        );
      }
      assert_eq!(
        streamed.finish_object(&mut writing).unwrap(),
        whole.put_object(&bytes).unwrap(),
        "{len}"
      );
      assert_eq!(held(&whole), held(&streamed), "{len}");
    }
  }

  /// Goal 93, P7 finding (2) (main 01a20182's routing of 2026-11-22 07:38: the import's sink made one window buffer a
  /// text). Do: put four objects in turn, each begun on the buffer the one before handed back (`take_buffer`), the first
  /// on an empty one: half a window, three windows and a half, a quarter window, and one of unknown length, in pieces of
  /// a quarter window, the third abandoned part-way. Expect: the buffer grown once, at the first object, to the window,
  /// and never grown or moved after; every finished object the one put whole; the abandoned one leaving nothing held.
  /// Failing first: each object made a buffer of its own.
  #[test]
  fn objects_begun_in_turn_on_one_buffer_never_make_another() {
    let mut whole = ContentStore::new(1 << 20, NARROW).unwrap();
    let mut streamed = ContentStore::new(1 << 20, NARROW).unwrap();
    let mut buffer = Vec::new();
    let mut seen: Option<(usize, *const u8)> = None;
    for (at, len) in [NARROW / 2, 3 * NARROW + NARROW / 2, NARROW / 4, 2 * NARROW]
      .into_iter()
      .enumerate()
    {
      let bytes: Vec<u8> = (0..len)
        .map(|byte| u8::try_from((byte * 7 + at) % 251).unwrap())
        .collect();
      let known = (at != 3).then(|| u64::try_from(len).unwrap());
      let mut writing = streamed.begin_object_reusing(known, std::mem::take(&mut buffer));
      let now = (writing.pending.capacity(), writing.pending.as_ptr());
      assert_eq!(now.0, NARROW, "object {at}: the buffer is the window's");
      if let Some(seen) = seen {
        assert_eq!(
          now, seen,
          "object {at}: the same buffer, neither grown nor moved"
        );
      }
      seen = Some(now);
      if at == 2 {
        streamed.put_window(&mut writing, &bytes[..1]).unwrap();
        buffer = writing.take_buffer();
        streamed.abandon_object(writing);
        continue;
      }
      for piece in bytes.chunks(NARROW / 4) {
        streamed.put_window(&mut writing, piece).unwrap();
      }
      assert_eq!(
        streamed.finish_object(&mut writing).unwrap(),
        whole.put_object(&bytes).unwrap(),
        "object {at}"
      );
      buffer = writing.take_buffer();
    }
    assert_eq!(
      held(&whole),
      held(&streamed),
      "the objects finished, nothing of the abandoned one"
    );
  }

  /// `object` put into one store whole and into another `piece` bytes at a time, twice each: the same root, the same
  /// contents and bytes used, and the object read back.
  fn assert_put_by_pieces_is_put_whole(object: &[u8], piece: usize) {
    let len = object.len();
    let mut whole = ContentStore::new(1 << 20, NARROW).unwrap();
    let mut streamed = ContentStore::new(1 << 20, NARROW).unwrap();
    let mut roots = Vec::new();
    for _ in 0..2 {
      let root = whole.put_object(object).unwrap();
      let mut writing = streamed.begin_object();
      for part in object.chunks(piece) {
        streamed.put_window(&mut writing, part).unwrap();
      }
      let made = streamed.finish_object(&mut writing).unwrap();
      roots.push((root, made));
    }
    assert!(
      roots.iter().all(|(root, made)| root == made),
      "{len} by {piece}"
    );
    assert_eq!(held(&whole), held(&streamed), "{len} by {piece}");
    assert_eq!(whole.used(), streamed.used(), "{len} by {piece}");
    let (root, _) = roots[0];
    assert_eq!(
      streamed
        .object_bytes(&root, u64::try_from(len).unwrap())
        .as_deref(),
      Some(object),
      "{len} by {piece}"
    );
  }

  /// A-727 slice a3b (an object longer than a window across a restart). Do: put two objects of five windows into a
  /// store; carry its windows (by identity and bytes), its lists and its names into a new store, as a shard image does;
  /// read both objects by identity before anything is put; put the first again; free what no one holds. Expect: both
  /// read whole by their identities before any put; the put again storing no window and no list (the lists restored
  /// answer it) and holding the object once; the second object, held by no one, freed with every window and list it
  /// named, the first whole.
  #[test]
  fn an_object_past_a_window_is_whole_again_after_a_restart_from_its_lists_and_name() {
    let window = 2 * IDENTITY_BYTES;
    let first: Vec<u8> = (0..5 * window)
      .map(|at| u8::try_from(at % 199).unwrap())
      .collect();
    let second: Vec<u8> = (0..5 * window)
      .map(|at| u8::try_from(at % 97).unwrap())
      .collect();
    let mut before = ContentStore::new(1 << 20, window).unwrap();
    let (one, two) = (
      before.put_object(&first).unwrap(),
      before.put_object(&second).unwrap(),
    );
    let storage = kept_windows(&before);
    let lists: Vec<(ContentId, Vec<u8>)> = before
      .lists()
      .map(|(identity, bytes)| (identity, bytes.to_vec()))
      .collect();
    let names: Vec<(ContentId, ContentId)> = before.names().collect();
    assert!(!lists.is_empty() && names.len() == 2);
    let mut after = ContentStore::with_storage(1 << 20, window, Box::new(storage)).unwrap();
    assert_eq!(after.restore_nodes(lists, names), 0);
    let len = u64::try_from(first.len()).unwrap();
    assert_eq!(after.object_bytes(&one, len), Some(first.clone()));
    assert_eq!(after.object_bytes(&two, len), Some(second.clone()));
    assert_put_again_answered_by_the_restored(&mut after, &first, one);
    let freed = after.release_unheld();
    assert!(freed > 0, "the second object's nodes freed");
    assert_eq!(after.object_bytes(&two, len), None);
    assert_eq!(after.object_bytes(&one, len), Some(first));
    after.release(&one).unwrap();
    assert!(after.is_empty() && after.used() == 0);
  }

  /// A storage that kept every window `before` holds, as one kept across a restart.
  fn kept_windows(before: &ContentStore) -> RestoredWindows {
    let mut storage = RestoredWindows::default();
    for (identity, held) in before.entries.iter() {
      if held.form == Form::Window {
        let bytes = before.bytes_of(identity).unwrap().into_owned();
        let kept = storage.inner.put(&bytes).unwrap();
        storage.kept.push((*identity, kept, bytes.len()));
      }
    }
    storage
  }

  /// `first` put again into the restored store `after` is answered by the nodes kept (nothing new stored), held once.
  fn assert_put_again_answered_by_the_restored(
    after: &mut ContentStore,
    first: &[u8],
    one: ContentId,
  ) {
    let stored = after.counters().stored;
    assert_eq!(after.put_object(first).unwrap(), one);
    assert_eq!(
      after.counters().stored,
      stored,
      "the restored nodes answer the put"
    );
    assert_eq!(after.holders(&one), 1);
  }

  /// A-724 piece 4 (§4.17.5 "The cold trigger": a window past its repository's grant let go to the node's store). Do:
  /// put a window, try to let it go before it is marked landed, mark it, let it go, read it, bring it back with other
  /// bytes and then with its own. Expect: refused `NotLanded` first; then freed (its bytes leave the store's count, its
  /// length stays), read as nothing, counted; other bytes refused; its own bytes bring it back, read whole, counted.
  #[test]
  fn a_landed_window_is_let_go_and_brought_back_by_its_own_bytes() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let bytes = vec![7u8; 1000];
    let id = store.put(&bytes).unwrap();
    let before = let_go_once_landed(&mut store, &id);
    brought_back_by_its_own_bytes(&mut store, (&id, &bytes), before);
  }

  /// The window `id` refused `NotLanded`, then marked and let go: freed, read as nothing, its length kept, counted, a
  /// second let-go refused `Away`. The store's count before it was let go.
  fn let_go_once_landed(store: &mut ContentStore, id: &ContentId) -> u64 {
    assert_eq!(store.let_go(id), Err(LetGoRefused::NotLanded));
    assert!(store.mark_landed(id));
    let before = store.content_bytes;
    assert_eq!(store.let_go(id), Ok(1000));
    assert_eq!(store.content_bytes, before - 1000);
    assert!(store.is_away(id));
    assert_eq!(store.bytes_of(id), None);
    assert_eq!(store.len_of(id), Some(1000));
    assert_eq!(store.let_go(id), Err(LetGoRefused::Away));
    assert_eq!(store.counters.let_go, 1);
    before
  }

  /// The window `id`, let go, refused other bytes and brought back by `bytes`, its own: read whole, counted, the store's
  /// count `before` again.
  fn brought_back_by_its_own_bytes(
    store: &mut ContentStore,
    (id, bytes): (&ContentId, &[u8]),
    before: u64,
  ) {
    assert_eq!(
      store.bring_back(id, &vec![8u8; 1000]),
      Err(ContentRefused::NotHeld)
    );
    store.bring_back(id, bytes).unwrap();
    assert!(!store.is_away(id));
    assert_eq!(store.bytes_of(id).as_deref(), Some(bytes));
    assert_eq!(store.counters.brought_back, 1);
    assert_eq!(store.content_bytes, before);
  }

  /// git/git v2.0.0's clone thrash (main 01a20182's note of 2026-11-28 04:41). Do: put two windows; read the first, let
  /// it go (landed), read the second after it, then bring the first back. Expect: the first, just brought back, the
  /// warmest by last read, so a coldest-first let-go takes the second first. Red before: it kept the read count of its
  /// read before its let-go, older than the second's.
  #[test]
  fn a_window_brought_back_is_stamped_the_newest_read() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let (first_bytes, second_bytes) = (vec![7u8; 1000], vec![9u8; 1000]);
    let first = store.put(&first_bytes).unwrap();
    let second = store.put(&second_bytes).unwrap();
    let _ = store.bytes_of(&first);
    assert!(store.mark_landed(&first));
    store.let_go(&first).unwrap();
    let _ = store.bytes_of(&second);
    store.bring_back(&first, &first_bytes).unwrap();
    let (brought, read) = (store.last_read(&first), store.last_read(&second));
    assert!(
      brought > read,
      "brought back at {brought:?}, the other read at {read:?}"
    );
  }

  /// Goal 93 item 2b, the push readers' one rule (`slates_git::away`). Do: let a landed window go, read its let-go's
  /// number, bring it back, let it go again. Expect: a number while it is away, none while it is held, and a new one
  /// for the second let-go, so a reader that met the first tells the two apart.
  #[test]
  fn a_window_let_go_again_after_its_bring_back_has_a_new_let_go_number() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let bytes = vec![7u8; 1000];
    let id = store.put(&bytes).unwrap();
    assert!(store.mark_landed(&id));
    store.let_go(&id).unwrap();
    let first = store.away_number(&id, 1000, 0);
    assert!(first.is_some(), "a number while away");
    store.bring_back(&id, &bytes).unwrap();
    assert_eq!(store.away_number(&id, 1000, 0), None, "none while held");
    store.let_go(&id).unwrap();
    let second = store.away_number(&id, 1000, 0);
    assert!(
      second.is_some() && second != first,
      "{first:?} then {second:?}"
    );
  }

  /// The landed let-go's flip, t_c1 (main 01a20182's ruling of 2026-11-27 17:22: every window keeps its published
  /// let-go number across a warm restart, a landed pack's included; A-923, the number the Aways family's page
  /// coordinate). Do: put a window and hold it twice (a pack's window another holder names too), mark it landed, let it
  /// go as a landed pack's is (`let_go_landed`), note its number, bring it back; let it go again by the plain rule
  /// (`let_go_again`), then by the landed rule (`let_go_landed_again`); then bring it back, take its number with
  /// another window, and let it go again by the landed rule. Expect: the plain rule refused `Shared`; the landed rule
  /// let it go at its first number; and refused `Away` where another window holds that number now.
  #[test]
  fn a_landed_shared_window_is_let_go_again_at_its_number_by_the_landed_rule() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let bytes = vec![9u8; 1000];
    let id = store.put(&bytes).unwrap();
    store.hold(&id).unwrap();
    assert!(store.mark_landed(&id));
    store.let_go_landed(&id, None).unwrap();
    let at = *store.aways_of(&id).first().expect("let go at a number");
    store.bring_back(&id, &bytes).unwrap();
    assert_eq!(
      store.let_go_again(at),
      Err(LetGoRefused::Shared),
      "the plain rule"
    );
    assert!(
      store.let_go_landed_again(at, None).is_ok(),
      "the landed rule"
    );
    assert_eq!(store.aways_of(&id), vec![at], "at its first number");
    store.bring_back(&id, &bytes).unwrap();
    let other = store.put(&[5u8; 700]).unwrap();
    assert!(store.mark_landed(&other));
    store
      .let_go_again(AwayAt {
        number: at.number,
        identity: other,
      })
      .unwrap();
    assert_eq!(
      store.let_go_landed_again(at, None),
      Err(LetGoRefused::Away),
      "its number taken"
    );
  }

  /// `len` bytes of a pattern that repeats every 251, so no two windows of a test's object are alike.
  fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|at| u8::try_from(at % 251).unwrap()).collect()
  }

  /// Shape: what the cap test's pages spend on an entry beyond its bytes (a page piece's key and length).
  const PAGE_HEAD: usize = 28;

  /// Whether `held` entries, each costing `cost`, lie within `cap` and the one entry that crosses it.
  fn within_cap<T>(held: &[T], cost: impl Fn(&T) -> usize, cap: usize) -> bool {
    let bytes: usize = held.iter().map(&cost).sum();
    let most = held.iter().map(&cost).max().unwrap_or(0);
    bytes <= cap + most
  }

  /// A-923 (main's ruling of 2026-11-25: a capped read holding past its cap is a broken bound). Do: put objects longer
  /// than a window (each a list and a name) and let their windows go; read the lists, names and windows let go at a
  /// cut over every coordinate with a cap of a few entries and a page's head on each. Expect each read stopped short of
  /// the range, and what it held, each entry's head and bytes, within the cap and the one entry that crosses it. Red
  /// before: the heads uncounted, each read held its cap's worth of bytes alone, past the cap with their heads.
  #[test]
  fn a_capped_cut_read_holds_its_cap_counting_each_entrys_head() {
    let window = 256usize;
    let mut store = ContentStore::new(1 << 24, window).unwrap();
    for at in 0..64usize {
      let mut bytes = patterned(window * 3 + 10);
      bytes[0] = u8::try_from(at).unwrap_or(u8::MAX);
      let object = store.put_object(&bytes).unwrap();
      store.let_go_object(&object);
    }
    let cap = 8 * (PAGE_HEAD + 2 * IDENTITY_BYTES);
    let all = (0, u64::MAX);
    let (lists, stopped) = store.lists_at_cut(all, (cap, PAGE_HEAD));
    assert!(stopped.is_some(), "the lists' read stopped at its cap");
    assert!(
      within_cap(
        &lists,
        |(_, bytes)| PAGE_HEAD + IDENTITY_BYTES + bytes.len(),
        cap
      ),
      "the lists held past their cap"
    );
    let (names, stopped) = store.names_at_cut(all, (cap, PAGE_HEAD));
    assert!(stopped.is_some(), "the names' read stopped at its cap");
    assert!(
      within_cap(&names, |_| PAGE_HEAD + 2 * IDENTITY_BYTES, cap),
      "the names held past their cap"
    );
    let (aways, stopped) = store.aways_at_cut(all, (cap, PAGE_HEAD));
    assert!(stopped.is_some(), "the aways' read stopped at its cap");
    assert!(
      within_cap(&aways, |_| PAGE_HEAD + AWAY_BYTES, cap),
      "the aways held past their cap"
    );
  }

  /// Goal 93, main's ruling (B) of 2026-11-24 (one rule at the one let-go every path uses: a landed object's let-go never
  /// takes a window an unlanded object names). Do: put a landed object A of two windows and an unlanded object B whose
  /// first window is A's; pin B unlanded; let A go as a landed segment's let-go does (whatever its holders), and as the
  /// cold trigger does; then unpin B and let A go again. Expect, pinned: A's second window let go, the shared one kept,
  /// counted (`kept_unlanded`), every let-go of it refused `Unlanded`; unpinned: the shared window let go.
  #[test]
  fn a_window_an_unlanded_object_names_is_never_let_go_until_it_is_unpinned() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let shared = patterned(window);
    let a_bytes = [&shared[..], &patterned(window)[1..], b"a"].concat();
    let b_bytes = [&shared[..], b"the rest of b".as_slice()].concat();
    let a = store.put_object(&a_bytes).unwrap();
    let b = store.put_object(&b_bytes).unwrap();
    let shared_id = ContentId::of(&shared);
    let a_second = ContentId::of(a_bytes.get(window..window * 2).unwrap());
    assert_eq!(store.pin_unlanded(&b), Ok(2), "B's two windows pinned");
    let before = store.counters().kept_unlanded;
    let (freed, kept) = store.let_go_object_landed(&a, &|_| None);
    assert!(
      freed > 0 && kept == 1,
      "A's own window let go, the shared one kept: {freed} {kept}"
    );
    assert!(store.is_away(&a_second), "A's own window let go");
    assert!(!store.is_away(&shared_id), "the window B names kept");
    assert_eq!(store.let_go(&shared_id), Err(LetGoRefused::Unlanded));
    assert!(
      store.counters().kept_unlanded > before,
      "the kept window counted"
    );
    store.unpin_unlanded(&b);
    let (freed, _) = store.let_go_object_landed(&a, &|_| None);
    assert!(freed > 0, "unpinned, the shared window let go");
    assert!(
      store.is_away(&shared_id),
      "the shared window let go once unpinned"
    );
  }

  /// Goal 93, ruling (B), w-svn's question through main (2026-11-25): a window's unlanded count is the live process's
  /// alone, never carried across a restart, since the push or import that pinned it does not outlive the process and
  /// nothing would unpin it after. Do: put an object of two windows, let one go, and pin it unlanded; carry what a shard
  /// image carries of the store (its windows kept by the storage, its windows let go, its lists and names) into a fresh
  /// store through the restore the daemon makes its store with (`with_storage`, `restore_away`, `restore_nodes`); hold
  /// the object again, as a replayed row does, and let it go as a landed segment's let-go does. Expect: before the
  /// restart, the pinned window kept (non-vacuity); after it, every window let go, none kept and no let-go refused
  /// `Unlanded` (`kept_unlanded` unmoved).
  #[test]
  fn a_windows_unlanded_count_is_never_carried_across_a_restart() {
    let window = 4096usize;
    let mut before = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 2);
    let object = before.put_object(&bytes).unwrap();
    let_go_each(&mut before, &[ContentId::of(bytes.get(window..).unwrap())]);
    assert_eq!(before.pin_unlanded(&object), Ok(2));
    let mut storage = RestoredWindows::default();
    for (identity, held) in before.entries.iter() {
      if let (Form::Window, Some(kept)) = (held.form, before.bytes_of(identity)) {
        let stored = storage.inner.put(&kept).unwrap();
        storage.kept.push((*identity, stored, kept.len()));
      }
    }
    let aways: Vec<(AwayAt, u64)> = before.aways().collect();
    let lists: Vec<(ContentId, Vec<u8>)> = before
      .lists()
      .map(|(identity, bytes)| (identity, bytes.to_vec()))
      .collect();
    let names: Vec<(ContentId, ContentId)> = before.names().collect();
    let (_, kept) = before.let_go_object_landed(&object, &|_| None);
    assert_eq!(kept, 1, "before the restart, the pinned window kept");
    let mut after = ContentStore::with_storage(1 << 22, window, Box::new(storage)).unwrap();
    assert_eq!(after.restore_away(aways), 0);
    assert_eq!(after.restore_nodes(lists, names), 0);
    after.hold(&object).unwrap();
    let (freed, kept) = after.let_go_object_landed(&object, &|_| None);
    assert!(
      freed > 0 && kept == 0,
      "after it, nothing kept: {freed} {kept}"
    );
    assert_eq!(
      after.counters().kept_unlanded,
      0,
      "no let-go refused Unlanded"
    );
    assert!(after.is_away(&ContentId::of(bytes.get(..window).unwrap())));
  }

  /// Goal 93, ruling (B), w-perf's review: a pin that finds its object's bytes already gone is a named bug signal, and a
  /// pin of nothing is refused. Do: let one window of a two-window object go, then pin the object; pin an object the store
  /// never held. Expect: the object pinned whole, the away window counted (`pinned_away` 1), and a put of its bytes
  /// bringing it back still pinned (its let-go refused `Unlanded`); the unheld object refused `NotHeld`, nothing pinned.
  #[test]
  fn a_pin_that_finds_a_window_let_go_counts_it_and_a_pin_of_nothing_is_refused() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 2);
    let object = store.put_object(&bytes).unwrap();
    let second = ContentId::of(bytes.get(window..).unwrap());
    let_go_each(&mut store, &[second]);
    assert_eq!(store.pin_unlanded(&object), Ok(2), "both windows pinned");
    assert_eq!(store.counters().pinned_away, 1, "the away window counted");
    store.put(bytes.get(window..).unwrap()).unwrap();
    assert!(!store.is_away(&second), "the put brought it back");
    assert_eq!(store.let_go(&second), Err(LetGoRefused::Unlanded));
    let never = ContentId::of(b"never held");
    assert_eq!(store.pin_unlanded(&never), Err(ContentRefused::NotHeld));
    assert_eq!(store.counters().pinned_away, 1, "nothing more pinned");
  }

  /// A-767 C1 step 2a (a push's work reading a text an import let go). Do: put an object of three windows and a part,
  /// mark each window landed and let it go, then bring the object back from bytes not its own, and from its own. Expect:
  /// every window away and its bytes out of the store's count; other bytes refused `NotHeld`, nothing brought back; its
  /// own bytes bring back all four windows, each read whole, the count as before, and a second bring-back brings none.
  #[test]
  fn an_object_let_go_is_brought_back_whole_by_its_own_bytes() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 3 + 100);
    let object = store.put_object(&bytes).unwrap();
    let before = store.content_bytes;
    let windows: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
    let_go_each(&mut store, &windows);
    assert!(
      store.content_bytes < before,
      "the windows' bytes left the count"
    );
    let mut other = bytes.clone();
    other[0] ^= 1;
    assert_eq!(
      store.bring_back_object(&object, &other),
      Err(ContentRefused::NotHeld)
    );
    assert!(
      windows.iter().all(|id| store.is_away(id)),
      "nothing brought back by other bytes"
    );
    brought_back_whole(&mut store, (&object, &bytes), (&windows, window), before);
  }

  /// A-767 C1 (main's ruling of 2026-11-27 11:09: a recovery's remake of a git green's map reads its files whole). Do:
  /// put an object of three windows and a part, let two of its windows go, note them (`aways_of`), put the object
  /// whole from its bytes (`put_object_whole`), then let each noted window go again (`let_go_again`). Expect: the two
  /// noted at their let-go numbers; the object read whole after the put; after the let-go, the same windows away at the
  /// same numbers, the store's aways as before, and the count as before; a number taken again refused `Away`.
  #[test]
  fn a_window_brought_back_to_read_its_object_whole_is_let_go_again_at_its_number() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 3 + 100);
    let object = store.put_object(&bytes).unwrap();
    let windows: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
    let_go_each(&mut store, &windows[1..3]);
    let before: Vec<(AwayAt, u64)> = store.aways().collect();
    let counted = store.content_bytes;
    let noted = store.aways_of(&object);
    assert_eq!(
      noted,
      before.iter().map(|(at, _)| *at).collect::<Vec<_>>(),
      "the windows let go, at their numbers"
    );
    assert_eq!(store.put_object_whole(&bytes).unwrap(), object);
    assert!(store.holds_whole(&object), "read whole after the put");
    assert!(
      store.release(&object).is_ok(),
      "the put's own hold given back"
    );
    for at in &noted {
      assert!(store.let_go_again(*at).is_ok(), "{at:?} let go again");
    }
    assert_eq!(
      store.aways().collect::<Vec<_>>(),
      before,
      "away at the same numbers"
    );
    assert_eq!(store.content_bytes, counted, "the count as before");
    assert_eq!(
      store.let_go_again(noted[0]),
      Err(LetGoRefused::Away),
      "a number held already"
    );
  }

  /// A-767 C5 and A-863. A recovery has a pack's lists and the lengths of its released
  /// windows. Put the bytes read from disk as Git's replay of a changeset read from the node's store puts them
  /// (`rows::put_whole`), then read the pack by identity. Both the one-window pack and the two-window pack must read
  /// whole.
  #[test]
  fn putting_a_payload_read_from_disk_restores_every_window_after_recovery() {
    for len in [NARROW, NARROW + 1] {
      let bytes = patterned(len);
      let mut before = ContentStore::new(u64::MAX, NARROW).unwrap();
      let object = crate::rows::put(&mut before, &bytes).unwrap();
      let byte_count = u64::try_from(len).unwrap();
      assert_eq!(
        before.let_go_object_landed(&object, &|_| None),
        (byte_count, 0)
      );
      let mut after = ContentStore::new(u64::MAX, NARROW).unwrap();
      assert_eq!(after.restore_away(before.aways().collect()), 0);
      let lists = before
        .lists()
        .map(|(id, list)| (id, list.to_vec()))
        .collect();
      assert_eq!(after.restore_nodes(lists, before.names().collect()), 0);
      assert!(after.object_bytes(&object, byte_count).is_none());
      let put = crate::rows::put_whole(&mut after, &bytes).unwrap();
      assert_eq!(put, object);
      assert_eq!(
        after
          .object_bytes(&put, byte_count)
          .map(|read| read == bytes),
        Some(true),
        "a successful put must return a readable {len}-byte payload"
      );
    }
  }

  /// Each of `windows` marked landed and let go.
  /// A-923. Do: put five windows and let them go in an order unlike their identities' ; bring the second back; take the
  /// aways into a fresh store as a restart's image does, then let one more go there. Expect the aways in let-go order
  /// by number (the pages a push fills lie at the family's tail), each number kept across the restore, a bring-back
  /// changing only its own number, a number taken twice refused at the restore, and the next let-go past every number
  /// restored.
  #[test]
  fn the_aways_lie_in_let_go_order_and_keep_their_numbers_across_a_restore() {
    let mut before = ContentStore::new(1 << 20, 4096).unwrap();
    let windows: Vec<ContentId> = (0..6u8).map(|at| before.put(&[at; 100]).unwrap()).collect();
    let mut order: Vec<ContentId> = windows.iter().take(5).copied().collect();
    order.sort_by_key(|identity| core::cmp::Reverse(*identity));
    let_go_each(&mut before, &order);
    let aways: Vec<AwayAt> = before.aways().map(|(at, _)| at).collect();
    assert_eq!(
      aways.iter().map(|at| at.identity).collect::<Vec<_>>(),
      order,
      "in let-go order"
    );
    before.clear_changes();
    let second = order[1];
    let made_of =
      u8::try_from(windows.iter().position(|id| *id == second).unwrap()).unwrap_or(u8::MAX);
    let bytes = [made_of; 100];
    before.bring_back(&second, &bytes).unwrap();
    assert_eq!(
      before.away_changes(),
      vec![aways[1].number],
      "its own number alone"
    );
    let kept: Vec<(AwayAt, u64)> = before.aways().collect();
    let mut after = ContentStore::new(1 << 20, 4096).unwrap();
    let mut doubled = kept.clone();
    doubled.push((
      AwayAt {
        number: kept[0].0.number,
        identity: windows[5],
      },
      100,
    ));
    assert_eq!(
      after.restore_away(doubled),
      1,
      "a number taken twice refused"
    );
    assert_eq!(
      after.aways().collect::<Vec<_>>(),
      kept,
      "each at its number"
    );
    let extra = after.put(&[9; 100]).unwrap();
    let_go_each(&mut after, &[extra]);
    let last = after.aways().last().map(|(at, _)| at);
    let highest = kept.iter().map(|(at, _)| at.number).max().unwrap();
    assert_eq!(
      last.map(|at| (at.identity, at.number > highest)),
      Some((extra, true)),
      "the next let-go past every number restored"
    );
  }

  fn let_go_each(store: &mut ContentStore, windows: &[ContentId]) {
    for id in windows {
      assert!(store.mark_landed(id));
      store.let_go(id).unwrap();
      assert!(store.is_away(id));
    }
  }

  /// `object` brought back by `bytes`, its own: every one of its `windows` (`window` bytes each) read whole, the store's
  /// count `before` again, and a second bring-back bringing none.
  fn brought_back_whole(
    store: &mut ContentStore,
    (object, bytes): (&ContentId, &[u8]),
    (windows, window): (&[ContentId], usize),
    before: u64,
  ) {
    assert_eq!(
      store.bring_back_object(object, bytes),
      Ok(u64::try_from(windows.len()).unwrap())
    );
    for (id, piece) in windows.iter().zip(bytes.chunks(window)) {
      assert_eq!(store.bytes_of(id).as_deref(), Some(piece));
    }
    assert_eq!(store.content_bytes, before);
    assert_eq!(
      store.bring_back_object(object, bytes),
      Ok(0),
      "held already: none again"
    );
  }

  /// A-767 C1 step 2b. Do: put an object of three windows and a part, and a window another holder keeps as well; let go
  /// each object; then bring the first back. Expect: the object's four windows let go, their bytes freed and out of the
  /// count, the store's lists kept; the shared window kept whole; the first object brought back whole by its own bytes.
  #[test]
  fn an_object_is_let_go_window_by_window_but_what_another_holds() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 3 + 100);
    let object = store.put_object(&bytes).unwrap();
    let shared = store.put_object(&[9u8; 300]).unwrap();
    store.hold(&shared).unwrap();
    let before = store.content_bytes;
    assert_eq!(
      store.let_go_object(&object),
      u64::try_from(bytes.len()).unwrap()
    );
    assert_eq!(
      store.content_bytes,
      before - u64::try_from(bytes.len()).unwrap()
    );
    assert!(
      bytes
        .chunks(window)
        .all(|piece| store.is_away(&ContentId::of(piece)))
    );
    assert_eq!(
      store.let_go_object(&shared),
      0,
      "a window another holds stays"
    );
    assert!(!store.is_away(&shared));
    assert_eq!(store.bring_back_object(&object, &bytes), Ok(4));
    assert_eq!(
      store.object_bytes(&object, u64::try_from(bytes.len()).unwrap()),
      Some(bytes)
    );
  }

  /// Goal 93 item 2b (main 01a20182's ruling of 2026-11-22 06:58: a landed window may go whatever its holders count, but
  /// only where every holder of it can bring it back). Do: put an object of three windows and a part, hold each window
  /// twice more (a landed push's holders: its staged pack, its repository's), then let it go landed with the second window named
  /// pinned by a home; then let it go landed with none pinned; bring every window back by the object's bytes. Expect:
  /// `let_go` refuses each `Shared`; the first landed let-go frees every window but the pinned one, which is refused
  /// `Pinned { by: "homes" }` and stays; the second frees that one too; the object read whole once brought back.
  #[test]
  fn a_landed_window_goes_whatever_its_holders_unless_a_holder_pins_it() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let bytes = patterned(window * 3 + 100);
    let object = store.put_object(&bytes).unwrap();
    let windows = landed_with_two_more_holders(&mut store, &bytes, window);
    let pinned = windows[1];
    assert_eq!(
      store.let_go_landed(&pinned, Some("homes")),
      Err(LetGoRefused::Pinned { by: "homes" })
    );
    let (freed, kept) =
      store.let_go_object_landed(&object, &|id| (*id == pinned).then_some("homes"));
    assert_eq!(kept, 1, "the pinned window kept");
    assert_eq!(freed, u64::try_from(bytes.len() - window).unwrap());
    assert!(!store.is_away(&pinned));
    assert!(
      all_away_but(&store, &windows, &pinned),
      "every other window freed"
    );
    let (freed, kept) = store.let_go_object_landed(&object, &|_| None);
    assert_eq!((freed, kept), (u64::try_from(window).unwrap(), 0));
    assert_eq!(store.bring_back_object(&object, &bytes), Ok(4));
    assert_eq!(
      store.object_bytes(&object, u64::try_from(bytes.len()).unwrap()),
      Some(bytes)
    );
  }

  /// The windows of `bytes`, put in `store` a window of `window` bytes each, each held twice more and marked landed (a
  /// landed push's holders: its staged pack, its repository's), each refused a plain `let_go` as shared.
  fn landed_with_two_more_holders(
    store: &mut ContentStore,
    bytes: &[u8],
    window: usize,
  ) -> Vec<ContentId> {
    let windows: Vec<ContentId> = bytes.chunks(window).map(ContentId::of).collect();
    for id in &windows {
      store.hold(id).unwrap();
      store.hold(id).unwrap();
      assert!(store.mark_landed(id));
      assert_eq!(store.let_go(id), Err(LetGoRefused::Shared));
    }
    windows
  }

  /// Whether every one of `windows` but `kept` is let go from `store`.
  fn all_away_but(store: &ContentStore, windows: &[ContentId], kept: &ContentId) -> bool {
    windows
      .iter()
      .filter(|id| *id != kept)
      .all(|id| store.is_away(id))
  }

  /// A-767 C1 step 2b (main's ruling (a) of 2026-11-22 02:52: the image records the windows let go). Do: put an object
  /// of three windows and a part and a one-window object, let both go, carry the store's windows let go, lists and names
  /// into a fresh store as a restart's image does (`aways`, `lists`, `names`; nothing of their bytes), then hold each as
  /// its row would, bring each back by its bytes, and hold a window the image never named. Expect: every window carried
  /// as let go with its length and the changes naming each; the holds taken; each object brought back whole, the same
  /// bytes by identity; the window never named refused `NotHeld`, never adopted.
  #[test]
  fn windows_let_go_survive_a_restart_as_let_go_and_come_back_by_their_bytes() {
    let window = 4096usize;
    let mut before = ContentStore::new(1 << 22, window).unwrap();
    let large = patterned(window * 3 + 100);
    let small = vec![4u8; 700];
    let objects = [
      (before.put_object(&large).unwrap(), large.clone()),
      (before.put_object(&small).unwrap(), small.clone()),
    ];
    for (object, _) in &objects {
      before.let_go_object(object);
    }
    let aways: Vec<(AwayAt, u64)> = before.aways().collect();
    assert_eq!(
      aways.len(),
      5,
      "four windows of the first and the second whole"
    );
    assert!(
      before
        .away_changes()
        .iter()
        .all(|number| aways.iter().any(|(at, _)| at.number == *number)),
      "each let go, named by its let-go number"
    );
    let lists: Vec<(ContentId, Vec<u8>)> = before
      .lists()
      .map(|(id, bytes)| (id, bytes.to_vec()))
      .collect();
    let names: Vec<(ContentId, ContentId)> = before.names().collect();
    let mut after = ContentStore::new(1 << 22, window).unwrap();
    assert_eq!(
      after.restore_away(aways),
      0,
      "every window let go taken back"
    );
    assert_eq!(
      after.restore_nodes(lists, names),
      0,
      "every list and name taken back"
    );
    for (object, bytes) in &objects {
      after.hold(object).unwrap();
      after.bring_back_object(object, bytes).unwrap();
      let len = u64::try_from(bytes.len()).unwrap();
      assert_eq!(
        after.object_bytes(object, len).as_deref(),
        Some(bytes.as_slice())
      );
    }
    assert_eq!(
      after.hold(&ContentId::of(b"never named")),
      Err(ContentRefused::NotHeld)
    );
  }

  /// Goal 93 durability (main's order of 2026-11-24 08:55: Mercurial's own history pushed and restarted, the store not
  /// made again, `Unheld { 00manifest, rev: 4222 }`; here rev 4281 of its first 5,000). Do: hold the empty window twice,
  /// as a Mercurial store holds it for an empty file revision's bytes and for a manifest kept as an empty delta (a
  /// manifest whose text is its parent's); mark it landed and let it go both ways a landed text is let go
  /// (`let_go_landed` for a push's windows, `let_go` for an import's); carry what a restart's image carries of the
  /// windows let go into a fresh store. Expect: each refused `Empty`, nothing freed; the window held, never away; the
  /// image carrying nothing let go; the fresh store refusing nothing. Red before: let go of no bytes, carried with a
  /// length of 0, which `restore_away` refuses, so after a restart the manifest's row named a window the store did not
  /// hold and its replay was refused `Unheld`.
  #[test]
  fn the_empty_window_is_never_let_go_so_a_restart_never_loses_it() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let id = store.put(b"").unwrap();
    assert_eq!(store.put(b"").unwrap(), id, "one window, held twice");
    assert!(store.mark_landed(&id));
    assert_eq!(store.let_go_landed(&id, None), Err(LetGoRefused::Empty));
    store.hold(&id).unwrap();
    let mut alone = ContentStore::new(1 << 20, 4096).unwrap();
    let single = alone.put(b"").unwrap();
    alone.mark_landed(&single);
    assert_eq!(alone.let_go(&single), Err(LetGoRefused::Empty));
    assert_eq!(alone.let_go_object(&single), 0);
    for held in [&store, &alone] {
      assert_the_empty_window_is_held(held, &id);
    }
  }

  /// The empty window as a store that kept it shows it: held, never away, read as no bytes, and nothing let go for a
  /// restart's image to carry, so a fresh store refuses nothing.
  fn assert_the_empty_window_is_held(held: &ContentStore, id: &ContentId) {
    assert!(!held.is_away(id), "the empty window held");
    assert_eq!(held.len_of(id), Some(0));
    assert_eq!(held.bytes_of(id).as_deref(), Some(&b""[..]));
    let aways: Vec<(AwayAt, u64)> = held.aways().collect();
    assert!(aways.is_empty(), "nothing let go to carry: {aways:?}");
    let mut after = ContentStore::new(1 << 20, 4096).unwrap();
    assert_eq!(
      after.restore_away(aways),
      0,
      "nothing refused at the restart"
    );
  }

  /// Main's ruling of 2026-11-27 (the 57k hg push's hang: a walk that stopped silently at a window let go framed a file
  /// base short). Do: put an object several windows long, let its windows go as a landing does, and walk it. Expect the
  /// walk's first item a typed miss naming the window let go (`WindowMiss::Away`) and nothing after it; the object's
  /// bytes none. Before: the walk ended at once, as an empty object's would.
  #[test]
  fn a_walk_over_an_object_whose_windows_were_let_go_misses_typed_never_short() {
    let mut store = ContentStore::new(1 << 20, 64).unwrap();
    let bytes: Vec<u8> = (0..400u32)
      .map(|at| u8::try_from(at % 251).unwrap())
      .collect();
    let root = store.put_object(&bytes).unwrap();
    assert!(store.let_go_object(&root) > 0, "its windows let go");
    let walked: Vec<Result<std::borrow::Cow<'_, [u8]>, WindowMiss>> =
      store.windows(&root).collect();
    assert_eq!(walked.len(), 1, "a miss and nothing after it: {walked:?}");
    assert!(
      matches!(walked[0], Err(WindowMiss::Away(_))),
      "the window let go named: {walked:?}"
    );
    assert_eq!(store.object_bytes(&root, 400), None);
  }

  /// A-724 piece 4. Do: let go a landed window, then put the same bytes again (a new push bringing them). Expect: the put
  /// brings the window back (read whole, counted) and holds it once more.
  #[test]
  fn a_put_of_a_let_go_windows_bytes_brings_it_back() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let bytes = vec![3u8; 500];
    let id = store.put(&bytes).unwrap();
    store.mark_landed(&id);
    store.let_go(&id).unwrap();
    assert_eq!(store.put(&bytes).unwrap(), id);
    assert_eq!(store.bytes_of(&id).as_deref(), Some(bytes.as_slice()));
    assert_eq!(store.counters.brought_back, 1);
  }

  /// A-724 piece 4 ("never windows another repository's grant keeps"). Do: put a window twice (two holders), mark it
  /// landed, let it go; put a list and try to let it go. Expect: refused `Shared`, then `NotAWindow`, nothing freed.
  #[test]
  fn content_two_hold_or_no_window_is_never_let_go() {
    let mut store = ContentStore::new(1 << 20, 4096).unwrap();
    let bytes = vec![5u8; 300];
    let id = store.put(&bytes).unwrap();
    store.put(&bytes).unwrap();
    store.mark_landed(&id);
    assert_eq!(store.let_go(&id), Err(LetGoRefused::Shared));
    let big = vec![9u8; 4096 * 3];
    let object = store.put_object(&big).unwrap();
    let root = store.resolve(&object);
    assert!(!store.mark_landed(&root));
    assert_eq!(store.let_go(&root), Err(LetGoRefused::NotAWindow));
    assert_eq!(store.counters.let_go, 0);
  }

  /// Do: put empty, single-window, and multi-window objects via `Hashed::of` + `put_object_whole_hashed`
  /// alongside `put_object_whole`. Expect: identical content identities, deduplication counts, and
  /// byte-exact readback, including bringing back a let-go window.
  #[test]
  fn put_object_whole_hashed_matches_put_object_whole_and_deduplicates() {
    let window = 4096usize;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    for payload in [Vec::new(), patterned(777), patterned(window * 2 + 123)] {
      let hashed = Hashed::of(payload.as_slice());
      let first = store.put_object_whole_hashed(hashed).unwrap();
      let second = store.put_object_whole(&payload).unwrap();
      assert_eq!(first, second);
      assert_eq!(
        store.object_bytes(&first, u64::try_from(payload.len()).unwrap()),
        Some(payload.clone())
      );
      store.release(&second).unwrap();
      store.release(&first).unwrap();
    }
    let away = patterned(512);
    let id = store.put_object_whole(&away).unwrap();
    store.mark_landed(&id);
    store.let_go(&id).unwrap();
    let brought = store
      .put_object_whole_hashed(Hashed::of(away.as_slice()))
      .unwrap();
    assert_eq!(brought, id);
    assert_eq!(store.bytes_of(&id).as_deref(), Some(away.as_slice()));
    assert!(store.counters().prehashed_object_puts >= 4);
  }

  /// Verifies one `payload` through `put_object_hashed` + deduplication + `object_hashed*`
  /// against an independent `put_object` store and plain `blake3::hash`.
  fn assert_s5a_case(
    reference: &mut ContentStore,
    prehashed: &mut ContentStore,
    payload: &[u8],
    window: usize,
    expected_puts: &mut u64,
  ) {
    let oracle_id = ContentId(*blake3::hash(payload).as_bytes());
    let ref_id = reference.put_object(payload).unwrap();
    let fast_id = prehashed.put_object_hashed(Hashed::of(payload)).unwrap();
    *expected_puts += 1;
    assert_eq!((fast_id, fast_id), (oracle_id, ref_id));
    assert_eq!(
      (
        prehashed.counters().prehashed_object_puts,
        prehashed.root_of(&fast_id),
        prehashed.used(),
      ),
      (*expected_puts, reference.root_of(&ref_id), reference.used())
    );
    assert_eq!(
      (prehashed.object_layout(&fast_id), held(prehashed)),
      (reference.object_layout(&ref_id), held(reference))
    );
    let ref_dup = reference.put_object(payload).unwrap();
    let fast_dup = prehashed.put_object_hashed(Hashed::of(payload)).unwrap();
    *expected_puts += 1;
    assert_eq!(
      (
        fast_dup,
        prehashed.counters().prehashed_object_puts,
        prehashed.counters().deduplicated,
      ),
      (ref_dup, *expected_puts, reference.counters().deduplicated)
    );
    let len = u64::try_from(payload.len()).unwrap();
    let read_hashed = prehashed.object_hashed(&fast_id, len).unwrap();
    let read_windows = prehashed.object_hashed_windows(&fast_id, len).unwrap();
    assert_eq!(
      (
        read_hashed.identity(),
        read_hashed.bytes(),
        read_windows.identity(),
        read_windows.window(),
        read_windows.into_bytes(),
        prehashed.object_hashed(&fast_id, len + 1),
      ),
      (
        oracle_id,
        payload,
        oracle_id,
        window,
        payload.to_vec(),
        None
      )
    );
  }

  /// S5a oracle: Do: put empty, 1 B, partial, exact-window, window+1, and multi-window objects via
  /// `Hashed::of` + `put_object_hashed` (including deduplication and `object_hashed*` round-trips)
  /// alongside an independent `put_object` store and plain `blake3::hash`. Expect: bit-exact
  /// `ContentId`, identical window trees and byte accounting, and exact `prehashed_object_puts`.
  #[test]
  fn s5a_put_object_hashed_oracle_matches_put_object_across_all_boundaries() {
    let window = 4 * IDENTITY_BYTES;
    let cases = [
      Vec::new(),
      vec![0xAB],
      patterned(window / 2),
      patterned(window - 1),
      patterned(window),
      patterned(window + 1),
      patterned(window * 2),
      [patterned(window), patterned(window), patterned(17)].concat(),
      patterned(window * 6 + 5),
    ];
    let mut reference = ContentStore::new(1 << 22, window).unwrap();
    let mut prehashed = ContentStore::new(1 << 22, window).unwrap();
    let mut expected_puts = 0u64;
    for payload in &cases {
      assert_s5a_case(
        &mut reference,
        &mut prehashed,
        payload,
        window,
        &mut expected_puts,
      );
    }
    assert_eq!(
      prehashed.counters().prehashed_object_puts,
      u64::try_from(cases.len() * 2).unwrap()
    );
  }

  /// S5a refusal & bring-back: Do: refuse `put_object_hashed` over budget, query `object_hashed*`
  /// on non-object forms (`Table`, raw `List` root), and bring back a multi-window away object via
  /// `put_object_whole_hashed`. Expect: refusal leaves `prehashed_object_puts` unchanged, non-object
  /// forms return `None`, and bring-back restores whole readback.
  #[test]
  fn s5a_put_object_hashed_refusals_non_objects_and_multi_window_bring_back() {
    let window = 4 * IDENTITY_BYTES;
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let table_id = store.put_tables(&[b"table-row-bytes"], 0, 0).unwrap()[0].identity;
    let multi = patterned(window * 2 + 11);
    let multi_id = store.put_object(&multi).unwrap();
    let raw_list_root = store.root_of(&multi_id);
    assert_ne!(raw_list_root, multi_id);
    assert_eq!(
      (
        store.object_hashed(&table_id, 15),
        store.object_hashed_windows(&table_id, 15),
        store.object_hashed(&raw_list_root, u64::try_from(multi.len()).unwrap()),
      ),
      (None, None, None)
    );
    let before = store.counters().prehashed_object_puts;
    store.set_budget(store.used());
    let fresh = patterned(window + 33);
    assert!(matches!(
      store.put_object_hashed(Hashed::of(fresh.as_slice())),
      Err(ContentRefused::OverBudget { .. })
    ));
    assert_eq!(store.counters().prehashed_object_puts, before);
    store.set_budget(1 << 22);
    let whole_payload: Vec<u8> = patterned(window * 3 + 9)
      .into_iter()
      .map(|b| b ^ 0xA5)
      .collect();
    let whole_id = store.put_object_whole(&whole_payload).unwrap();
    let first_window = store.object_layout(&whole_id)[0].0;
    assert!(store.mark_landed(&first_window));
    store.let_go(&first_window).unwrap();
    let brought = store
      .put_object_whole_hashed(Hashed::of(whole_payload.as_slice()))
      .unwrap();
    assert_eq!(
      (
        brought,
        store.holds_whole(&whole_id),
        store.object_bytes(&whole_id, u64::try_from(whole_payload.len()).unwrap()),
      ),
      (whole_id, true, Some(whole_payload))
    );
  }

  /// Shape: the shortest window that is one of BLAKE3's subtrees, and one twice it.
  const SUBTREE_WINDOWS: [usize; 2] = [blake3::CHUNK_LEN, 2 * blake3::CHUNK_LEN];

  /// `payload` put in pieces of `piece` bytes, each window hashed away from the store and its hash handed back once
  /// `lag` windows wait, every byte put so far read back at each piece: the store and the object's identity.
  fn put_prehashed(
    payload: &[u8],
    (window, piece, lag): (usize, usize, usize),
  ) -> (ContentStore, ContentId) {
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let mut writing = store.begin_object_prehashed();
    let mut away = VecDeque::new();
    let mut put = 0;
    for bytes in payload.chunks(piece) {
      away.extend(store.put_window_prehashed(&mut writing, bytes).unwrap());
      put += bytes.len();
      while away.len() > lag {
        let work: WindowWork = away.pop_front().unwrap();
        store.keep_prehashed(&mut writing, work.hash()).unwrap();
      }
      let mut read = Vec::new();
      while read.len() < put {
        let at = u64::try_from(read.len()).unwrap();
        read.extend_from_slice(&store.writing_piece(&writing, at).unwrap());
      }
      assert_eq!(read, &payload[..put], "every byte put reads back");
    }
    away.extend(store.end_prehashed(&mut writing).unwrap());
    for work in away {
      store.keep_prehashed(&mut writing, work.hash()).unwrap();
    }
    let identity = store.finish_object(&mut writing).unwrap();
    (store, identity)
  }

  /// `payload` put every way the store takes an object, its windows hashed away in pieces of `piece` bytes and handed
  /// back `lag` windows late: each way holds the same contents by the same counts under the plain BLAKE3 of its bytes,
  /// and every window of an object longer than one was kept under a hash made elsewhere.
  fn assert_prehashed_is_put_window(payload: &[u8], (window, piece, lag): (usize, usize, usize)) {
    let label = format!(
      "{} bytes, window {window}, piece {piece}, {lag} late",
      payload.len()
    );
    let mut whole = ContentStore::new(1 << 22, window).unwrap();
    let named = whole.put_object(payload).unwrap();
    assert_eq!(named, ContentId::of(payload), "{label}");
    let mut streamed = ContentStore::new(1 << 22, window).unwrap();
    let mut writing = streamed.begin_object();
    for bytes in payload.chunks(piece) {
      streamed.put_window(&mut writing, bytes).unwrap();
    }
    assert_eq!(streamed.finish_object(&mut writing).unwrap(), named);
    let (store, identity) = put_prehashed(payload, (window, piece, lag));
    assert_eq!(identity, named, "{label}");
    assert_eq!(held(&store), held(&streamed), "{label}");
    assert_eq!(
      (store.used(), store.charged(), held(&store)),
      (whole.used(), 0, held(&whole)),
      "{label}"
    );
    let windows = match payload.len() {
      one if one < window => 0,
      len => len.div_ceil(window),
    };
    assert_eq!(
      store.counters().prehashed_windows,
      u64::try_from(windows).unwrap(),
      "{label}"
    );
  }

  /// W13.2-E item 2. Do: put objects of every length about a window's edges a piece at a time, their windows hashed
  /// away from the store (`put_window_prehashed`, `keep_prehashed`), the hashes handed back at once and several windows
  /// late, beside `put_window` and `put_object`. Expect: the same identity, the plain BLAKE3 of the bytes, the same
  /// contents held by the same counts, the same bytes used and none left charged, every byte put read back meanwhile,
  /// and every window of an object longer than one counted kept under a hash made elsewhere.
  #[test]
  fn put_window_prehashed_matches_put_window_bit_exact() {
    for window in SUBTREE_WINDOWS {
      for len in [
        0,
        1,
        window - 1,
        window,
        window + 1,
        2 * window,
        3 * window + 19,
        5 * window,
        17 * window + 3,
      ] {
        let payload = patterned(len);
        for (piece, lag) in [(window / 3, 0), (window, 2), (4 * window + 7, 6)] {
          assert_prehashed_is_put_window(&payload, (window, piece, lag));
        }
      }
    }
  }

  /// W13.2-E item 2's refusals. Do: hand a writer another writer's hash, its own hash out of order, and bytes after its
  /// last window; then finish it, two of its windows' hashes never handed back. Expect: each hash that is not the oldest
  /// window's refused and the window still waiting; the late bytes refused; the unanswered windows hashed by the finish
  /// to the same identity.
  #[test]
  fn put_window_prehashed_refuses_a_hash_not_its_oldest_windows() {
    let window = SUBTREE_WINDOWS[0];
    let payload = patterned(3 * window + 5);
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let (mut one, mut other) = (
      store.begin_object_prehashed(),
      store.begin_object_prehashed(),
    );
    let mut works = store.put_window_prehashed(&mut one, &payload).unwrap();
    let foreign = store.put_window_prehashed(&mut other, &payload).unwrap();
    let refused = [foreign[0].clone(), works[1].clone()]
      .map(|work| store.keep_prehashed(&mut one, work.hash()));
    assert_eq!(refused, [Err(ContentRefused::NotHeld); 2]);
    assert_eq!(one.waiting_windows(), 3, "no window was kept under it");
    store
      .keep_prehashed(&mut one, works.remove(0).hash())
      .unwrap();
    assert!(store.end_prehashed(&mut one).unwrap().is_some());
    assert_eq!(
      store.put_window_prehashed(&mut one, &[0]).unwrap_err(),
      ContentRefused::PastWindow {
        len: 1,
        window: u64::try_from(window).unwrap()
      }
    );
    assert_eq!(
      store.finish_object(&mut one).unwrap(),
      ContentId::of(&payload),
      "the finish hashes what never came back"
    );
    store.abandon_object(other);
    assert_eq!(store.charged(), 0, "nor is the other's charge left");
  }

  /// W13.2-E item 2 at a budget with no room to spare. Do: put an object of five windows and a part, its windows
  /// hashed elsewhere, into a store of just the room `put_window` needs for it, handing back every hash late. Expect:
  /// taken, as `put_window` takes it, the same identity and bytes used, the windows it had no room to copy hashed here
  /// and their late hashes changing nothing.
  #[test]
  fn put_window_prehashed_takes_whatever_put_window_takes_in_a_tight_budget() {
    let window = SUBTREE_WINDOWS[0];
    let payload = patterned(5 * window + 9);
    let mut whole = ContentStore::new(1 << 22, window).unwrap();
    let named = whole.put_object(&payload).unwrap();
    let mut tight = ContentStore::new(whole.used(), window).unwrap();
    let mut writing = tight.begin_object_prehashed();
    let mut works = Vec::new();
    for piece in payload.chunks(window / 2) {
      works.extend(tight.put_window_prehashed(&mut writing, piece).unwrap());
    }
    assert!(works.len() < 5, "{} of 5 windows copied", works.len());
    for work in works {
      tight.keep_prehashed(&mut writing, work.hash()).unwrap();
    }
    assert_eq!(tight.finish_object(&mut writing).unwrap(), named);
    assert_eq!(
      (tight.used(), tight.charged(), held(&tight)),
      (whole.used(), 0, held(&whole))
    );
  }

  /// Asserts every byte of `payload` put through `writing` reads back at its own offset.
  fn assert_writing_reads(store: &ContentStore, writing: &Writing, payload: &[u8], label: &str) {
    let mut read = Vec::new();
    while read.len() < payload.len() {
      let at = u64::try_from(read.len()).unwrap();
      let piece = store.writing_piece(writing, at);
      read.extend_from_slice(&piece.unwrap_or_else(|| panic!("{label}: nothing at {at}")));
    }
    assert_eq!(read, payload, "{label}");
  }

  /// W13.2-E review R1, P1. Do: put an object of three windows and a part, its windows hashed elsewhere, and hand the
  /// first hash back while the store can keep nothing (its budget out of reach); then, its budget in reach again, the
  /// second window's hash and the first's once more, and finish the object. Expect: the refused hash leaves the window
  /// waiting, every byte read at its own offset and the same bytes charged; the second window's refused while the first
  /// waits; the first kept; and the object the one its bytes name, nothing charged once it is finished. Red before: the
  /// refused window was let go of, and every window after it read a window early.
  #[test]
  fn keep_prehashed_refusal_must_not_delete_waiting_window_or_corrupt_offsets() {
    let window = SUBTREE_WINDOWS[0];
    let budget = 1 << 22;
    let payload = patterned(3 * window + 5);
    let mut store = ContentStore::new(budget, window).unwrap();
    let mut writing = store.begin_object_prehashed();
    let mut digests: Vec<WindowDigest> = store
      .put_window_prehashed(&mut writing, &payload)
      .unwrap()
      .into_iter()
      .map(WindowWork::hash)
      .collect();
    let (waiting, charged) = (writing.waiting_windows(), store.charged());
    store.set_budget_out_of_reach(budget);
    let refused = store.keep_prehashed(&mut writing, digests[0]);
    assert_eq!(
      refused,
      Err(ContentRefused::OutOfReach {
        need: u64::try_from(window).unwrap()
      })
    );
    assert_eq!(
      (writing.waiting_windows(), store.charged()),
      (waiting, charged),
      "the refused window still waits, its charge with it"
    );
    assert_writing_reads(&store, &writing, &payload, "after the refusal");
    store.set_budget(budget);
    assert_eq!(
      store.keep_prehashed(&mut writing, digests[1]),
      Err(ContentRefused::NotHeld),
      "the first window's turn still"
    );
    store
      .keep_prehashed(&mut writing, digests.remove(0))
      .unwrap();
    assert_writing_reads(&store, &writing, &payload, "once it is kept");
    let identity = store.finish_object(&mut writing).unwrap();
    assert_eq!(identity, ContentId::of(&payload));
    let len = u64::try_from(payload.len()).unwrap();
    assert_eq!(store.object_bytes(&identity, len), Some(payload));
    assert_eq!(store.charged(), 0);
  }

  /// W13.2-E review R1, P3. Do: begin an object whose windows are hashed elsewhere, in a store with room for the object
  /// and nothing more; hand out its first window, its hash never handed back; then put the rest with `put_window`, four
  /// whole windows in one piece and the others in halves. Expect: the object its bytes name, held as `put_object` holds
  /// it, nothing charged, its four whole windows kept from where they lay.
  #[test]
  fn put_window_on_an_object_hashed_elsewhere_hashes_it_where_it_lies() {
    let window = SUBTREE_WINDOWS[0];
    let payload = patterned(7 * window + 9);
    let mut whole = ContentStore::new(1 << 22, window).unwrap();
    let named = whole.put_object(&payload).unwrap();
    let mut store = ContentStore::new(whole.used(), window).unwrap();
    let mut writing = store.begin_object_prehashed();
    let (first, rest) = payload.split_at(window);
    let handed = store.put_window_prehashed(&mut writing, first).unwrap();
    assert_eq!(handed.len(), 1);
    let (aligned, halves) = rest.split_at(4 * window);
    store.put_window(&mut writing, aligned).unwrap();
    assert_eq!(store.counters().direct_window_writes, 4);
    for piece in halves.chunks(window / 2) {
      store.put_window(&mut writing, piece).unwrap();
    }
    assert_writing_reads(&store, &writing, &payload, "before it is finished");
    assert_eq!(store.finish_object(&mut writing).unwrap(), named);
    assert_eq!(
      (store.used(), store.charged(), held(&store)),
      (whole.used(), 0, held(&whole))
    );
  }

  /// W13.2-E item 2's way out. Do: put an object whose windows are hashed elsewhere past a budget of two windows, then
  /// abandon it. Expect: refused as the third window fills, typed; nothing held or charged after.
  #[test]
  fn put_window_prehashed_past_its_budget_is_refused_and_given_back() {
    let window = SUBTREE_WINDOWS[0];
    let room = u64::try_from(2 * window).unwrap();
    let mut tight = ContentStore::new(room, window).unwrap();
    let mut writing = tight.begin_object_prehashed();
    assert_eq!(
      tight
        .put_window_prehashed(&mut writing, &patterned(3 * window))
        .unwrap_err(),
      ContentRefused::OverBudget {
        need: u64::try_from(window).unwrap(),
        room: 0
      }
    );
    tight.abandon_object(writing);
    assert_eq!((tight.used(), tight.len()), (0, 0));
  }

  /// Verifies streaming `payload` in `window`-aligned slices through `put_window` against
  /// `put_object`, asserting `direct_window_writes` and zero `pending` allocation when aligned.
  fn assert_s5b_aligned_case(payload: &[u8], window: usize) {
    let mut reference = ContentStore::new(1 << 22, window).unwrap();
    let mut streamed = ContentStore::new(1 << 22, window).unwrap();
    let ref_id = reference.put_object(payload).unwrap();
    let mut writing = streamed.begin_object();
    for piece in payload.chunks(window) {
      streamed.put_window(&mut writing, piece).unwrap();
    }
    if payload.len().is_multiple_of(window) {
      assert_eq!(writing.pending.capacity(), 0);
    }
    let got_id = streamed.finish_object(&mut writing).unwrap();
    let expected_direct = u64::try_from(payload.len() / window).unwrap();
    assert_eq!(
      (
        got_id,
        streamed.counters().direct_window_writes,
        streamed.used(),
        held(&streamed),
      ),
      (ref_id, expected_direct, reference.used(), held(&reference))
    );
  }

  /// S5b oracle: Do: stream empty, 1 B, partial, exact-window, and multi-window objects in aligned
  /// slices via `put_window` alongside an independent `put_object` oracle. Expect: bit-exact
  /// `ContentId`, identical store trees, zero `writing.pending` allocation on exact multiples, and
  /// exact `direct_window_writes` counts.
  #[test]
  fn s5b_put_window_direct_aligned_oracle_across_all_chunk_and_window_boundaries() {
    let window = 4 * IDENTITY_BYTES;
    let cases = [
      Vec::new(),
      vec![0x5A],
      patterned(window - 1),
      patterned(window),
      patterned(window + 1),
      patterned(window * 2),
      patterned(window * 3 + 19),
      patterned(window * 5),
    ];
    for payload in &cases {
      assert_s5b_aligned_case(payload, window);
    }
    let mixed = patterned(window * 4 + 13);
    let mut reference = ContentStore::new(1 << 22, window).unwrap();
    let ref_id = reference.put_object(&mixed).unwrap();
    let mut single_call = ContentStore::new(1 << 22, window).unwrap();
    let mut writing = single_call.begin_object();
    single_call.put_window(&mut writing, &mixed).unwrap();
    assert_eq!(
      (
        single_call.finish_object(&mut writing).unwrap(),
        single_call.counters().direct_window_writes,
        held(&single_call),
      ),
      (ref_id, 4, held(&reference))
    );
  }

  /// S5b mixed alignment, bring-back & OverBudget: Do: mix misaligned prefix with aligned middle
  /// windows, replay a let-go window under `begin_object_whole`, and hit `OverBudget` mid-aligned
  /// stream. Expect: exact `direct_window_writes`, bit-exact store match, away window restored,
  /// and clean `abandon_object` leaving zero entries/bytes.
  #[test]
  fn s5b_put_window_mixed_alignment_bring_back_and_over_budget_abandon() {
    let window = 4 * IDENTITY_BYTES;
    let mixed = patterned(window * 4 + 13);
    let mut reference = ContentStore::new(1 << 22, window).unwrap();
    let ref_id = reference.put_object(&mixed).unwrap();
    let mut store = ContentStore::new(1 << 22, window).unwrap();
    let mut writing = store.begin_object();
    store.put_window(&mut writing, &mixed[..7]).unwrap();
    store.put_window(&mut writing, &mixed[7..window]).unwrap();
    let before_direct = store.counters().direct_window_writes;
    store
      .put_window(&mut writing, &mixed[window..window * 3])
      .unwrap();
    store
      .put_window(&mut writing, &mixed[window * 3..])
      .unwrap();
    assert_eq!(
      (
        before_direct,
        store.counters().direct_window_writes,
        store.finish_object(&mut writing).unwrap(),
        held(&store),
      ),
      (0, 3, ref_id, held(&reference))
    );

    let replay: Vec<u8> = patterned(window * 2)
      .into_iter()
      .map(|b| b ^ 0x5C)
      .collect();
    let replay_id = store.put_object(&replay).unwrap();
    let second_win = store.object_layout(&replay_id)[1].0;
    assert!(store.mark_landed(&second_win));
    store.let_go(&second_win).unwrap();
    let mut whole_write = store.begin_object_whole();
    store.put_window(&mut whole_write, &replay).unwrap();
    assert_eq!(
      (
        store.finish_object(&mut whole_write).unwrap(),
        store.holds_whole(&replay_id),
      ),
      (replay_id, true)
    );

    let mut tight = ContentStore::new(u64::try_from(window).unwrap(), window).unwrap();
    let mut writing = tight.begin_object();
    assert!(matches!(
      tight.put_window(&mut writing, &mixed[..window * 2]),
      Err(ContentRefused::OverBudget { .. })
    ));
    assert_eq!(
      (
        writing.windows_kept(),
        tight.counters().direct_window_writes
      ),
      (1, 1)
    );
    tight.abandon_object(writing);
    assert_eq!((tight.len(), tight.used()), (0, 0));
  }

  /// Splits `payload` into `span_target` aligned `HashedSubtree` spans at `window`, merges via
  /// `HashedWindows::from_subtrees`, and asserts bit-exact parity with `blake3::hash` and
  /// `ContentStore::put_object`.
  fn assert_s5e_span_case(payload: &[u8], window: usize, span_target: usize) {
    let oracle = ContentId(*blake3::hash(payload).as_bytes());
    let window_count = payload.len().div_ceil(window);
    let span_count = window_count.min(span_target);
    let span_bytes = window_count.div_ceil(span_count) * window;
    let mut parts = Vec::new();
    let mut offset = 0usize;
    while offset < payload.len() {
      let end = (offset + span_bytes).min(payload.len());
      let sub = HashedSubtree::of_aligned_span(
        u64::try_from(offset).unwrap(),
        payload[offset..end].to_vec(),
        window,
      )
      .expect("valid aligned span");
      parts.push(sub);
      offset = end;
    }
    let hw = HashedWindows::from_subtrees(parts, window).expect("valid merge");
    let mut reference = ContentStore::new(1 << 24, window).unwrap();
    let mut fast = ContentStore::new(1 << 24, window).unwrap();
    let ref_id = reference.put_object(payload).unwrap();
    let fast_id = fast.put_object_hashed_windows(&hw).unwrap();
    assert_eq!(
      (
        hw.identity(),
        fast_id,
        fast.counters().prehashed_object_puts,
        fast.used(),
        held(&fast),
        hw.into_bytes(),
      ),
      (
        oracle,
        ref_id,
        1,
        reference.used(),
        held(&reference),
        payload.to_vec(),
      )
    );
  }

  /// S5e oracle: Do: split inputs across every BLAKE3 tree boundary into 1..=4 aligned
  /// `HashedSubtree` spans using safe `blake3::hazmat`, merge via `HashedWindows::from_subtrees`,
  /// and store via `put_object_hashed_windows`. Expect: bit-exact equality with `blake3::hash` and
  /// `ContentStore::put_object` across all tree shapes and `prehashed_object_puts` moved.
  #[test]
  fn s5e_hashed_subtrees_blake3_hazmat_oracle_and_store_parity() {
    for window in [blake3::CHUNK_LEN, 4 * blake3::CHUNK_LEN] {
      assert!(is_blake3_subtree_window(window));
      let lengths = [
        1,
        blake3::CHUNK_LEN - 1,
        blake3::CHUNK_LEN,
        blake3::CHUNK_LEN + 1,
        window - 1,
        window,
        window + 1,
        2 * window - 1,
        2 * window,
        2 * window + 1,
        3 * window + 7,
        4 * window,
        5 * window + 13,
        7 * window + blake3::CHUNK_LEN + 1,
        11 * window + 1,
      ];
      for len in lengths {
        let payload = patterned(len);
        for span_target in [1usize, 2, 3, 4] {
          assert_s5e_span_case(&payload, window, span_target);
        }
      }
    }
  }

  /// S5e R8 heterogeneous window & hostile subtree rejection: Do: put 4 KiB `HashedWindows` into a
  /// 1 KiB store, and feed empty, misaligned, gapped, short-middle, and out-of-order spans to
  /// `HashedSubtree::of_aligned_span` / `HashedWindows::from_subtrees`. Expect: bit-exact R8
  /// re-windowing and `None` on every invalid span.
  #[test]
  fn s5e_hashed_subtrees_heterogeneous_window_and_hostile_rejection() {
    let w = blake3::CHUNK_LEN;
    let hetero_payload = patterned(4 * w * 2 + 55);
    let sub = HashedSubtree::of_aligned_span(0, hetero_payload.clone(), 4 * w).unwrap();
    let hw = HashedWindows::from_subtrees(vec![sub], 4 * w).unwrap();
    let mut small_ref = ContentStore::new(1 << 22, w).unwrap();
    let mut small_fast = ContentStore::new(1 << 22, w).unwrap();
    let ref_id = small_ref.put_object(&hetero_payload).unwrap();
    let fast_id = small_fast.put_object_hashed_windows(&hw).unwrap();
    assert_eq!(
      (
        fast_id,
        small_fast.counters().prehashed_object_puts,
        held(&small_fast),
      ),
      (ref_id, 1, held(&small_ref))
    );

    let s0 = HashedSubtree::of_aligned_span(0, vec![1u8; w], w).unwrap();
    let s1 = HashedSubtree::of_aligned_span(u64::try_from(w).unwrap(), vec![2u8; w], w).unwrap();
    let s2 =
      HashedSubtree::of_aligned_span(u64::try_from(2 * w).unwrap(), vec![3u8; w], w).unwrap();
    let short_first = HashedSubtree::of_aligned_span(0, vec![1u8; w - 1], w).unwrap();
    assert_eq!(
      (
        HashedSubtree::of_aligned_span(0, Vec::new(), w),
        HashedSubtree::of_aligned_span(1, vec![1u8; w], w),
        HashedSubtree::of_aligned_span(0, vec![1u8; w], 0),
        HashedWindows::from_subtrees(Vec::new(), w),
        HashedWindows::from_subtrees(vec![s0.clone(), s2], w),
        HashedWindows::from_subtrees(vec![short_first, s1.clone()], w),
        HashedWindows::from_subtrees(vec![s1, s0], w),
      ),
      (None, None, None, None, None, None, None)
    );
  }

  /// A-951 (`s5-r1-claude` [P5]): Do: construct a single-window-length `HashedWindows` backed by
  /// multiple spans (`as_contiguous() == None`) and pass it to `put_object_hashed_windows`.
  /// Expect: typed `Err(ContentRefused::NotHeld)` refusal and nothing stored under its identity.
  #[test]
  fn s5_put_object_hashed_windows_refuses_non_contiguous_single_window_not_held() {
    let window = blake3::CHUNK_LEN;
    let payload = patterned(window / 2);
    let identity = ContentId::of(&payload);
    let malformed = HashedWindows {
      backing: WindowBacking::Spans(vec![payload[..16].to_vec(), payload[16..].to_vec()]),
      len: payload.len(),
      identity,
      window,
      window_ids: vec![identity],
    };
    let mut store = ContentStore::new(1 << 20, window).unwrap();
    assert_eq!(
      store.put_object_hashed_windows(&malformed),
      Err(ContentRefused::NotHeld)
    );
    assert!(!store.contains(&identity));
    assert_eq!((store.len(), store.used()), (0, 0));
  }

  /// Drives `ParallelWindowHasher` over `payload` at `window` in waves of `wave_windows` (or pure
  /// in-place when `wave_windows == 0`), asserting bit-exact parity with `blake3::hash`,
  /// `ContentStore::put_object`, and identical heap pointer returned by `into_bytes()`.
  fn assert_parallel_window_hasher_case(payload: &[u8], window: usize, wave_windows: usize) {
    let oracle = ContentId(*blake3::hash(payload).as_bytes());
    let owned = payload.to_vec();
    let original_ptr = owned.as_ptr() as usize;
    let mut hasher = ParallelWindowHasher::new(owned, window).expect("non-empty payload");
    if wave_windows == 0 {
      while hasher.hash_next_in_place().unwrap() {}
    } else {
      while hasher.remaining_windows() >= 2 {
        let batch = hasher.next_batch(wave_windows).expect("batch");
        assert!(batch.len() <= wave_windows);
        assert!(
          batch
            .iter()
            .all(|work| !work.is_empty() && work.len() <= window)
        );
        let digests: Vec<WindowDigest> = batch.into_iter().map(WindowWork::hash).collect();
        hasher.commit_batch(digests).expect("commit wave");
      }
      while hasher.hash_next_in_place().unwrap() {}
    }
    let hw = hasher.finish().expect("finish");
    let mut reference = ContentStore::new(1 << 24, window).unwrap();
    let mut fast = ContentStore::new(1 << 24, window).unwrap();
    let ref_id = reference.put_object(payload).unwrap();
    let fast_id = fast.put_object_hashed_windows(&hw).unwrap();
    let returned = hw.into_bytes();
    assert_eq!(returned.as_ptr() as usize, original_ptr);
    assert_eq!(
      (
        fast_id,
        fast.counters().prehashed_object_puts,
        fast.used(),
        held(&fast),
        returned
      ),
      (
        oracle,
        1,
        reference.used(),
        held(&reference),
        payload.to_vec()
      )
    );
    assert_eq!(fast_id, ref_id);
  }

  /// Asserts that `ParallelWindowHasher` atomically refuses empty/zero inputs, cross-hasher stamp
  /// mismatches, wrong-length or reordered batches, concurrent uncommitted calls, and early finish,
  /// returning the exact original `Vec<u8>` buffer without reallocation on `new`/`finish` errors.
  fn assert_parallel_window_hasher_hostile_rejections() {
    let w = blake3::CHUNK_LEN;
    let payload_a = patterned(3 * w + 5);
    let mut a = ParallelWindowHasher::new(payload_a.clone(), w).unwrap();
    let a_owned = patterned(3 * w + 5);
    let a_owned_ptr = a_owned.as_ptr() as usize;
    let a_early = ParallelWindowHasher::new(a_owned, w).unwrap();
    let mut b = ParallelWindowHasher::new(patterned(3 * w + 5), w).unwrap();
    let zero_window_buf = vec![1u8; w];
    let zero_window_ptr = zero_window_buf.as_ptr() as usize;
    let zero_window_err = ParallelWindowHasher::new(zero_window_buf, 0).unwrap_err();
    assert_eq!(zero_window_err.as_ptr() as usize, zero_window_ptr);
    assert_eq!(zero_window_err, vec![1u8; w]);
    assert_eq!(
      ParallelWindowHasher::new(Vec::new(), w).unwrap_err(),
      Vec::<u8>::new()
    );
    let zero_batch = a.next_batch(0);
    let batch_a = a.next_batch(2).unwrap();
    let double_batch = a.next_batch(1);
    let in_place_while_busy = a.hash_next_in_place();
    let batch_b = b.next_batch(2).unwrap();
    let digests_a: Vec<WindowDigest> = batch_a.into_iter().map(WindowWork::hash).collect();
    let digests_b: Vec<WindowDigest> = batch_b.into_iter().map(WindowWork::hash).collect();
    let rejected = (
      zero_batch.is_none(),
      double_batch.is_none(),
      in_place_while_busy.is_none(),
      a.commit_batch(digests_b).is_none(),
      a.commit_batch(vec![digests_a[0]]).is_none(),
      a.commit_batch(vec![digests_a[1], digests_a[0]]).is_none(),
      a.commit_batch(digests_a).is_some(),
    );
    assert_eq!(rejected, (true, true, true, true, true, true, true));
    let returned_a = a.finish().unwrap_err();
    assert_eq!(returned_a, payload_a);
    let returned_early = a_early.finish().unwrap_err();
    assert_eq!(returned_early.as_ptr() as usize, a_owned_ptr);
    assert_eq!(returned_early, payload_a);
  }

  /// A-951 (`s5-r1-claude` [P4]): Do: hash single- and multi-window inputs (power-of-two and
  /// non-power-of-two windows) via `ParallelWindowHasher` in bounded waves and in place, and feed
  /// cross-hasher, reordered, truncated, and uncommitted hostile batches. Expect: bit-exact
  /// `blake3::hash` and `ContentStore::put_object` parity, zero-reallocation pointer return, and
  /// `None` on every hostile misuse.
  #[test]
  fn s5e_parallel_window_hasher_wave_and_in_place_oracle_and_hostile_rejection() {
    for window in [blake3::CHUNK_LEN, 4 * blake3::CHUNK_LEN, 3000] {
      for len in [
        1,
        window - 1,
        window,
        window + 1,
        2 * window,
        3 * window + 17,
        4 * window,
        5 * window + 13,
        9 * window + 1,
      ] {
        let payload = patterned(len);
        for wave in [0usize, 1, 2, 4] {
          assert_parallel_window_hasher_case(&payload, window, wave);
        }
      }
    }
    assert_parallel_window_hasher_hostile_rejections();
  }

  /// W11-A (`tests-assert-behaviour`): verifies `ContentStore::hold_n` (0, 1, N, `NotHeld`, and
  /// `CountExhausted` with zero state mutation) and `batched_holds` non-vacuity counter.
  #[test]
  fn w11a_hold_n_batches_holders_and_refuses_overflow_or_missing_cleanly() {
    let mut store = ContentStore::new(4096, 256).unwrap();
    let id = store.put(b"batch-hold-payload").unwrap();
    let missing = ContentId::of(b"absent-payload");
    assert_eq!(store.hold_n(&missing, 0), Err(ContentRefused::NotHeld));
    assert_eq!(store.hold_n(&missing, 5), Err(ContentRefused::NotHeld));
    store.hold_n(&id, 0).unwrap();
    assert_eq!((store.holders(&id), store.counters().batched_holds), (1, 0));
    store.hold_n(&id, 1).unwrap();
    assert_eq!((store.holders(&id), store.counters().batched_holds), (2, 0));
    store.hold_n(&id, 42).unwrap();
    assert_eq!(
      (store.holders(&id), store.counters().batched_holds),
      (44, 1)
    );
    assert_eq!(
      store.hold_n(&id, u64::MAX - 43),
      Err(ContentRefused::CountExhausted)
    );
    assert_eq!(
      (store.holders(&id), store.counters().batched_holds),
      (44, 1)
    );
    store.hold_n(&id, u64::MAX - 44).unwrap();
    assert_eq!(store.holders(&id), u64::MAX);
    assert_eq!(store.hold(&id), Err(ContentRefused::CountExhausted));
  }

  /// W11-A (`tests-assert-behaviour`): verifies `ContentStore::put_tables` single-table fast path,
  /// multi-table duplicate deduplication, and atomic `CountExhausted` refusal when duplicate tables
  /// in one batch would cumulatively overflow `holders` (zero partial mutation).
  #[test]
  fn w11a_put_tables_handles_single_duplicate_and_overflow_atomically() {
    let mut store = ContentStore::new(4096, 256).unwrap();
    store.charge(20).unwrap();
    let t1 = b"table-one-bytes";
    let t2 = b"table-two-bytes";
    let single = store.put_tables(&[t1.as_slice()], 10, 4).unwrap();
    let id1 = single[0].identity;
    assert_eq!(
      (
        single.len(),
        single[0].fresh,
        id1,
        store.holders(&id1),
        store.charged()
      ),
      (1, true, ContentId::named(Form::Table, t1), 1, 14)
    );

    // Duplicate new table `t2` alongside existing `t1`: `t2` counted once for budget, held twice.
    let batch = store
      .put_tables(&[t2.as_slice(), t1.as_slice(), t2.as_slice()], 4, 2)
      .unwrap();
    assert_eq!(
      (
        batch[0].fresh,
        batch[1].fresh,
        batch[2].fresh,
        store.holders(&batch[0].identity),
        store.holders(&id1),
        store.charged(),
      ),
      (true, false, false, 2, 2, 12)
    );

    // Push `t1`'s holders to `u64::MAX - 1`: a batch naming `t1` twice must refuse CountExhausted
    // before mutating `charged_bytes` or any table's holder count.
    store.hold_n(&id1, u64::MAX - 3).unwrap();
    let before = (
      store.used(),
      store.charged(),
      store.holders(&id1),
      store.counters().deduplicated,
    );
    assert_eq!(
      store.put_tables(&[t1.as_slice(), t1.as_slice()], 2, 5),
      Err(ContentRefused::CountExhausted)
    );
    assert_eq!(
      (
        store.used(),
        store.charged(),
        store.holders(&id1),
        store.counters().deduplicated,
      ),
      before
    );
  }

  /// W11-A (`tests-assert-behaviour`): verifies `HashedWindowBuilder` in-order, out-of-order,
  /// short-read truncate + `push_tail`, and hostile overlap/incomplete rejection.
  #[test]
  fn w11a_hashed_window_builder_streams_ordered_out_of_order_and_short_reads() {
    let payload = patterned(4 * 64 + 19);
    let expected = Hashed::of(payload.clone());

    // In-order pieces.
    let mut in_order = HashedWindowBuilder::try_new(payload.len()).unwrap();
    for (idx, chunk) in payload.chunks(64).enumerate() {
      assert!(in_order.write_at(idx * 64, chunk));
    }
    assert_eq!(in_order.finish(), Some(expected.clone()));

    // Out-of-order pieces (3, 1, 4, 0, 2) + hostile overlap/mutation rejections.
    let mut ooo = HashedWindowBuilder::try_new(payload.len()).unwrap();
    let pieces: Vec<(usize, &[u8])> = payload
      .chunks(64)
      .enumerate()
      .map(|(i, c)| (i * 64, c))
      .collect();
    assert_eq!(
      [
        ooo.write_at(pieces[3].0, pieces[3].1),
        ooo.write_at(pieces[3].0 + 1, b"x"),
        ooo.write_at(pieces[1].0, pieces[1].1),
        ooo.write_at(pieces[4].0, pieces[4].1),
        ooo.write_at(pieces[0].0, pieces[0].1),
        ooo.write_at(0, b"z"),
        ooo.write_at(64, b"z"),
        ooo.write_at(pieces[2].0, pieces[2].1),
      ],
      [true, false, true, true, true, false, false, true]
    );
    assert_eq!(ooo.finish(), Some(expected.clone()));

    // Short-read truncate + sequential `push_tail` and incomplete rejection.
    let mut short = HashedWindowBuilder::try_new(payload.len()).unwrap();
    let short_ok = [
      short.write_at(0, &payload[..64]),
      short.write_at(64, &payload[64..90]),
      short.write_at(128, &payload[128..192]),
      short.truncate_unhashed(50),
      short.truncate_unhashed(90),
      short.push_tail(&payload[90..150]),
      short.push_tail(&payload[150..]),
    ];
    let mut incomplete = HashedWindowBuilder::try_new(payload.len()).unwrap();
    let incomplete_wrote = incomplete.write_at(0, &payload[..64]);
    assert_eq!(
      (
        short_ok,
        short.finish(),
        incomplete_wrote,
        incomplete.finish()
      ),
      (
        [true, true, true, false, true, true, true],
        Some(expected),
        true,
        None
      )
    );
  }

  /// W11-A (`tests-assert-behaviour`): verifies `ContentStore::bring_back_hashed` refuses
  /// non-away windows, bit-flips, and wrong-length slices, and brings back valid windows while
  /// moving `hashed_bring_backs` (non-vacuity).
  #[test]
  fn w11a_bring_back_hashed_verifies_exact_digest_and_counts_non_vacuity() {
    let payload = patterned(4 * 64 + 19);
    let expected = Hashed::of(payload.clone());
    let mut store = ContentStore::new(4096, 512).unwrap();
    let id = store.put(&payload).unwrap();
    let marked = store.mark_landed(&id);
    let while_present = store.bring_back_hashed(&id, expected.as_ref());
    store.let_go(&id).unwrap();

    let mut flipped = payload.clone();
    flipped[100] ^= 0x01;
    let bad_hash = Hashed::of(flipped);
    let short_hash = Hashed::of(payload[..payload.len() - 1].to_vec());
    assert_eq!(
      (
        marked,
        while_present,
        store.bring_back_hashed(&id, bad_hash.as_ref()),
        store.bring_back_hashed(&id, short_hash.as_ref()),
        store.is_away(&id),
        store.counters().hashed_bring_backs,
      ),
      (
        true,
        Err(ContentRefused::NotHeld),
        Err(ContentRefused::NotHeld),
        Err(ContentRefused::NotHeld),
        true,
        0,
      )
    );
    store.bring_back_hashed(&id, expected.as_ref()).unwrap();
    assert_eq!(
      (
        store.is_away(&id),
        store.counters().hashed_bring_backs,
        store.bytes_of(&id).as_deref(),
      ),
      (false, 1, Some(payload.as_slice()))
    );
  }
}
