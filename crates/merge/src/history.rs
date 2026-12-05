//! A green's content history, copy-on-write (W2; §4.16 "Splice": "splices accepted ops into a new version by
//! extent-list surgery without copying bytes"): each version of a file is a list of pieces, each a run of bytes in an
//! immutable chunk, so a version that changes a few bytes of a file shares every unchanged run with the version
//! before it and holds only the bytes it added.
//!
//! **Why.** The engine kept a whole copy of a file's new value in its history at every version that changed it, and
//! admission charged the whole previous file to each submit (`Green::history_reservation`), so a one-byte overwrite
//! of a large file retained the file. Behind a work that holds the reachable floor, the retention cap then refused
//! submits after cap / file size versions however little each changed: 2,410 to 2,456 `BudgetExceeded` in every
//! 3,000-client rung over `kernel/` (2026-11-07, the Studio).
//!
//! **What it holds.** [`Chunks`] is an arena of immutable byte runs with a reference count each (handles and counts,
//! no shared-ownership pointer, CLAUDE.md R2); a chunk is freed when the last piece naming it goes. A [`Value`] is the
//! pieces and the length. A path's latest value is its file's current block, named whole; its earlier values are pieces
//! of that block where they still hold its bytes and of small owned chunks where they do not ([`reanchor`]).
//!
//! **The bound.** A value whose piece list would cost more than its bytes is stored as one owned chunk instead
//! (compaction, at each re-anchor): a version never costs more than a whole copy, which is what every version cost
//! before, and a file edited in many places is rewritten once its pieces outweigh it. No constant: the rule is the two
//! sizes.
//!
//! **A chunk may be a file's block (A-728, step S2 of A-723's content-once plan; D-28, §4.11).** A value stored whole
//! (a path's first change, the bytes it held before its first recorded change, a checkpoint's restored file, and every
//! change that shares nothing with the value before it: each push and import replaces files whole) names the file's
//! own block of [`crate::dims::Blocks`] as its one chunk, holding one holder of it, instead of copying the file's bytes
//! into a chunk of its own. The history's latest value then is the file's block, and the green holds the file once. When
//! a later version replaces the file, the map lets the block go and the history's hold keeps it, now as the earlier
//! version's bytes: nothing is copied either way. Before, the history copied every byte a change added beside the file:
//! a Subversion import of 1,000 revisions held 234.8 MiB of chunks beside about 585 MB of blocks (A-723).
//!
//! **Anchored on the newest block (A-793, replacing A-728 part 2's splice and seal).** A change to a file makes its
//! new block; [`reanchor`] walks the change's ops over the value it supersedes, as the engine's `apply` does, to find
//! the runs the change kept and where each now lies in the new block, checked against the new block byte for byte (a
//! change whose ops do not reproduce it, an op whose post-state was shorter than it declared, which `apply` clamps, is
//! treated as a whole replace). Every piece of every earlier value of the path that lies in a kept run is moved to the
//! same bytes in the new block; what is left of each earlier block is the bytes the change overwrote or removed, which
//! the earlier versions still read, and a block only this history holds is cut to them (copied into one owned chunk)
//! and let go. So a 64-byte overwrite of a 16 KiB file retains 64 bytes and a few pieces, not the file.
//!
//! *Why.* A-728 part 2 anchored the chain the other way: the first value named the earlier block whole and each later
//! one shared runs of it, so every file a change touched kept its earlier block while any reader held the floor. At
//! 100,000 clients over the Linux kernel that was about 73 KB of retention for each accepted version, which wrote 256
//! bytes, and the green's cap (373 MB) refused 94,877 of the 100,000 submits `BudgetExceeded` after 5,123 accepts
//! (goal 86b, 2026-11-20, the Studio). *Cost.* A change re-anchors every value its path's history holds, its pieces in
//! the kept runs; that is the path's own history since the floor, which the verdict's `intervening` already walks.
//! *Kept as before.* A whole replace keeps nothing of the earlier value, so the earlier block stays as that version's
//! bytes; a block another holder keeps (a branch, the identity table) or another path's value names is never cut.
//!
//! **A layered anchor (A-809, fixing A-803; main's order of 2026-11-21 02:37, w-fed-move's option 1).** The anchor is
//! re-anchored in full only by a change that moves bytes (an insert, a delete, a truncate or an extend), and by one that
//! keeps nothing or changes nothing. A change that only overwrites bytes inside the file keeps the path's anchor chunk
//! and changes what it names: the bytes it overwrote, as they were, are copied into one owned chunk as the anchor's
//! next *layer* (numbered, found by an interval index on their offsets), the anchor names the new block, the old block
//! is let go, and the superseded latest value's one piece reads the anchor at that layer's number (its *epoch*). No
//! other value is walked: O(log + the bytes overwritten), where the full re-anchor walked every value of the path's
//! history, which grew with history while a reader pinned the floor (A-803: 7.9 to 231 values a verdict over 10^5
//! versions).
//! - *Reading.* A piece at epoch `e` of an anchor reads the anchor's bytes overlaid by its layers numbered `e` or later,
//!   the lowest number covering a byte giving it (the bytes as they were when its value was its path's latest). A piece
//!   at [`CURRENT`] reads the chunk as it is; every reader resolves a value's pieces to concrete runs first
//!   ([`Value::concrete`]), O(log + the layers over each piece).
//! - *Epochs.* A value that becomes history reads its anchor at the anchor's next layer number: the superseded latest
//!   at the layer the change makes, and every value a full re-anchor moves to a new anchor at 0. Only the latest value
//!   reads its own anchor at `CURRENT`, so swapping the anchor's block changes only what history reads through layers.
//! - *A full re-anchor* first resolves every value's layered pieces touching the superseded anchor into concrete runs
//!   naming the anchor and the layers' owned chunks ([`flatten_touching`]), leaving unrelated prior anchors untouched,
//!   then runs as before; the layers no piece reads any more go as the pieces do.
//! - *Bounded.* A layer numbered below the least epoch any piece reads its anchor at is read by none and dropped
//!   ([`Chunks::prune`]), so folding the values that read it frees it; an anchor freed frees its layers. A layer costs
//!   its bytes (owned, as A-793's cut copied them) and its entries ([`LAYER_BYTES`], counted with the chunks, as a
//!   value's list is).
//! - *An SDK edit's replacement* (a delete and an insert of one length at one offset) is an overwrite there and takes
//!   the layered path (A-811); a read takes each start's layers in number order only while they reach further, so a
//!   range overwritten m times at one offset reads through one layer ([`Layers::candidates`], A-811).
//! - *A block another holder keeps* (a branch's map, the identity table) is not named by a layer: the change copies
//!   what it overwrote and lets its hold go, so the history holds the overwritten bytes whoever else holds the block
//!   (the full re-anchor keeps such a block whole).
//! - *The oracle* is the full re-anchor itself: `engine::history_block_tests`'
//!   `the_layered_anchor_reads_as_the_full_reanchor_through_folds_and_checkpoints` runs generated histories on a green
//!   taking layers and a twin taking only the full re-anchor (`FULL_REANCHOR_ONLY`, a test's switch).
//!
//! **Lifetimes.** The blocks live in the files' arena, which a lineage's greens share and lend ([`crate::dims`], "Arenas
//! are lent"), while the chunks are the green's own. A lineage member is read and written only while lent, its arenas
//! then the lineage's, so a block a chunk names is always in the arena at hand; a green made at another's version starts
//! with no history; a dropped value lets its block go into the same arena; and a retired green gives its chunks' holds
//! back a chunk a step ([`Chunks::release_step`]). Every function that reads a value's bytes takes the blocks with the
//! chunks.

use crate::byte_places::{BytePlaces, FIRST_PLACE_BYTES, IDENTITIES, Place};
use crate::dims::{Block, Blocks};
use crate::ops_doc::{Op, OpKind};
use crate::piece_tree::{NODE_BYTES as TREE_NODE_BYTES, Part, PieceTrees, Run, Version};

/// Format: source-id offset separating direct owned chunks (`chunk + 1`) from byte identities
/// (`IDENTITIES == 0`) inside a [`Version`] tree (A-818 piece 2b).
const CHUNK_SOURCE_OFFSET: usize = 1;

/// Format: `BytePlaces` node+entry pairs after initializing a path and splitting once for a
/// single-op insert (kept prefix, inserted run, kept suffix).
const PROMOTION_INITIAL_PLACES: usize = 3;

/// Format: `PieceTrees` nodes after promoting `latest` (1 node) and rebuilding a single-op
/// 3-part insert (3 nodes).
const PROMOTION_INITIAL_TREE_NODES: usize = 4;

/// Derived: upper bound on `BytePlaces` node+entry pair equivalents added per content op
/// (`remove_range` adds <= 2 pairs since `NODE_BYTES >= LOGGED_BYTES`; `insert_added` adds <= 2 pairs).
const PLACES_PAIRS_PER_OP: usize = 4;

/// Derived: upper bound on newly live `PieceTrees` nodes per `slice` (`2` AVL splits, each
/// walking at most `3 * height` spine/join/rotation nodes).
const SLICE_NODES_PER_HEIGHT: usize = 6;

/// Derived: constant term per `PieceTrees::slice` (`2` splits, at most `5` base/rotation nodes).
const SLICE_NODES_BASE: usize = 5;

/// Derived: upper bound on newly live `PieceTrees` nodes per `PieceTrees::concat` (`split_last`
/// <= `2 * height` plus `join` <= `height`).
const CONCAT_NODES_PER_HEIGHT: usize = 3;

/// Derived: fixed metadata overhead of initializing a [`PathTree`] plus its first single-op
/// 3-part edit, before amortizing across shared-anchor values.
const PROMOTE_BASE_BYTES: usize =
  FIRST_PLACE_BYTES * PROMOTION_INITIAL_PLACES + TREE_NODE_BYTES * PROMOTION_INITIAL_TREE_NODES;

/// Derived: minimum values sharing a `Repr::Pieces` anchor before an offset-shifting edit promotes
/// to a [`PathTree`]. Equals [`PROMOTE_BASE_BYTES`] divided by one single-op `Repr::Pieces` split
/// (`2 * PIECE_BYTES` per value), rounded up (R3: derived from struct sizes, zero magic constants).
const PROMOTE_MIN_VALUES: usize = PROMOTE_BASE_BYTES.div_ceil(PIECE_BYTES * 2);

/// Exact AVL height upper bound for a tree of `nodes` nodes: the largest height `h` whose
/// minimum-size AVL (Fibonacci) tree `F_{h+2} - 1` fits within `nodes`
/// (Adelson-Velsky & Landis 1962, tier A).
fn avl_max_height(nodes: usize) -> usize {
  let mut prev = 1usize;
  let mut curr = 2usize;
  let mut height = 0usize;
  while curr.saturating_sub(1) <= nodes {
    height = height.saturating_add(1);
    let Some(next) = prev.checked_add(curr) else {
      break;
    };
    prev = curr;
    curr = next;
  }
  height
}

/// Derived: upper bound on newly live [`PieceTrees`] nodes added by one `PieceTrees::rebuild`
/// from a tree of at most `runs` runs across `ops` content ops (`<= ops + 1` kept slices,
/// `<= ops` added singletons, `<= 2 * ops` concats), taking the tighter of the rebuilt tree's
/// total run count (`runs + 2 * ops`) and the AVL path-copying bound (`O(ops * log(runs))`).
fn rebuild_nodes_bound(runs: usize, ops: usize) -> usize {
  if ops == 0 {
    return 0;
  }
  let after_runs = runs.saturating_add(ops.saturating_mul(2));
  let h_before = avl_max_height(runs);
  let h_after = avl_max_height(after_runs);
  let per_slice = h_before
    .saturating_mul(SLICE_NODES_PER_HEIGHT)
    .saturating_add(SLICE_NODES_BASE);
  let per_concat = h_after
    .saturating_mul(CONCAT_NODES_PER_HEIGHT)
    .saturating_add(2);
  let kept_slices = ops.saturating_add(1).saturating_mul(per_slice);
  let concats = ops.saturating_mul(2).saturating_mul(per_concat);
  let path_copy_bound = kept_slices.saturating_add(ops).saturating_add(concats);
  after_runs.min(path_copy_bound)
}

/// Derived: upper bound on metadata bytes (`BytePlaces` + `PieceTrees`) added by one `tree_step`
/// of `ops` content ops on a `Repr::Tree` value with at most `runs` runs.
fn tree_step_metadata_bound(runs: usize, ops: usize) -> usize {
  if ops == 0 {
    return 0;
  }
  let places_growth = ops
    .saturating_mul(PLACES_PAIRS_PER_OP)
    .saturating_mul(FIRST_PLACE_BYTES);
  let nodes_growth = rebuild_nodes_bound(runs, ops).saturating_mul(TREE_NODE_BYTES);
  places_growth.saturating_add(nodes_growth)
}

/// Generational handle into [`Chunks::tree_versions`] (CLAUDE.md §3: a stale handle is a typed
/// miss, never an alias after slot reuse).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TreeVersionHandle {
  slot: usize,
  generation: u64,
}

/// One slot in [`Chunks::tree_versions`]: a monotonic generation bumped on release so stale
/// handles never alias reused slots, paired with the live `(Version, refs)`.
#[derive(Debug)]
struct TreeVersionSlot {
  generation: u64,
  live: Option<(Version, usize)>,
}

/// Generational handle into [`Chunks::path_trees`] (CLAUDE.md §3: a stale handle is a typed
/// miss, never an alias after slot reuse).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PathTreeHandle {
  slot: usize,
  generation: u64,
}

/// One slot in [`Chunks::path_trees`]: a monotonic generation bumped on retirement so stale
/// handles never alias reused slots, paired with the live [`PathTree`].
#[derive(Debug)]
struct PathTreeSlot {
  generation: u64,
  live: Option<PathTree>,
}

/// Per-path identity-to-location state backing `Repr::Tree` versions (A-818 piece 2b): one anchor
/// chunk naming the path's newest file block, one [`BytePlaces`] index mapping byte identities to
/// current offsets or stored chunks, and a refcount map of live version sequence numbers so
/// folding immediately retires dead stored chunks.
#[derive(Debug)]
struct PathTree {
  /// The chunk slot naming this path's newest file block (swapped in O(1) per edit).
  anchor: usize,
  /// Where each byte identity lives (newest block via treap rank, or stored owned chunk).
  places: BytePlaces,
  /// Next local version number assigned to a change on this path (1, 2, ...).
  next_seq: u64,
  /// Live `Repr::Tree` values per sequence number; the smallest key is the retirement floor.
  live_seqs: std::collections::BTreeMap<u64, usize>,
  /// Upper bound on runs in the latest `Repr::Tree` version (starts at 1 on promotion, increases
  /// by at most `made_parts.len()` per step; clamped by `piece_trees.live()` for AVL height).
  latest_runs: usize,
}

/// A run of a value's bytes: `len` bytes at `at` within chunk `chunk`, read as of `epoch` (module docs, "A layered
/// anchor"): [`CURRENT`] reads the chunk's bytes as they are; an earlier epoch of an anchor chunk reads them as they
/// were before the layers made since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
  /// The chunk.
  chunk: usize,
  /// The run's offset within the chunk.
  at: usize,
  /// The run's length.
  len: usize,
  /// The first of its anchor's layers it reads through; [`CURRENT`] for none.
  epoch: u32,
}

/// Format: the epoch of a piece that reads its chunk as it is, through no layer (module docs, "A layered anchor").
const CURRENT: u32 = u32::MAX;

/// One length-preserving change's bytes of an anchor (module docs, "A layered anchor"): the `len` bytes the change
/// overwrote at its start offset (the key it is held under), as they were, kept at `at` in the owned chunk `chunk`.
#[derive(Clone, Copy, Debug)]
struct Layer {
  /// Its length.
  len: usize,
  /// The owned chunk holding the bytes as they were.
  chunk: usize,
  /// Their offset in it.
  at: usize,
}

/// An anchor chunk's layers (module docs, "A layered anchor"), found by offset through an interval index: by start
/// offset and layer number, the longest layer's length bounding how far before a range a query starts.
#[derive(Debug, Default)]
struct Layers {
  /// Each layer, by (start offset in the anchor, layer number).
  by_start: std::collections::BTreeMap<(usize, u32), Layer>,
  /// Each layer number's start offsets: what a prune drops, oldest first.
  by_number: std::collections::BTreeMap<u32, Vec<usize>>,
  /// The longest layer held: a query for `[from, to)` scans the starts from `from` less this.
  longest: usize,
  /// The longest layer at each start offset: a read takes a start's layers in number order only until one reaches it.
  start_longest: std::collections::BTreeMap<usize, usize>,
  /// The next layer's number.
  next: u32,
  /// How many pieces name the anchor at each epoch below [`CURRENT`]: a layer numbered below the least is read by none.
  epochs: std::collections::BTreeMap<u32, usize>,
}

impl Layers {
  /// The layers that may give a byte of `[start, end)` to a piece read at `epoch`, with how many were examined: each
  /// start offset's layers from `epoch` on, in number order, kept only while each reaches further than those before it
  /// (a byte at a start is given by the lowest-numbered layer there that covers it, so a layer no longer than an earlier
  /// one gives nothing), a start's walk ending at its longest layer. A range overwritten m times at one offset is read
  /// through one layer, not m (A-809's leftover (a)). O(the starts over the range × log).
  fn candidates(
    &self,
    epoch: u32,
    (start, end): (usize, usize),
  ) -> (Vec<(u32, usize, Layer)>, u64) {
    let mut found = Vec::new();
    let mut examined = 0u64;
    let mut cursor = start.saturating_sub(self.longest);
    while let Some(at) = self
      .by_start
      .range((cursor, 0)..(end, 0))
      .next()
      .map(|((at, _), _)| *at)
    {
      let longest_here = self.start_longest.get(&at).copied().unwrap_or(usize::MAX);
      let mut reached = 0usize;
      for (&(_, number), layer) in self.by_start.range((at, epoch)..=(at, CURRENT)) {
        examined = examined.saturating_add(1);
        if layer.len > reached {
          if at.saturating_add(layer.len) > start {
            found.push((number, at, *layer));
          }
          reached = layer.len;
        }
        if reached >= longest_here {
          break;
        }
      }
      let Some(next) = at.checked_add(1) else {
        break;
      };
      cursor = next;
    }
    (found, examined)
  }
}

/// Format: the bytes one layer's entries cost (its record and its keys in both indexes), counted with the chunks.
const LAYER_BYTES: usize = size_of::<Layer>() + 2 * size_of::<(usize, u32)>();

/// Format: the bytes one piece costs in a value's list, the measure compaction weighs against the value's bytes.
pub(crate) const PIECE_BYTES: usize = size_of::<Piece>();

/// Where a chunk's bytes are (module docs, "A chunk may be a file's block").
#[derive(Debug)]
enum Source {
  /// Bytes the history owns.
  Owned(Vec<u8>),
  /// A file's block, of which the chunk holds one holder, and its length (a block never changes): the bytes the chunk
  /// keeps alive, all of which it counts (A-728 part 4, the honest charge).
  Block {
    /// The block.
    block: Block,
    /// Its length.
    len: usize,
  },
}

impl Source {
  /// The bytes the chunk counts: an owned chunk's length, a block's whole length.
  fn len(&self) -> usize {
    match self {
      Source::Owned(bytes) => bytes.len(),
      Source::Block { len, .. } => *len,
    }
  }

  /// The chunk's bytes: none for a block held by its object's name alone (A-760 (b) 4d), which its reader reads
  /// through its plane.
  fn bytes<'a>(&'a self, blocks: &'a Blocks) -> Option<&'a [u8]> {
    match self {
      Source::Owned(bytes) => Some(bytes),
      Source::Block { block, .. } => blocks.bytes(*block),
    }
  }

  /// [`Source::let_go`] for a release: an owned chunk's bytes and a freed block's moved into `reaped`, to be dropped
  /// elsewhere ([`crate::reaped`]).
  fn let_go_reaping(self, blocks: &mut Blocks, reaped: &mut crate::reaped::Reaped) {
    match self {
      Source::Owned(bytes) => reaped.bytes(bytes),
      Source::Block { block, .. } => blocks.release_reaping(block, reaped),
    }
  }

  /// Gives back what the chunk holds: the block's holder, for a block.
  fn let_go(self, blocks: &mut Blocks) {
    if let Source::Block { block, .. } = self {
      blocks.release(block);
    }
  }
}

/// A chunk table's byte counters (A-752 part 3c U9): what a stage keeps of its own while it runs, so a reader between its
/// steps reads the published bytes ([`Chunks::swap_counters`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ChunkCounters {
  bytes: usize,
  named: usize,
  entries: usize,
  tree_places_bytes: usize,
  tree_nodes_bytes: usize,
}

impl ChunkCounters {
  /// The bytes the live chunks hold, owned or named, plus layer entries and piece-tree indexes ([`Chunks::bytes`]).
  pub(crate) fn bytes(&self) -> usize {
    self
      .bytes
      .saturating_add(self.entries)
      .saturating_add(self.tree_places_bytes)
      .saturating_add(self.tree_nodes_bytes)
  }
}

/// The arena of immutable chunks a green's history values share (module docs).
#[derive(Debug, Default)]
pub(crate) struct Chunks {
  /// Each slot's source and the pieces naming it; `None` once freed.
  slots: Vec<Option<(Source, usize)>>,
  /// Freed slots, reused first.
  free: Vec<usize>,
  /// The bytes the live chunks hold, owned or named.
  bytes: usize,
  /// The bytes of the live chunks that are files' blocks (A-728).
  named: usize,
  /// Each anchor chunk's layers (module docs, "A layered anchor"), by chunk.
  layers: std::collections::BTreeMap<usize, Layers>,
  /// The bytes the layers' entries cost ([`LAYER_BYTES`] each): retained, as a value's list is, never owned.
  entries: usize,
  /// The layers reads have examined, in all: the non-vacuity counter of a read's cost through layers.
  examined: std::cell::Cell<u64>,
  /// Persistent AVL piece trees shared across tree-backed history versions (A-818 piece 2b).
  piece_trees: PieceTrees,
  /// Refcounted generational handles to [`Version`] roots so [`Value`] is `Clone` for `Dim<Entries>`
  /// path-copying (A-752 part 3c U8) with [`HistoryHolders`] retaining and releasing each handle
  /// alongside chunk holds; stale handles miss safely after slot reuse (CLAUDE.md §3).
  tree_versions: Vec<TreeVersionSlot>,
  /// Freed slots in `tree_versions`.
  free_tree_versions: Vec<usize>,
  /// Per-path byte-identity location indexes backing `Repr::Tree` values; stale handles miss safely
  /// after slot reuse (CLAUDE.md §3).
  path_trees: Vec<PathTreeSlot>,
  /// Freed slots in `path_trees`.
  free_trees: Vec<usize>,
  /// Running byte charge of all live `PathTree::places` indexes.
  tree_places_bytes: usize,
  /// Running byte charge of all live `PieceTrees` nodes (`TREE_NODE_BYTES` per live node), swapped
  /// in [`ChunkCounters`] so published readers between staging steps never see staged node allocations.
  tree_nodes_bytes: usize,
  /// Count of deferred stage repoints that could not be committed at publish ([`apply_repoint`]).
  repoint_refusals: u64,
}

impl Chunks {
  /// Each live chunk's slot and the pieces its count says name it: what a test recounts against the values that hold
  /// them (A-752 part 3c's chunk guard).
  #[cfg(test)]
  pub(crate) fn holds(&self) -> std::collections::BTreeMap<usize, usize> {
    self
      .slots
      .iter()
      .enumerate()
      .filter_map(|(slot, held)| held.as_ref().map(|(_, count)| (slot, *count)))
      .collect()
  }

  /// The layers reads have examined, in all ([`Chunks::resolve_into`]).
  pub(crate) fn layers_examined(&self) -> u64 {
    self.examined.get()
  }

  /// Records a deferred stage repoint that could not be committed at publish ([`apply_repoint`]).
  pub(crate) fn record_repoint_refusal(&mut self) {
    self.repoint_refusals = self.repoint_refusals.saturating_add(1);
  }

  /// Count of deferred stage repoints refused at publish (always 0 on healthy histories).
  pub(crate) fn repoint_refusals(&self) -> u64 {
    self.repoint_refusals
  }

  /// Bytes charged for all live piece-tree nodes and `BytePlaces` indexes.
  fn tree_bytes(&self) -> usize {
    self.tree_places_bytes.saturating_add(self.tree_nodes_bytes)
  }

  /// The bytes the live chunks hold, owned or named, plus layer entries and piece-tree indexes.
  pub(crate) fn bytes(&self) -> usize {
    self
      .bytes
      .saturating_add(self.entries)
      .saturating_add(self.tree_bytes())
  }

  /// Exchanges this table's byte counters with `counters` (A-752 part 3c U9): a stage's in place for its step, the
  /// published back after it. Twice is none.
  pub(crate) fn swap_counters(&mut self, counters: &mut ChunkCounters) {
    std::mem::swap(&mut self.bytes, &mut counters.bytes);
    std::mem::swap(&mut self.named, &mut counters.named);
    std::mem::swap(&mut self.entries, &mut counters.entries);
    std::mem::swap(&mut self.tree_places_bytes, &mut counters.tree_places_bytes);
    std::mem::swap(&mut self.tree_nodes_bytes, &mut counters.tree_nodes_bytes);
  }

  /// This table's byte counters, copied: where a stage's begin.
  pub(crate) fn counters(&self) -> ChunkCounters {
    ChunkCounters {
      bytes: self.bytes,
      named: self.named,
      entries: self.entries,
      tree_places_bytes: self.tree_places_bytes,
      tree_nodes_bytes: self.tree_nodes_bytes,
    }
  }

  /// The bytes the live chunks own: what the history copied (A-728: none for a value stored whole).
  pub(crate) fn owned_bytes(&self) -> usize {
    self.bytes.saturating_sub(self.named)
  }

  /// One chunk of a retired green's history given back: its slot freed and, for a file's block, the block's holder let
  /// go (module docs, "Lifetimes"). False once no chunk is left. Every value naming the chunks is dropped with the green.
  /// What the chunk held, and at the end the arena's emptied lists, are moved into `reaped`, never dropped here (A-920,
  /// [`crate::reaped`]).
  pub(crate) fn release_step(
    &mut self,
    blocks: &mut Blocks,
    reaped: &mut crate::reaped::Reaped,
  ) -> bool {
    let Some(slot) = self.slots.pop() else {
      self.released_lists(reaped);
      return false;
    };
    if let Some((source, _)) = slot {
      source.let_go_reaping(blocks, reaped);
    }
    true
  }

  /// A released arena's emptied lists, each holding an allocation, moved into `reaped` whole; its counts cleared.
  fn released_lists(&mut self, reaped: &mut crate::reaped::Reaped) {
    if self.slots.capacity() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.slots)));
    }
    if self.free.capacity() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.free)));
    }
    if !self.layers.is_empty() {
      reaped.whole(Box::new(std::mem::take(&mut self.layers)));
    }
    self.released_tree_lists(reaped);
    self.tree_places_bytes = 0;
    self.tree_nodes_bytes = 0;
    self.entries = 0;
    self.bytes = 0;
    self.named = 0;
  }

  /// A released arena's piece-tree lists and version table, moved into `reaped` whole.
  fn released_tree_lists(&mut self, reaped: &mut crate::reaped::Reaped) {
    let had_trees = self.path_trees.capacity() > 0;
    if had_trees {
      reaped.whole(Box::new(std::mem::take(&mut self.path_trees)));
    }
    if self.free_trees.capacity() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.free_trees)));
    }
    if self.tree_versions.capacity() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.tree_versions)));
    }
    if self.free_tree_versions.capacity() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.free_tree_versions)));
    }
    if had_trees || self.piece_trees.live() > 0 {
      reaped.whole(Box::new(std::mem::take(&mut self.piece_trees)));
    }
  }

  /// Whether no chunk is left to give back ([`Chunks::release_step`]).
  pub(crate) fn is_released(&self) -> bool {
    self.slots.is_empty()
  }

  /// The bytes of the distinct chunks `values` name, counted from the values themselves: the recount the arena's
  /// running total is held to (a chunk no value names is a leak, a value naming a freed chunk a double release).
  pub(crate) fn referenced_bytes<'a>(&self, values: impl Iterator<Item = &'a Value>) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    let mut seen_trees = std::collections::BTreeSet::new();
    let mut seen_tree_nodes = std::collections::BTreeSet::new();
    for value in values {
      match &value.repr {
        Repr::Pieces(pieces) => {
          for piece in pieces {
            seen.insert(piece.chunk);
          }
        }
        Repr::Tree {
          tree,
          version,
          extra_chunks,
          ..
        } => {
          seen_trees.insert(*tree);
          if let Some(ver) = self.tree_version(*version) {
            self.piece_trees.reachable_nodes(ver, &mut seen_tree_nodes);
          }
          seen.extend(extra_chunks.iter().copied());
        }
      }
    }
    let mut places_bytes = 0usize;
    for tree in seen_trees {
      if let Some(path_tree) = self.path_tree(tree) {
        seen.insert(path_tree.anchor);
        seen.extend(path_tree.places.stored_chunks());
        places_bytes = places_bytes.saturating_add(path_tree.places.bytes());
      }
    }
    // An anchor's layers are held by the anchor: their owned chunks and their entries.
    let mut entries = 0usize;
    let anchors: Vec<usize> = seen.iter().copied().collect();
    for anchor in anchors {
      if let Some(layers) = self.layers.get(&anchor) {
        entries = entries.saturating_add(layers.by_start.len());
        seen.extend(layers.by_start.values().map(|layer| layer.chunk));
      }
    }
    seen
      .into_iter()
      .filter_map(|chunk| self.slots.get(chunk).and_then(Option::as_ref))
      .map(|(source, _)| source.len())
      .sum::<usize>()
      .saturating_add(entries.saturating_mul(LAYER_BYTES))
      .saturating_add(places_bytes)
      .saturating_add(seen_tree_nodes.len().saturating_mul(TREE_NODE_BYTES))
  }

  /// Allocates a generational `PathTree` slot and charges its `BytePlaces` index.
  fn alloc_path_tree(&mut self, path_tree: PathTree) -> PathTreeHandle {
    self.tree_places_bytes = self
      .tree_places_bytes
      .saturating_add(path_tree.places.bytes());
    if let Some(id) = self.free_trees.pop()
      && let Some(slot) = self.path_trees.get_mut(id)
    {
      slot.live = Some(path_tree);
      return PathTreeHandle {
        slot: id,
        generation: slot.generation,
      };
    }
    let id = self.path_trees.len();
    self.path_trees.push(PathTreeSlot {
      generation: 0,
      live: Some(path_tree),
    });
    PathTreeHandle {
      slot: id,
      generation: 0,
    }
  }

  /// Borrows the [`PathTree`] stored under generational handle `handle`, returning `None` on
  /// generation mismatch or retired slot.
  fn path_tree(&self, handle: PathTreeHandle) -> Option<&PathTree> {
    let slot = self.path_trees.get(handle.slot)?;
    if slot.generation != handle.generation {
      return None;
    }
    slot.live.as_ref()
  }

  /// Mutably borrows the [`PathTree`] stored under generational handle `handle`, returning `None`
  /// on generation mismatch or retired slot.
  fn path_tree_mut(&mut self, handle: PathTreeHandle) -> Option<&mut PathTree> {
    let slot = self.path_trees.get_mut(handle.slot)?;
    if slot.generation != handle.generation {
      return None;
    }
    slot.live.as_mut()
  }

  /// Temporarily removes the [`PathTree`] under `handle` without advancing its generation, to be
  /// restored via [`Chunks::put_path_tree`].
  fn take_path_tree(&mut self, handle: PathTreeHandle) -> Option<PathTree> {
    let slot = self.path_trees.get_mut(handle.slot)?;
    if slot.generation != handle.generation {
      return None;
    }
    slot.live.take()
  }

  /// Restores a [`PathTree`] previously removed via [`Chunks::take_path_tree`] when `handle`'s
  /// generation still matches.
  fn put_path_tree(&mut self, handle: PathTreeHandle, path_tree: PathTree) {
    if let Some(slot) = self.path_trees.get_mut(handle.slot)
      && slot.generation == handle.generation
    {
      slot.live = Some(path_tree);
    }
  }

  /// Permanently retires `handle`'s [`PathTree`], advancing its slot's generation before returning
  /// the slot to `free_trees` (retiring the slot on wrap so stale handles never alias).
  fn retire_path_tree(&mut self, handle: PathTreeHandle) -> Option<PathTree> {
    let slot = self.path_trees.get_mut(handle.slot)?;
    if slot.generation != handle.generation {
      return None;
    }
    let taken = slot.live.take()?;
    if let Some(next_gen) = slot.generation.checked_add(1) {
      slot.generation = next_gen;
      self.free_trees.push(handle.slot);
    }
    Some(taken)
  }

  /// Upper bound on retained history bytes added when a change of `ops` content ops supersedes a
  /// path's latest value across all three representations (`Repr::Pieces`, `promote_and_step`, and
  /// `Repr::Tree` / `tree_step`).
  pub(crate) fn superseded_bytes(&self, history: &[(u64, Option<Value>)], ops: usize) -> usize {
    let Some(latest) = history.last().and_then(|(_, value)| value.as_ref()) else {
      return 0;
    };
    match &latest.repr {
      Repr::Tree { tree, .. } => self.tree_superseded_bytes(*tree, latest.len, ops),
      Repr::Pieces(_) => self.pieces_superseded_bytes(history, latest, ops),
    }
  }

  /// Upper bound when `latest` is already `Repr::Tree`: covers `tree_step` and whole-replace fallback.
  fn tree_superseded_bytes(&self, tree: PathTreeHandle, latest_len: usize, ops: usize) -> usize {
    let live_nodes = self
      .tree_nodes_bytes
      .checked_div(TREE_NODE_BYTES)
      .unwrap_or(0);
    let runs = self
      .path_tree(tree)
      .map_or(0, |path_tree| path_tree.latest_runs)
      .min(live_nodes);
    latest_len.saturating_add(tree_step_metadata_bound(runs, ops))
  }

  /// Upper bound when `latest` is `Repr::Pieces`: covers layered `overlay`, full `Repr::Pieces`
  /// `reanchor` (including layer flattening), and `promote_and_step` once the anchor meets
  /// [`PROMOTE_MIN_VALUES`].
  fn pieces_superseded_bytes(
    &self,
    history: &[(u64, Option<Value>)],
    latest: &Value,
    ops: usize,
  ) -> usize {
    let values = history.iter().filter(|(_, value)| value.is_some()).count();
    let split = values
      .saturating_mul(ops.saturating_add(1))
      .saturating_mul(2)
      .saturating_mul(PIECE_BYTES)
      .max(ops.saturating_mul(LAYER_BYTES));
    let mut bound = latest
      .list_bytes()
      .saturating_add(latest.len)
      .saturating_add(split);
    let [piece] = latest.pieces_slice() else {
      return bound;
    };
    if piece.epoch != CURRENT || piece.at != 0 || piece.len != latest.len {
      return bound;
    }
    let anchor = piece.chunk;
    let layers = self
      .layers
      .get(&anchor)
      .map_or(0, |held| held.by_start.len());
    if layers > 0 {
      bound = bound.saturating_add(self.anchor_flatten_bound(history, anchor, layers));
    }
    let touching = history
      .iter()
      .filter_map(|(_, value)| value.as_ref())
      .filter(|value| value.pieces_slice().iter().any(|p| p.chunk == anchor))
      .count();
    if ops > 0 && touching >= PROMOTE_MIN_VALUES {
      let promote = self.promote_reservation_bound(history, (anchor, layers), (latest.len, ops));
      bound = bound.max(promote);
    }
    bound
  }

  /// Upper bound on net piece-list bytes `flatten` can add to earlier `Repr::Pieces` values
  /// reading `anchor` through `layers` layers (compacted at `value.len`).
  fn anchor_flatten_bound(
    &self,
    history: &[(u64, Option<Value>)],
    anchor: usize,
    layers: usize,
  ) -> usize {
    let mut extra = 0usize;
    let earlier = history.len().saturating_sub(1);
    for value in history
      .get(..earlier)
      .unwrap_or_default()
      .iter()
      .filter_map(|(_, value)| value.as_ref())
    {
      let layered_pieces = value
        .pieces_slice()
        .iter()
        .filter(|piece| piece.chunk == anchor && piece.epoch != CURRENT)
        .count();
      if layered_pieces > 0 {
        let split_bytes = layered_pieces
          .saturating_mul(layers)
          .saturating_mul(2)
          .saturating_mul(PIECE_BYTES);
        extra = extra.saturating_add(split_bytes.min(value.len));
      }
    }
    extra
  }

  /// Upper bound on retained history bytes added by `promote_and_step` for `anchor`: copied bytes
  /// (`<= latest_len`), converting earlier touching values (each capped at `value.len + PIECE_BYTES`
  /// via compaction), promoting `latest` (1 node), initializing `BytePlaces`, and stepping once.
  fn promote_reservation_bound(
    &self,
    history: &[(u64, Option<Value>)],
    (anchor, layers): (usize, usize),
    (latest_len, ops): (usize, usize),
  ) -> usize {
    let mut convert_delta = 0usize;
    let earlier = history.len().saturating_sub(1);
    for value in history
      .get(..earlier)
      .unwrap_or_default()
      .iter()
      .filter_map(|(_, value)| value.as_ref())
    {
      let pieces = value.pieces_slice();
      if !pieces.iter().any(|piece| piece.chunk == anchor) {
        continue;
      }
      let layered_pieces = pieces
        .iter()
        .filter(|piece| piece.chunk == anchor && piece.epoch != CURRENT)
        .count();
      let flat_pieces = pieces
        .len()
        .saturating_add(layered_pieces.saturating_mul(layers).saturating_mul(2));
      let after = flat_pieces
        .saturating_mul(TREE_NODE_BYTES)
        .min(value.len.saturating_add(PIECE_BYTES));
      let before = pieces.len().saturating_mul(PIECE_BYTES);
      convert_delta = convert_delta.saturating_add(after.saturating_sub(before));
    }
    latest_len
      .saturating_add(convert_delta)
      .saturating_add(TREE_NODE_BYTES)
      .saturating_add(FIRST_PLACE_BYTES)
      .saturating_add(tree_step_metadata_bound(1, ops))
  }

  /// Adjusts [`Chunks::tree_nodes_bytes`] by the exact delta in `piece_trees.live()`.
  fn adjust_tree_nodes_bytes(&mut self, live_before: usize, live_after: usize) {
    if live_after >= live_before {
      let added = live_after
        .saturating_sub(live_before)
        .saturating_mul(TREE_NODE_BYTES);
      self.tree_nodes_bytes = self.tree_nodes_bytes.saturating_add(added);
    } else {
      let freed = live_before
        .saturating_sub(live_after)
        .saturating_mul(TREE_NODE_BYTES);
      self.tree_nodes_bytes = self.tree_nodes_bytes.saturating_sub(freed);
    }
  }

  /// Allocates a refcounted generational handle holding an empty placeholder [`Version`] (0 nodes),
  /// populated at publish via [`Chunks::fill_tree_version`].
  fn alloc_empty_tree_version(&mut self) -> TreeVersionHandle {
    self.alloc_tree_version(PieceTrees::empty())
  }

  /// Builds a [`Version`] from `runs`, charges its node delta into [`Chunks::tree_nodes_bytes`],
  /// and returns a refcounted generational handle.
  fn alloc_tree_version_of_runs(&mut self, runs: &[Run]) -> Option<TreeVersionHandle> {
    let live_before = self.piece_trees.live();
    let made = self.piece_trees.of_runs(runs).ok()?;
    let live_after = self.piece_trees.live();
    self.adjust_tree_nodes_bytes(live_before, live_after);
    Some(self.alloc_tree_version(made))
  }

  /// Allocates a refcounted generational handle for `version` (starting with 1 holder).
  fn alloc_tree_version(&mut self, version: Version) -> TreeVersionHandle {
    if let Some(id) = self.free_tree_versions.pop()
      && let Some(slot) = self.tree_versions.get_mut(id)
    {
      slot.live = Some((version, 1));
      return TreeVersionHandle {
        slot: id,
        generation: slot.generation,
      };
    }
    let id = self.tree_versions.len();
    self.tree_versions.push(TreeVersionSlot {
      generation: 0,
      live: Some((version, 1)),
    });
    TreeVersionHandle {
      slot: id,
      generation: 0,
    }
  }

  /// Borrows the [`Version`] stored under generational handle `handle`, returning `None` on
  /// generation mismatch or freed slot.
  fn tree_version(&self, handle: TreeVersionHandle) -> Option<&Version> {
    let slot = self.tree_versions.get(handle.slot)?;
    if slot.generation != handle.generation {
      return None;
    }
    slot.live.as_ref().map(|(version, _)| version)
  }

  /// Adds one holder to `tree_versions[handle]` when the handle's generation matches.
  fn retain_tree_version(&mut self, handle: TreeVersionHandle) {
    if let Some(slot) = self.tree_versions.get_mut(handle.slot)
      && slot.generation == handle.generation
      && let Some((_, refs)) = slot.live.as_mut()
    {
      *refs = refs.saturating_add(1);
    }
  }

  /// Releases one holder of `tree_versions[handle]`, bumping generation and freeing its
  /// [`Version`] when the last holder goes so stale handles never alias reused slots.
  fn release_tree_version(&mut self, handle: TreeVersionHandle) {
    let Some(slot) = self.tree_versions.get_mut(handle.slot) else {
      return;
    };
    if slot.generation != handle.generation {
      return;
    }
    let last = match slot.live.as_mut() {
      Some((_, refs)) => {
        *refs = refs.saturating_sub(1);
        *refs == 0
      }
      None => false,
    };
    if last && let Some((version, _)) = slot.live.take() {
      if let Some(next_gen) = slot.generation.checked_add(1) {
        slot.generation = next_gen;
        self.free_tree_versions.push(handle.slot);
      }
      let live_before = self.piece_trees.live();
      self.piece_trees.release(version);
      let live_after = self.piece_trees.live();
      self.adjust_tree_nodes_bytes(live_before, live_after);
    }
  }

  /// Rebuilds a [`Version`] from `prev` via `parts` and installs it in place inside `target`'s
  /// reserved slot, updating [`Chunks::tree_nodes_bytes`] by the exact node delta.
  fn fill_tree_version(
    &mut self,
    prev: TreeVersionHandle,
    target: TreeVersionHandle,
    parts: &[Part],
  ) -> Option<()> {
    let live_before = self.piece_trees.live();
    let made = {
      let prev_slot = self.tree_versions.get(prev.slot)?;
      if prev_slot.generation != prev.generation {
        return None;
      }
      let (prev_ver, _) = prev_slot.live.as_ref()?;
      self.piece_trees.rebuild(prev_ver, parts).ok()?
    };
    let target_slot = self.tree_versions.get_mut(target.slot);
    let installed = target_slot
      .filter(|slot| slot.generation == target.generation)
      .and_then(|slot| slot.live.as_mut());
    let Some((existing, _)) = installed else {
      self.piece_trees.release(made);
      return None;
    };
    let previous = std::mem::replace(existing, made);
    self.piece_trees.release(previous);
    let live_after = self.piece_trees.live();
    self.adjust_tree_nodes_bytes(live_before, live_after);
    Some(())
  }

  /// Resolves a byte range `[from, from + len)` of a `Repr::Tree` version into concrete `Piece`s.
  fn resolve_tree_range(
    &self,
    tree: PathTreeHandle,
    version: TreeVersionHandle,
    (from, len): (usize, usize),
    out: &mut Vec<Piece>,
  ) -> Option<()> {
    if len == 0 {
      return Some(());
    }
    let path_tree = self.path_tree(tree)?;
    let version = self.tree_version(version)?;
    let from_u64 = u64::try_from(from).ok()?;
    let len_u64 = u64::try_from(len).ok()?;
    let mut failed = false;
    self
      .piece_trees
      .read(version, (from_u64, len_u64), &mut |run| {
        if failed {
          return;
        }
        if run.source == IDENTITIES {
          if path_tree
            .places
            .locate((run.at, run.len), &mut |place| match place {
              Place::Current { at, len } => {
                if let (Ok(at), Ok(len)) = (usize::try_from(at), usize::try_from(len)) {
                  out.push(Piece {
                    chunk: path_tree.anchor,
                    at,
                    len,
                    epoch: CURRENT,
                  });
                } else {
                  failed = true;
                }
              }
              Place::Stored { chunk, at, len } => {
                if let (Ok(at), Ok(len)) = (usize::try_from(at), usize::try_from(len)) {
                  out.push(Piece {
                    chunk,
                    at,
                    len,
                    epoch: CURRENT,
                  });
                } else {
                  failed = true;
                }
              }
            })
            .is_err()
          {
            failed = true;
          }
        } else {
          let chunk = run.source.saturating_sub(CHUNK_SOURCE_OFFSET);
          if let (Ok(at), Ok(len)) = (usize::try_from(run.at), usize::try_from(run.len)) {
            out.push(Piece {
              chunk,
              at,
              len,
              epoch: CURRENT,
            });
          } else {
            failed = true;
          }
        }
      })
      .ok()?;
    (!failed).then_some(())
  }

  /// Adds a chunk holding `bytes`, named by no piece yet.
  fn add(&mut self, bytes: Vec<u8>) -> usize {
    self.add_source(Source::Owned(bytes))
  }

  /// Adds a chunk from `source`, named by no piece yet.
  fn add_source(&mut self, source: Source) -> usize {
    let len = source.len();
    self.bytes = self.bytes.saturating_add(len);
    if matches!(source, Source::Block { .. }) {
      self.named = self.named.saturating_add(len);
    }
    if let Some(chunk) = self.free.pop()
      && let Some(slot) = self.slots.get_mut(chunk)
    {
      *slot = Some((source, 0));
      return chunk;
    }
    self.slots.push(Some((source, 0)));
    self.slots.len().saturating_sub(1)
  }

  /// One more piece names `chunk`.
  fn retain(&mut self, chunk: usize) {
    if let Some(Some((_, refs))) = self.slots.get_mut(chunk) {
      *refs = refs.saturating_add(1);
    }
  }

  /// One piece naming `chunk` is gone; the chunk is freed with its last, a block's holder let go with it.
  fn release(&mut self, chunk: usize, blocks: &mut Blocks) {
    let Some(slot) = self.slots.get_mut(chunk) else {
      return;
    };
    let last = match slot {
      Some((_, refs)) => {
        *refs = refs.saturating_sub(1);
        *refs == 0
      }
      None => false,
    };
    if !last {
      return;
    }
    if let Some((source, _)) = slot.take() {
      let len = source.len();
      self.bytes = self.bytes.saturating_sub(len);
      if matches!(source, Source::Block { .. }) {
        self.named = self.named.saturating_sub(len);
      }
      source.let_go(blocks);
      self.free.push(chunk);
      // An anchor goes with its layers: their holds on their owned chunks given back.
      if let Some(layers) = self.layers.remove(&chunk) {
        self.drop_layers(layers, blocks);
      }
    }
  }

  /// Gives back what `layers` hold: each entry's hold on its owned chunk, and the entries' count.
  fn drop_layers(&mut self, layers: Layers, blocks: &mut Blocks) {
    for layer in layers.by_start.values() {
      self.entries = self.entries.saturating_sub(LAYER_BYTES);
      self.release(layer.chunk, blocks);
    }
  }

  /// One more piece names `piece`'s chunk at its epoch.
  fn retain_piece(&mut self, piece: &Piece) {
    self.retain(piece.chunk);
    if piece.epoch != CURRENT {
      let count = self
        .layers
        .entry(piece.chunk)
        .or_default()
        .epochs
        .entry(piece.epoch)
        .or_default();
      *count = count.saturating_add(1);
    }
  }

  /// `piece` no longer names its chunk: its epoch's count falls, the layers no piece reads any more are dropped
  /// ([`Chunks::prune`]), and the chunk is released.
  fn release_piece(&mut self, piece: &Piece, blocks: &mut Blocks) {
    if piece.epoch != CURRENT
      && let Some(layers) = self.layers.get_mut(&piece.chunk)
      && let Some(count) = layers.epochs.get_mut(&piece.epoch)
    {
      *count = count.saturating_sub(1);
      if *count == 0 {
        layers.epochs.remove(&piece.epoch);
      }
      self.prune(piece.chunk, blocks);
    }
    self.release(piece.chunk, blocks);
  }

  /// Drops `anchor`'s layers numbered below the least epoch a piece reads it at: read by none. With no piece reading
  /// it at an earlier epoch, every layer goes and the numbering starts again.
  fn prune(&mut self, anchor: usize, blocks: &mut Blocks) {
    let Some(layers) = self.layers.get_mut(&anchor) else {
      return;
    };
    let least = layers.epochs.keys().next().copied().unwrap_or(CURRENT);
    let mut gone = Vec::new();
    while let Some(entry) = layers.by_number.first_entry() {
      if *entry.key() >= least {
        break;
      }
      let (number, starts) = entry.remove_entry();
      for start in starts {
        if let Some(layer) = layers.by_start.remove(&(start, number)) {
          gone.push(layer.chunk);
        }
        if layers
          .by_start
          .range((start, 0)..=(start, CURRENT))
          .next()
          .is_none()
        {
          layers.start_longest.remove(&start);
        }
      }
    }
    if layers.by_start.is_empty() {
      layers.longest = 0;
      layers.start_longest.clear();
      if layers.epochs.is_empty() {
        layers.next = 0;
      }
    }
    for chunk in gone {
      self.entries = self.entries.saturating_sub(LAYER_BYTES);
      self.release(chunk, blocks);
    }
  }

  /// Whether `piece` reads its anchor through a layer: one numbered at or past its epoch exists.
  fn layered(&self, piece: &Piece) -> bool {
    piece.epoch != CURRENT
      && self
        .layers
        .get(&piece.chunk)
        .is_some_and(|layers| layers.next > piece.epoch && !layers.by_start.is_empty())
  }

  /// The concrete pieces `piece` reads, appended to `out` in order: itself where it reads its chunk as it is; else its
  /// anchor's bytes as they are, overlaid by the layers numbered at or past its epoch, the oldest covering a byte
  /// giving it (the bytes as they were when the value it belongs to was its path's latest). O(log + the layers over its
  /// range).
  fn resolve_into(&self, piece: &Piece, out: &mut Vec<Piece>) {
    let layers = if self.layered(piece) {
      self.layers.get(&piece.chunk)
    } else {
      None
    };
    let Some(layers) = layers else {
      out.push(Piece {
        epoch: CURRENT,
        ..*piece
      });
      return;
    };
    let start = piece.at;
    let end = piece.at.saturating_add(piece.len);
    let (mut found, examined) = layers.candidates(piece.epoch, (start, end));
    self
      .examined
      .set(self.examined.get().saturating_add(examined));
    found.sort_unstable_by_key(|(number, _, _)| *number);
    let mut uncovered = vec![(start, end)];
    let mut painted: Vec<(usize, Piece)> = Vec::new();
    for (_, at, layer) in found {
      let layer_end = at.saturating_add(layer.len);
      let mut left = Vec::with_capacity(uncovered.len());
      for (lo, hi) in uncovered {
        let a = lo.max(at);
        let b = hi.min(layer_end);
        if a < b {
          painted.push((
            a,
            Piece {
              chunk: layer.chunk,
              at: layer.at.saturating_add(a.saturating_sub(at)),
              len: b.saturating_sub(a),
              epoch: CURRENT,
            },
          ));
          if lo < a {
            left.push((lo, a));
          }
          if b < hi {
            left.push((b, hi));
          }
        } else {
          left.push((lo, hi));
        }
      }
      uncovered = left;
      if uncovered.is_empty() {
        break;
      }
    }
    for (lo, hi) in uncovered {
      painted.push((
        lo,
        Piece {
          chunk: piece.chunk,
          at: lo,
          len: hi.saturating_sub(lo),
          epoch: CURRENT,
        },
      ));
    }
    painted.sort_unstable_by_key(|(at, _)| *at);
    out.extend(painted.into_iter().map(|(_, piece)| piece));
  }

  /// The bytes of `piece`: none if its chunk is gone (never, while a value names it) or is a block held by its
  /// object's name alone (A-760 (b) 4d).
  fn bytes_of<'a>(&'a self, blocks: &'a Blocks, piece: &Piece) -> Option<&'a [u8]> {
    self
      .slots
      .get(piece.chunk)
      .and_then(Option::as_ref)
      .and_then(|(source, _)| {
        source
          .bytes(blocks)?
          .get(piece.at..piece.at.saturating_add(piece.len))
      })
  }
}

/// A path's content history: the value at each version its content changed, `None` marking a removal, oldest first
/// (the engine's per-path history, A-534; a node's value in the lineage's content history arena since A-920 unit 1).
pub(crate) type Entries = Vec<(u64, Option<Value>)>;

/// The holders of a content history's entries in its map (A-752 part 3c U8; main 01a20182's rulings of 2026-11-28 01:29
/// and 03:10): a node the map copies (a stage's fork changed) holds every chunk its entries' values name, and the last
/// node holding entries freed gives their chunks back, so a stage's copies and the published ones release each chunk
/// once. The chunks and the blocks are the green's own: a fork is always of one green's history.
pub(crate) struct HistoryHolders<'a> {
  /// The green's chunks.
  pub(crate) chunks: &'a mut Chunks,
  /// The green's blocks.
  pub(crate) blocks: &'a mut crate::dims::Blocks,
}

impl crate::ptrie::Holders<Entries> for HistoryHolders<'_> {
  fn copied(&mut self, entries: &Entries) {
    for value in entries.iter().filter_map(|(_, value)| value.as_ref()) {
      value.hold(self.chunks);
    }
  }

  fn freed(&mut self, entries: Entries) {
    for value in entries.into_iter().filter_map(|(_, value)| value) {
      value.release(self.chunks, self.blocks);
    }
  }
}

/// Storage representation of a history [`Value`]: either a flat piece list (for whole blocks and
/// pure length-preserving layered overwrites) or a persistent AVL piece tree backed by a shared
/// [`PathTree`] (`BytePlaces` + anchor block, A-818 piece 2b) for O(parts × log n) edits of any kind.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Repr {
  Pieces(Vec<Piece>),
  Tree {
    /// Generational handle into `Chunks::path_trees` (checked on every lookup).
    tree: PathTreeHandle,
    seq: u64,
    /// Generational handle into `Chunks::tree_versions` (retained/released by `Value::{hold,release}`).
    version: TreeVersionHandle,
    /// Non-anchor owned chunks referenced directly via `Run::source = chunk + 1` (non-empty only for
    /// earlier layered values converted once when a path transitions to a `PathTree`).
    extra_chunks: Vec<usize>,
  },
}

impl Default for Repr {
  fn default() -> Self {
    Self::Pieces(Vec::new())
  }
}

/// One version of a file in the history: its representation and length (module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Value {
  /// The value's pieces or persistent piece tree.
  repr: Repr,
  /// The value's length.
  len: usize,
  /// While the value is its path's latest, the chunk naming the file's current block and that block's length: the
  /// bytes the value shares with the current file, counted as current, not history (A-728 part 4). Cleared when a
  /// change supersedes it ([`Value::supersede`]).
  own: Option<(usize, usize)>,
}

/// A run of the value being built: one of the previous value's, or bytes of `next` the ops added.
enum Pending {
  /// A run of the previous value, shared.
  Shared(Piece),
  /// `len` bytes of `next` at `at`, to be copied into the new chunk.
  Added { at: usize, len: usize },
}

/// A run of the superseded value a change kept: its `len` bytes at `at` in `chunk` are the new block's at `out`
/// ([`reanchor`]).
#[derive(Clone, Copy)]
struct Kept {
  /// The chunk the kept run lies in.
  chunk: usize,
  /// Its offset in the chunk.
  at: usize,
  /// Its length.
  len: usize,
  /// Where the same bytes lie in the new block.
  out: usize,
}

/// The kept runs of a re-anchor, looked up by chunk and offset ([`Value::remapped`]). Sorted once by (chunk, offset) and
/// binary-searched when no two runs of one chunk overlap (the common case), so remapping a value of n pieces against k
/// runs costs O((n + k) log k). Until 2026-11-21 every piece scanned every run, O(n k): a refined re-indent of a 2 MiB
/// file (92,354 ops) re-anchored in over 3.5 s of one step in a debug build, and the shard's watchdog ended the daemon
/// (A-787 part 2's red; 10,000 ops 0.4 s, 40,000 ops 22.5 s). Runs that overlap are looked up by the scan, which picks
/// the first in order, so the result is the scan's either way.
struct KeptIndex<'k> {
  kept: &'k [Kept],
  /// `kept`'s indices sorted by (chunk, offset); empty when runs overlap (then the scan).
  order: Vec<usize>,
}

impl<'k> KeptIndex<'k> {
  fn new(kept: &'k [Kept]) -> KeptIndex<'k> {
    let mut order: Vec<usize> = (0..kept.len()).collect();
    order.sort_by_key(|index| kept.get(*index).map(|run| (run.chunk, run.at)));
    let disjoint = order.windows(2).all(|pair| {
      match (
        pair.first().and_then(|a| kept.get(*a)),
        pair.get(1).and_then(|b| kept.get(*b)),
      ) {
        (Some(a), Some(b)) => a.chunk != b.chunk || a.at.saturating_add(a.len) <= b.at,
        _ => true,
      }
    });
    if !disjoint {
      order.clear();
    }
    KeptIndex { kept, order }
  }

  fn run(&self, position: usize) -> Option<&'k Kept> {
    self
      .order
      .get(position)
      .and_then(|index| self.kept.get(*index))
  }

  /// The position in `order` of the first run after (chunk, cursor).
  fn after(&self, chunk: usize, cursor: usize) -> usize {
    self.order.partition_point(|index| {
      self
        .kept
        .get(*index)
        .is_some_and(|run| (run.chunk, run.at) <= (chunk, cursor))
    })
  }

  /// The run of `chunk` covering offset `cursor`, the first in `kept`'s order.
  fn covering(&self, chunk: usize, cursor: usize) -> Option<&'k Kept> {
    if self.order.is_empty() {
      return self.kept.iter().find(|run| {
        run.chunk == chunk && run.at <= cursor && cursor < run.at.saturating_add(run.len)
      });
    }
    let before = self.after(chunk, cursor).checked_sub(1)?;
    self
      .run(before)
      .filter(|run| run.chunk == chunk && cursor < run.at.saturating_add(run.len))
  }

  /// The least offset of a run of `chunk` past `cursor`.
  fn next_start(&self, chunk: usize, cursor: usize) -> Option<usize> {
    if self.order.is_empty() {
      return self
        .kept
        .iter()
        .filter(|run| run.chunk == chunk && run.at > cursor)
        .map(|run| run.at)
        .min();
    }
    self
      .run(self.after(chunk, cursor))
      .filter(|run| run.chunk == chunk)
      .map(|run| run.at)
  }
}

/// What a re-anchor did ([`reanchor`]): the path's new latest value, the earlier values' piece lists before and after
/// (the engine's running totals move by the difference), the superseded latest value's list before and after (counted
/// as current until the new value replaces it), and the blocks it let go with the bytes it copied out of them.
pub(crate) struct Reanchored {
  /// The new latest value: the file's new block, named whole.
  pub(crate) value: Value,
  /// Every earlier value's piece list bytes, before and after.
  pub(crate) lists: (usize, usize),
  /// The superseded latest value's piece list bytes, before and after.
  pub(crate) latest_list: (usize, usize),
  /// Earlier blocks let go, their kept runs now the new block's.
  pub(crate) blocks_cut: u64,
  /// The bytes copied out of those blocks: the runs the change overwrote or removed, which earlier versions still read.
  pub(crate) bytes_cut: usize,
  /// The values the re-anchor walked: the path's history (A-803's measure of what a change costs as history grows).
  pub(crate) values: usize,
  /// Whether it took the layered route ([`overlay`]): a staged one's non-vacuity count (A-752 part 3c Unit A).
  pub(crate) layered: bool,
}

/// A run of the bytes the engine's `apply` writes ([`Value::applied_runs`]): a run of the value it keeps, or bytes of the
/// increment's post-state.
#[derive(Clone, Copy)]
enum Applied {
  /// A run of the value, by its piece.
  Shared(Piece),
  /// `len` bytes of the post-state at `src`.
  Post { src: usize, len: usize },
}

impl Applied {
  /// A kept run of the value, from what [`Value::share`] collected.
  fn of_shared(run: Pending) -> Option<Applied> {
    match run {
      Pending::Shared(piece) => Some(Applied::Shared(piece)),
      Pending::Added { .. } => None,
    }
  }

  /// The post-state run `op` adds, clamped to the post-state's `post_len` bytes as `apply`'s `push_slice` clamps it.
  fn post(op: &Op, post_len: usize) -> Option<Applied> {
    let src = usize::try_from(op.src).unwrap_or(usize::MAX).min(post_len);
    let end = src
      .saturating_add(usize::try_from(op.len).ok()?)
      .min(post_len);
    Some(Applied::Post {
      src,
      len: end.saturating_sub(src),
    })
  }

  /// Its length.
  fn len(&self) -> usize {
    match self {
      Applied::Shared(piece) => piece.len,
      Applied::Post { len, .. } => *len,
    }
  }

  /// What is left of it past its first `step` bytes.
  fn after(self, step: usize) -> Applied {
    match self {
      Applied::Shared(piece) => Applied::Shared(Piece {
        chunk: piece.chunk,
        at: piece.at.saturating_add(step),
        len: piece.len.saturating_sub(step),
        epoch: piece.epoch,
      }),
      Applied::Post { src, len } => Applied::Post {
        src: src.saturating_add(step),
        len: len.saturating_sub(step),
      },
    }
  }
}

impl Value {
  /// The value's length.
  pub(crate) fn len(&self) -> usize {
    self.len
  }

  /// Borrows the flat piece slice when `Repr::Pieces`, empty otherwise.
  fn pieces_slice(&self) -> &[Piece] {
    match &self.repr {
      Repr::Pieces(pieces) => pieces,
      Repr::Tree { .. } => &[],
    }
  }

  /// The value's pieces as concrete runs (module docs, "A layered anchor"): as they are where none reads an anchor
  /// through its layers, else each such piece resolved ([`Chunks::resolve_into`]). Returns `None` if a `Repr::Tree`
  /// handle or location entry cannot be resolved.
  fn concrete<'v>(&'v self, chunks: &Chunks) -> Option<std::borrow::Cow<'v, [Piece]>> {
    match &self.repr {
      Repr::Pieces(pieces) => {
        let layered = pieces.iter().any(|piece| chunks.layered(piece));
        if !layered {
          return Some(std::borrow::Cow::Borrowed(pieces));
        }
        let mut out = Vec::with_capacity(pieces.len());
        for piece in pieces {
          chunks.resolve_into(piece, &mut out);
        }
        Some(std::borrow::Cow::Owned(out))
      }
      Repr::Tree { tree, version, .. } => {
        let mut out = Vec::new();
        chunks.resolve_tree_range(*tree, *version, (0, self.len), &mut out)?;
        Some(std::borrow::Cow::Owned(out))
      }
    }
  }

  /// The bytes its piece list costs (zero for `Repr::Tree`, whose nodes are charged once in `Chunks::bytes`).
  pub(crate) fn list_bytes(&self) -> usize {
    match &self.repr {
      Repr::Pieces(pieces) => pieces.len().saturating_mul(PIECE_BYTES),
      Repr::Tree { .. } => 0,
    }
  }

  /// What [`Value::owned`] of `len` bytes holds, without making it: its bytes and its one piece's list entry (nothing
  /// for no bytes), as the engine counts a current value (A-534: what a path's first change records whole).
  pub(crate) fn whole_cost(len: usize) -> usize {
    if len == 0 {
      0
    } else {
      len.saturating_add(PIECE_BYTES)
    }
  }

  /// A file's `block` of `len` bytes as the value's one chunk, the caller's holder of it now the chunk's (module docs,
  /// "A chunk may be a file's block"): no byte copied. The holder is let go at once for no bytes, a value of none.
  pub(crate) fn named(chunks: &mut Chunks, blocks: &mut Blocks, block: Block, len: usize) -> Value {
    if len == 0 {
      blocks.release(block);
      return Value::default();
    }
    let chunk = chunks.add_source(Source::Block { block, len });
    chunks.retain(chunk);
    Value {
      repr: Repr::Pieces(vec![Piece {
        chunk,
        at: 0,
        len,
        epoch: CURRENT,
      }]),
      len,
      own: Some((chunk, len)),
    }
  }

  /// The length of the file block the value shares while it is its path's latest, the bytes counted as current (none
  /// once superseded, or for a value naming no block of its own).
  pub(crate) fn own_len(&self) -> usize {
    self.own.map_or(0, |(_, len)| len)
  }

  /// The file block the value is whole, named as its one chunk (A-728), if it is one: what a checkpoint names a file by
  /// when that block is named for a content-plane object (A-866, A-869).
  pub(crate) fn whole_block(&self, chunks: &Chunks) -> Option<Block> {
    match self.pieces_slice() {
      [piece] => match chunks.slots.get(piece.chunk) {
        Some(Some((Source::Block { block, len }, _)))
          if piece.at == 0 && piece.len == *len && self.len == *len =>
        {
          Some(*block)
        }
        _ => None,
      },
      _ => None,
    }
  }

  /// Whether the value is `block` whole, named as its one chunk (A-728). Returns `false` for `Repr::Tree` so
  /// `rename_alone` collapses a lone tree-backed latest value back to a 1-piece block after folding to head.
  pub(crate) fn is_block(&self, chunks: &Chunks, block: Block) -> bool {
    match self.pieces_slice() {
      [piece] => matches!(
        chunks.slots.get(piece.chunk),
        Some(Some((Source::Block { block: named, len, .. }, _)))
          if *named == block && piece.at == 0 && piece.len == *len
      ),
      _ => false,
    }
  }

  /// `bytes` as one new chunk the history owns, taken without a copy (none for no bytes): a value whose pieces outweigh
  /// its bytes, stored whole ([`reanchor`]).
  fn owned(chunks: &mut Chunks, bytes: Vec<u8>) -> Value {
    let len = bytes.len();
    if len == 0 {
      return Value::default();
    }
    let chunk = chunks.add(bytes);
    chunks.retain(chunk);
    Value {
      repr: Repr::Pieces(vec![Piece {
        chunk,
        at: 0,
        len,
        epoch: CURRENT,
      }]),
      len,
      own: None,
    }
  }

  /// `bytes` as one new chunk the history owns (none for no bytes).
  #[cfg(test)]
  pub(crate) fn whole(chunks: &mut Chunks, bytes: &[u8]) -> Value {
    let len = bytes.len();
    if len == 0 {
      return Value::default();
    }
    let chunk = chunks.add(bytes.to_vec());
    chunks.retain(chunk);
    Value {
      repr: Repr::Pieces(vec![Piece {
        chunk,
        at: 0,
        len,
        epoch: CURRENT,
      }]),
      len,
      own: None,
    }
  }

  /// The value's bytes, copied out of its chunks: none where a piece lies in a block held by its object's name alone
  /// (A-760 (b) 4d), which its reader reads through its plane ([`Value::whole_block`] names it).
  pub(crate) fn materialize(&self, chunks: &Chunks, blocks: &Blocks) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(self.len);
    for piece in self.concrete(chunks)?.iter() {
      out.extend_from_slice(chunks.bytes_of(blocks, piece)?);
    }
    Some(out)
  }

  /// The value's bytes in `[from, to)` (clamped to its length), copied out of only the pieces that hold them: what a
  /// paged read of an earlier version takes, without the whole file.
  ///
  /// None where a piece it reads lies in a block held by its object's name alone (A-760 (b) 4d).
  pub(crate) fn read(
    &self,
    (chunks, blocks): (&Chunks, &Blocks),
    from: usize,
    to: usize,
  ) -> Option<Vec<u8>> {
    let to = to.min(self.len);
    if to <= from {
      return Some(Vec::new());
    }
    if let Repr::Tree { tree, version, .. } = &self.repr {
      let span = to.saturating_sub(from);
      let mut pieces = Vec::new();
      chunks.resolve_tree_range(*tree, *version, (from, span), &mut pieces)?;
      let mut out = Vec::with_capacity(span);
      for piece in &pieces {
        out.extend_from_slice(chunks.bytes_of(blocks, piece)?);
      }
      return Some(out);
    }
    let mut out = Vec::with_capacity(to.saturating_sub(from));
    let mut logical = 0usize;
    for piece in self.concrete(chunks)?.iter() {
      let start = logical;
      let end = logical.saturating_add(piece.len);
      logical = end;
      if end <= from || start >= to {
        continue;
      }
      let run = chunks.bytes_of(blocks, piece)?;
      let lo = from.max(start).saturating_sub(start);
      let hi = to.min(end).saturating_sub(start);
      out.extend_from_slice(run.get(lo..hi).unwrap_or_default());
    }
    Some(out)
  }

  /// Appends this value's bytes in `[from, to)` (clamped to `self.len`) directly into `out` without
  /// allocating an intermediate buffer (`CheckpointEncoder` cooperative streaming). Returns the
  /// number of bytes appended, or `None` if a piece names a content-plane object with no lent bytes.
  pub(crate) fn append_range(
    &self,
    (chunks, blocks): (&Chunks, &Blocks),
    from: usize,
    to: usize,
    out: &mut Vec<u8>,
  ) -> Option<usize> {
    let to = to.min(self.len);
    if to <= from {
      return Some(0);
    }
    let before = out.len();
    if let Repr::Tree { tree, version, .. } = &self.repr {
      let span = to.saturating_sub(from);
      let mut pieces = Vec::new();
      chunks.resolve_tree_range(*tree, *version, (from, span), &mut pieces)?;
      for piece in &pieces {
        out.extend_from_slice(chunks.bytes_of(blocks, piece)?);
      }
      return Some(out.len().saturating_sub(before));
    }
    let mut logical = 0usize;
    for piece in self.concrete(chunks)?.iter() {
      let start = logical;
      let end = logical.saturating_add(piece.len);
      logical = end;
      if end <= from || start >= to {
        continue;
      }
      let run = chunks.bytes_of(blocks, piece)?;
      let lo = from.max(start).saturating_sub(start);
      let hi = to.min(end).saturating_sub(start);
      out.extend_from_slice(run.get(lo..hi).unwrap_or_default());
    }
    Some(out.len().saturating_sub(before))
  }

  /// Whether the value's bytes are `bytes`, compared piece by piece without a copy.
  #[cfg(test)]
  pub(crate) fn equals(&self, (chunks, blocks): (&Chunks, &Blocks), bytes: &[u8]) -> bool {
    if self.len != bytes.len() {
      return false;
    }
    let Some(pieces) = self.concrete(chunks) else {
      return false;
    };
    let mut at = 0usize;
    for piece in pieces.iter() {
      let Some(run) = chunks.bytes_of(blocks, piece) else {
        return false;
      };
      let end = at.saturating_add(run.len());
      if run.len() != piece.len || bytes.get(at..end) != Some(run) {
        return false;
      }
      at = end;
    }
    at == bytes.len()
  }

  /// Whether the bytes `ops` make of this value, their added bytes read from `post_state` as the engine's `apply` reads
  /// them, are `other`'s bytes: compared run against run, so a stretch both name in the same chunk at the same offset
  /// is equal unread, and only the runs the ops added and the runs the two values do not share are read. What the
  /// verdict's whole-file identity check needs (`Green::lands_on_head`): it materialized this value, applied the ops
  /// to a second copy and compared that with the head, the file's size three times over, where the two values share
  /// every run neither changed.
  pub(crate) fn applied_equals(
    &self,
    (chunks, blocks): (&Chunks, &Blocks),
    (ops, post_state): (&[Op], crate::named::Post<'_>),
    other: &Value,
  ) -> bool {
    let post_len = usize::try_from(post_state.len()).unwrap_or(usize::MAX);
    let Some((self_pieces, other_pieces)) = self.concrete(chunks).zip(other.concrete(chunks))
    else {
      return false;
    };
    let Some(runs) = Value::applied_runs(&self_pieces, self.len, ops, post_len) else {
      return false;
    };
    let Some(len) = runs
      .iter()
      .try_fold(0usize, |sum, run| sum.checked_add(run.len()))
    else {
      return false;
    };
    if len != other.len {
      return false;
    }
    Self::runs_equal_pieces((chunks, blocks), (runs, post_state), &other_pieces)
  }

  /// Compares applied `runs` against `other_pieces` byte-for-byte, skipping shared identical runs.
  fn runs_equal_pieces(
    (chunks, blocks): (&Chunks, &Blocks),
    (runs, post_state): (Vec<Applied>, crate::named::Post<'_>),
    other_pieces: &[Piece],
  ) -> bool {
    let mut theirs = other_pieces.iter().copied();
    let mut current: Option<Piece> = None;
    for run in runs {
      let mut run = run;
      while run.len() > 0 {
        let Some(piece) = current
          .take()
          .filter(|piece| piece.len > 0)
          .or_else(|| theirs.find(|piece| piece.len > 0))
        else {
          return false;
        };
        let step = run.len().min(piece.len);
        if !Self::applied_step_matches((chunks, blocks), (run, post_state), piece, step) {
          return false;
        }
        run = run.after(step);
        current = Some(Piece {
          chunk: piece.chunk,
          at: piece.at.saturating_add(step),
          len: piece.len.saturating_sub(step),
          epoch: piece.epoch,
        });
      }
    }
    current.is_none_or(|piece| piece.len == 0) && !theirs.any(|piece| piece.len > 0)
  }

  /// Whether the next `step` bytes of `run` equal the next `step` bytes of `piece`.
  fn applied_step_matches(
    (chunks, blocks): (&Chunks, &Blocks),
    (run, post_state): (Applied, crate::named::Post<'_>),
    piece: Piece,
    step: usize,
  ) -> bool {
    match run {
      Applied::Shared(mine) => {
        (mine.chunk == piece.chunk && mine.at == piece.at)
          || chunks
            .bytes_of(blocks, &Piece { len: step, ..mine })
            .is_some_and(|mine| {
              chunks.bytes_of(blocks, &Piece { len: step, ..piece }) == Some(mine)
            })
      }
      Applied::Post { src, .. } => {
        let added = post_state.span(
          u64::try_from(src).unwrap_or(u64::MAX),
          u64::try_from(step).unwrap_or(u64::MAX),
        );
        added.len() == step
          && chunks
            .bytes_of(blocks, &Piece { len: step, ..piece })
            .is_some_and(|theirs| *added == *theirs)
      }
    }
  }

  /// The runs the engine's `apply` writes when it applies `ops` to this value over a post-state of `post_len` bytes:
  /// runs of this value it keeps and runs of the post-state it adds, each clamped as `apply` clamps them. `None` when
  /// an offset does not fit a `usize`.
  fn applied_runs(
    pieces: &[Piece],
    len: usize,
    ops: &[Op],
    post_len: usize,
  ) -> Option<Vec<Applied>> {
    let base_len = u64::try_from(len).ok()?;
    let mut runs = Vec::new();
    let mut shared = Vec::new();
    let mut pos = 0u64;
    for op in ops {
      if op.at > pos {
        Value::share(
          pieces,
          pos.min(base_len),
          op.at.min(base_len),
          0,
          &mut shared,
        )?;
        pos = op.at;
      }
      runs.extend(shared.drain(..).filter_map(Applied::of_shared));
      match op.kind {
        OpKind::Delete => pos = pos.saturating_add(op.len),
        OpKind::Truncate => pos = base_len,
        OpKind::Overwrite => {
          runs.push(Applied::post(op, post_len)?);
          pos = pos.saturating_add(op.len);
        }
        OpKind::Insert | OpKind::Extend => runs.push(Applied::post(op, post_len)?),
        _ => {}
      }
    }
    if pos < base_len {
      Value::share(pieces, pos, base_len, 0, &mut shared)?;
    }
    runs.extend(shared.drain(..).filter_map(Applied::of_shared));
    runs.retain(|run| run.len() > 0);
    Some(runs)
  }

  /// The chunk each of its pieces names, in order: what a test recounts a chunk's holds from (A-752 part 3c).
  #[cfg(test)]
  pub(crate) fn chunks_named(&self) -> impl Iterator<Item = usize> + '_ {
    let chunks: Vec<usize> = match &self.repr {
      Repr::Pieces(pieces) => pieces.iter().map(|piece| piece.chunk).collect(),
      Repr::Tree { extra_chunks, .. } => extra_chunks.clone(),
    };
    chunks.into_iter()
  }

  /// One more hold on every chunk (and piece-tree handle) the value names, each as a piece's first reference takes it
  /// ([`Chunks::retain_piece`]): what a copy of the value costs its chunks, so either copy's release gives back its own
  /// (A-752 part 3c U8).
  pub(crate) fn hold(&self, chunks: &mut Chunks) {
    match &self.repr {
      Repr::Pieces(pieces) => {
        for piece in pieces {
          chunks.retain_piece(piece);
        }
      }
      Repr::Tree {
        tree,
        seq,
        version,
        extra_chunks,
      } => {
        chunks.retain_tree_version(*version);
        for chunk in extra_chunks {
          chunks.retain(*chunk);
        }
        if let Some(path_tree) = chunks.path_tree_mut(*tree) {
          let count = path_tree.live_seqs.entry(*seq).or_default();
          *count = count.saturating_add(1);
        }
      }
    }
  }

  /// Releases one `Repr::Tree` value's piece-tree handle, extra chunks, and sequence hold, retiring any
  /// stored chunks below the new minimum live sequence number.
  fn release_tree(
    chunks: &mut Chunks,
    blocks: &mut Blocks,
    (tree, seq, version): (PathTreeHandle, u64, TreeVersionHandle),
    extra_chunks: Vec<usize>,
  ) {
    chunks.release_tree_version(version);
    for chunk in extra_chunks {
      chunks.release(chunk, blocks);
    }
    let mut freed = Vec::new();
    let dropped_tree = Self::retire_tree_seq(chunks, (tree, seq), &mut freed);
    if let Some(mut path_tree) = dropped_tree {
      chunks.tree_places_bytes = chunks
        .tree_places_bytes
        .saturating_sub(path_tree.places.bytes());
      path_tree
        .places
        .retire_through(u64::MAX, &mut |chunk| freed.push(chunk));
      freed.push(path_tree.anchor);
    }
    for chunk in freed {
      chunks.release(chunk, blocks);
    }
  }

  /// Decrements `seq` on `path_trees[tree]`, retiring dead stored chunks or retiring the whole
  /// `PathTree` slot (bumping its generation) when its last live version goes.
  fn retire_tree_seq(
    chunks: &mut Chunks,
    (tree, seq): (PathTreeHandle, u64),
    freed: &mut Vec<usize>,
  ) -> Option<PathTree> {
    let path_tree = chunks.path_tree_mut(tree)?;
    if let Some(count) = path_tree.live_seqs.get_mut(&seq) {
      *count = count.saturating_sub(1);
      if *count == 0 {
        path_tree.live_seqs.remove(&seq);
      }
    }
    if path_tree.live_seqs.is_empty() {
      return chunks.retire_path_tree(tree);
    }
    if let Some(&floor) = path_tree.live_seqs.keys().next() {
      let before = path_tree.places.bytes();
      path_tree
        .places
        .retire_through(floor, &mut |chunk| freed.push(chunk));
      let after = path_tree.places.bytes();
      chunks.tree_places_bytes = chunks
        .tree_places_bytes
        .saturating_sub(before)
        .saturating_add(after);
    }
    None
  }

  /// Gives the value's chunks (and piece-tree handles) back, retiring dead stored chunks on fold.
  pub(crate) fn release(self, chunks: &mut Chunks, blocks: &mut Blocks) {
    match self.repr {
      Repr::Pieces(pieces) => {
        for piece in pieces {
          chunks.release_piece(&piece, blocks);
        }
      }
      Repr::Tree {
        tree,
        seq,
        version,
        extra_chunks,
      } => Self::release_tree(chunks, blocks, (tree, seq, version), extra_chunks),
    }
  }

  /// Marks this value superseded by a later change: its own block, which the map has let go, is no longer the current
  /// file's, so the bytes it names are history from here (A-728 part 4). The re-anchor that follows moves its runs to the
  /// new block and cuts what is left ([`reanchor`]); a whole replace leaves it naming its block.
  pub(crate) fn supersede(&mut self) {
    self.own = None;
  }

  /// The runs of this value that `ops` keep, each with where it lies in `next` (the file's new bytes), checked against
  /// `next` byte for byte. `None` when the ops do not reproduce `next` from this value
  /// or keep none of it (a whole replace).
  fn kept_runs(
    &self,
    (chunks, blocks): (&Chunks, &Blocks),
    ops: &[Op],
    next: &[u8],
  ) -> Option<Vec<Kept>> {
    let pending = Value::walk(&self.concrete(chunks)?, self.len, ops, next.len())?;
    let mut out = 0usize;
    let mut kept = Vec::new();
    for run in pending {
      match run {
        Pending::Shared(piece) => {
          let end = out.saturating_add(piece.len);
          if next.get(out..end) != chunks.bytes_of(blocks, &piece) || next.get(out..end).is_none() {
            return None;
          }
          kept.push(Kept {
            chunk: piece.chunk,
            at: piece.at,
            len: piece.len,
            out,
          });
          out = end;
        }
        Pending::Added { at, len } => {
          if at != out {
            return None;
          }
          out = out.saturating_add(len);
        }
      }
    }
    (!kept.is_empty()).then_some(kept)
  }

  /// This value's pieces with every run a kept run covers moved to the same bytes in `anchor` (the new block's chunk)
  /// and the rest left where they are, in order, unmerged and unreferenced (the caller builds the value with
  /// [`Value::push`]).
  fn remapped(&self, kept: &KeptIndex<'_>, anchor: usize) -> Vec<Piece> {
    let pieces = self.pieces_slice();
    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
      let end = piece.at.saturating_add(piece.len);
      let mut cursor = piece.at;
      while cursor < end {
        if let Some(run) = kept.covering(piece.chunk, cursor) {
          let stop = end.min(run.at.saturating_add(run.len));
          // History now, it reads the new anchor through every layer a later change makes (the anchor is fresh: its
          // first layer is numbered 0).
          out.push(Piece {
            chunk: anchor,
            at: run.out.saturating_add(cursor.saturating_sub(run.at)),
            len: stop.saturating_sub(cursor),
            epoch: 0,
          });
          cursor = stop;
        } else {
          let stop = kept.next_start(piece.chunk, cursor).unwrap_or(end).min(end);
          out.push(Piece {
            chunk: piece.chunk,
            at: cursor,
            len: stop.saturating_sub(cursor),
            epoch: piece.epoch,
          });
          cursor = stop;
        }
      }
    }
    out
  }

  /// This value rebuilt from `pieces`, each referenced, its own block cleared (it is no path's latest).
  fn rebuilt(chunks: &mut Chunks, pieces: Vec<Piece>) -> Value {
    let mut value = Value::default();
    for piece in pieces {
      value.push(chunks, piece);
    }
    value
  }

  /// Appends `piece`, merged into the last when it continues it in the same chunk, and takes its reference.
  fn push(&mut self, chunks: &mut Chunks, piece: Piece) {
    if piece.len == 0 {
      return;
    }
    let Repr::Pieces(pieces) = &mut self.repr else {
      return;
    };
    self.len = self.len.saturating_add(piece.len);
    if let Some(last) = pieces.last_mut()
      && last.chunk == piece.chunk
      && last.epoch == piece.epoch
      && last.at.saturating_add(last.len) == piece.at
    {
      last.len = last.len.saturating_add(piece.len);
      return;
    }
    chunks.retain_piece(&piece);
    pieces.push(piece);
  }

  /// The runs the engine's `apply` would produce over this value, in order: shared runs of this value and runs of
  /// the output the ops add. `None` when the runs do not cover `next_len` exactly.
  fn walk(pieces: &[Piece], len: usize, ops: &[Op], next_len: usize) -> Option<Vec<Pending>> {
    let base_len = u64::try_from(len).ok()?;
    let mut runs = Vec::new();
    let mut pos = 0u64;
    let mut out = 0usize;
    for op in ops {
      if op.at > pos {
        let start = pos.min(base_len);
        let end = op.at.min(base_len);
        out = Value::share(pieces, start, end, out, &mut runs)?;
        pos = op.at;
      }
      match op.kind {
        OpKind::Delete => pos = pos.saturating_add(op.len),
        OpKind::Truncate => pos = base_len,
        OpKind::Overwrite => {
          out = Value::add(op.len, out, &mut runs)?;
          pos = pos.saturating_add(op.len);
        }
        OpKind::Insert | OpKind::Extend => out = Value::add(op.len, out, &mut runs)?,
        _ => {}
      }
    }
    if pos < base_len {
      out = Value::share(pieces, pos, base_len, out, &mut runs)?;
    }
    (out == next_len).then_some(runs)
  }

  /// Adds the runs of this value covering `[start, end)` as shared runs; the output length after them.
  fn share(
    pieces: &[Piece],
    start: u64,
    end: u64,
    out: usize,
    runs: &mut Vec<Pending>,
  ) -> Option<usize> {
    let start = usize::try_from(start).ok()?;
    let end = usize::try_from(end).ok()?;
    if end <= start {
      return Some(out);
    }
    let mut logical = 0usize;
    for piece in pieces {
      let piece_start = logical;
      let piece_end = logical.saturating_add(piece.len);
      logical = piece_end;
      if piece_end <= start || piece_start >= end {
        continue;
      }
      let from = start.max(piece_start);
      let to = end.min(piece_end);
      runs.push(Pending::Shared(Piece {
        chunk: piece.chunk,
        at: piece.at.saturating_add(from.saturating_sub(piece_start)),
        len: to.saturating_sub(from),
        epoch: piece.epoch,
      }));
    }
    out.checked_add(end.saturating_sub(start))
  }

  /// Adds a run of `len` bytes of the output at `out`; the output length after it.
  fn add(len: u64, out: usize, runs: &mut Vec<Pending>) -> Option<usize> {
    let len = usize::try_from(len).ok()?;
    if len > 0 {
      runs.push(Pending::Added { at: out, len });
    }
    out.checked_add(len)
  }
}

/// A layered or piece-tree re-anchor's repoint held to its stage's publish (A-752 part 3c Unit A,
/// main 01a20182's ruling L2 of 2026-11-28 05:16; A-818 piece 2b).
///
/// Until publish, every published value keeps reading its old anchor block and unmodified
/// `PathTree`; [`apply_repoint`] commits the mutation at publish, and [`drop_repoint`] rolls it
/// back on refusal.
#[derive(Debug)]
pub(crate) struct Repoint(RepointKind);

/// Internal state of a deferred [`Repoint`].
#[derive(Debug)]
enum RepointKind {
  /// A layered overwrite (`overlay`): swaps `anchor` to `block` at publish, or removes layer
  /// `number` at `starts` and releases `block` on refusal.
  Layer {
    anchor: usize,
    block: Block,
    len: usize,
    number: u32,
    starts: Vec<usize>,
  },
  /// A piece-tree step (`tree_step` or `promote_and_step`): applies `parts` to `tree.places` using
  /// `old_block`, fills `new_version` from `prev_version`, optionally swaps `tree.anchor` to
  /// `swap_anchor`, and releases temporary block holds.
  TreeStep {
    tree: PathTreeHandle,
    prev_version: TreeVersionHandle,
    new_version: TreeVersionHandle,
    swap_anchor: Option<(Block, usize)>,
    old_block: Block,
    seq: u64,
    parts: Vec<Part>,
  },
}

/// Why a deferred stage repoint could not be committed at publish ([`apply_repoint`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepointRefused {
  /// A layered repoint's anchor chunk slot was missing or freed before publish.
  MissingLayerAnchor,
  /// A piece-tree step's held prior block was missing at publish.
  MissingOldBlock,
  /// A piece-tree step's `PathTree` or anchor chunk slot was missing at publish.
  MissingTreeAnchor,
  /// A piece-tree step's `BytePlaces::change` refused the deferred change at publish.
  PlacesChange,
  /// A piece-tree step's `PieceTrees::rebuild` or version slot fill failed at publish.
  FillVersion,
}

/// Releases temporary block holds owned by a `RepointKind::TreeStep` on an early failure path.
fn release_tree_repoint_holds(
  blocks: &mut Blocks,
  swap_anchor: Option<(Block, usize)>,
  old_block: Block,
) {
  if let Some((new_block, _)) = swap_anchor {
    blocks.release(new_block);
  }
  blocks.release(old_block);
}

/// Verifies that a deferred `RepointKind::TreeStep`'s tree, anchor slot (when swapping), and
/// version handles are all live before mutating `PathTree::places` or `anchor`.
fn check_tree_repoint(
  chunks: &Chunks,
  (tree, prev_version, new_version): (PathTreeHandle, TreeVersionHandle, TreeVersionHandle),
  swaps_anchor: bool,
) -> Result<(), RepointRefused> {
  let path_tree = chunks
    .path_tree(tree)
    .ok_or(RepointRefused::MissingTreeAnchor)?;
  if swaps_anchor && !matches!(chunks.slots.get(path_tree.anchor), Some(Some(_))) {
    return Err(RepointRefused::MissingTreeAnchor);
  }
  if chunks.tree_version(prev_version).is_none() || chunks.tree_version(new_version).is_none() {
    return Err(RepointRefused::FillVersion);
  }
  Ok(())
}

/// Swaps `tree`'s anchor chunk to `Source::Block { block: new_block, len: new_len }`, updating
/// `chunks.bytes`/`chunks.named` and letting go the replaced block (or releasing `new_block` and
/// returning [`RepointRefused::MissingTreeAnchor`] if the tree or slot is gone).
fn swap_tree_anchor(
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  tree: PathTreeHandle,
  (new_block, new_len): (Block, usize),
) -> Result<(), RepointRefused> {
  let Some(anchor) = chunks.path_tree(tree).map(|path_tree| path_tree.anchor) else {
    blocks.release(new_block);
    return Err(RepointRefused::MissingTreeAnchor);
  };
  let Some(Some((source, _))) = chunks.slots.get_mut(anchor) else {
    blocks.release(new_block);
    return Err(RepointRefused::MissingTreeAnchor);
  };
  let old_len = source.len();
  let previous = std::mem::replace(
    source,
    Source::Block {
      block: new_block,
      len: new_len,
    },
  );
  chunks.bytes = chunks.bytes.saturating_sub(old_len).saturating_add(new_len);
  chunks.named = chunks.named.saturating_sub(old_len).saturating_add(new_len);
  previous.let_go(blocks);
  Ok(())
}

/// Commits a deferred `RepointKind::TreeStep` at stage publish, returning a typed refusal on any
/// missing handle/block or piece-tree failure without leaking temporary block holds.
fn apply_tree_repoint(
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  handles: (PathTreeHandle, TreeVersionHandle, TreeVersionHandle),
  (swap_anchor, old_block, seq, parts): (Option<(Block, usize)>, Block, u64, Vec<Part>),
) -> Result<(), RepointRefused> {
  let (tree, prev_version, new_version) = handles;
  if let Err(err) = check_tree_repoint(chunks, handles, swap_anchor.is_some()) {
    release_tree_repoint_holds(blocks, swap_anchor, old_block);
    return Err(err);
  }
  let Some(before) = blocks.bytes(old_block) else {
    release_tree_repoint_holds(blocks, swap_anchor, old_block);
    return Err(RepointRefused::MissingOldBlock);
  };
  let Some(made_parts) = apply_places_change_staged(chunks, tree, seq, before, &parts) else {
    release_tree_repoint_holds(blocks, swap_anchor, old_block);
    return Err(RepointRefused::PlacesChange);
  };
  let filled = chunks.fill_tree_version(prev_version, new_version, &made_parts);
  let swapped = match swap_anchor {
    Some(swap) => swap_tree_anchor(chunks, blocks, tree, swap),
    None => Ok(()),
  };
  blocks.release(old_block);
  if filled.is_none() {
    return Err(RepointRefused::FillVersion);
  }
  swapped
}

/// Commits `repoint` at stage publish: swaps a layered anchor's block or applies a deferred
/// piece-tree step and releases temporary block holds.
pub(crate) fn apply_repoint(
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  repoint: Repoint,
) -> Result<(), RepointRefused> {
  match repoint.0 {
    RepointKind::Layer {
      anchor, block, len, ..
    } => {
      if let Some(Some((source, _))) = chunks.slots.get_mut(anchor) {
        let previous = std::mem::replace(source, Source::Block { block, len });
        previous.let_go(blocks);
        Ok(())
      } else {
        blocks.release(block);
        Err(RepointRefused::MissingLayerAnchor)
      }
    }
    RepointKind::TreeStep {
      tree,
      prev_version,
      new_version,
      swap_anchor,
      old_block,
      seq,
      parts,
    } => apply_tree_repoint(
      chunks,
      blocks,
      (tree, prev_version, new_version),
      (swap_anchor, old_block, seq, parts),
    ),
  }
}

/// Rolls back `repoint` on stage refusal: removes a layered repoint's layer entries and releases
/// its block, or releases a deferred piece-tree step's temporary block holds (its forked
/// `Repr::Tree` values have already been dropped by `release_forks`).
pub(crate) fn drop_repoint(chunks: &mut Chunks, blocks: &mut Blocks, repoint: Repoint) {
  match repoint.0 {
    RepointKind::Layer {
      anchor,
      block,
      number,
      starts,
      ..
    } => {
      let mut gone = Vec::new();
      if let Some(layers) = chunks.layers.get_mut(&anchor) {
        layers.by_number.remove(&number);
        for start in &starts {
          if let Some(layer) = layers.by_start.remove(&(*start, number)) {
            gone.push(layer.chunk);
          }
        }
      }
      for chunk in gone {
        chunks.entries = chunks.entries.saturating_sub(LAYER_BYTES);
        chunks.release(chunk, blocks);
      }
      blocks.release(block);
    }
    RepointKind::TreeStep {
      swap_anchor,
      old_block,
      ..
    } => {
      if let Some((new_block, _)) = swap_anchor {
        blocks.release(new_block);
      }
      blocks.release(old_block);
    }
  }
}

/// Tries the staging-safe layered / piece-tree fast paths before falling back to a full
/// piece-list re-anchor (A-752 part 3c Unit A, ruling L2; A-818 piece 2b).
fn try_layered_reanchor(
  values: &mut [&mut Value],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  if !layered_allowed() {
    return None;
  }
  if matches!(values.last().map(|v| &v.repr), Some(Repr::Tree { .. })) {
    return values
      .last_mut()
      .and_then(|latest| tree_step(latest, chunks, blocks, (block, ops), repoints));
  }
  overlay(values, chunks, blocks, (block, ops), repoints)
    .or_else(|| promote_and_step(values, chunks, blocks, (block, ops), repoints))
}

/// Re-anchors a path's history on its new block as a change lands (A-793; module docs, "Anchored on the newest
/// block"): `values` are the path's history values, its latest (the value the change supersedes) last, and `block` is
/// the file's new block, which `ops` made of the latest. Every run of every value that the change kept is moved to the
/// same bytes in the new block; every block the latest named that only this history then holds is cut to the runs the
/// values still name of it (what the change overwrote or removed), copied into one owned chunk, and let go; and a value
/// whose pieces then outweigh its bytes is stored whole. The new latest value names the new block whole, one holder of
/// it taken. `None`, with nothing changed, when the ops do not reproduce the new block from the latest or keep none of
/// it: the caller then names the new block whole and the history keeps the earlier one, as for a whole replace.
pub(crate) fn reanchor(
  mut values: Vec<&mut Value>,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  // `repoints`: where the stage holds layered and piece-tree repoints to its publish, so every
  // published value reads as before until then (A-752 part 3c Unit A, ruling L2; A-818 piece 2b).
  if let Some(fast) = try_layered_reanchor(&mut values, chunks, blocks, (block, ops), repoints) {
    return Some(fast);
  }
  let latest = values.last()?;
  if matches!(latest.repr, Repr::Tree { .. }) {
    return None;
  }
  // A new block held by its object's name alone (A-760 (b) 4d) is a whole replace by that object: such a block is made
  // only of one named run that is its object whole, its identity the run's (main 01a20182's ruling of 2026-11-23: the
  // check is by identity, not skipped), so it keeps nothing, as a whole replace does, and the earlier block stays that
  // version's.
  let next = blocks.bytes(block)?;
  let kept = latest.kept_runs((chunks, blocks), ops, next)?;
  let len = next.len();
  let latest_before = latest.list_bytes();
  let lists_before = values
    .iter()
    .map(|value| value.list_bytes())
    .fold(0usize, usize::saturating_add);
  // A change that is not length-preserving re-anchors every value touching `kept_chunks`: their
  // anchors' layers are resolved into concrete runs first ([`flatten_touching`]), leaving
  // unrelated prior anchors untouched in their compact layered form.
  let mut kept_chunks: Vec<usize> = kept.iter().map(|run| run.chunk).collect();
  kept_chunks.sort_unstable();
  kept_chunks.dedup();
  let touched = flatten_touching(&mut values, chunks, blocks, &kept_chunks);
  blocks.hold(block);
  let anchor = chunks.add_source(Source::Block { block, len });
  let mut latest_value = Value {
    repr: Repr::Pieces(Vec::new()),
    len: 0,
    own: Some((anchor, len)),
  };
  latest_value.push(
    chunks,
    Piece {
      chunk: anchor,
      at: 0,
      len,
      epoch: CURRENT,
    },
  );
  // Every new piece referenced before any old one is released, so no chunk a value still names is freed between.
  let index = KeptIndex::new(&kept);
  remap_touched_values(&mut values, &touched, chunks, blocks, (&index, anchor));
  let (blocks_cut, bytes_cut) = cut_superseded_blocks(&mut values, chunks, blocks, &kept);
  compact_touched_values(&mut values, &touched, chunks, blocks);
  let lists_after = values
    .iter()
    .map(|value| value.list_bytes())
    .fold(0usize, usize::saturating_add);
  let latest_after = values.last().map_or(0, |value| value.list_bytes());
  let walked = values.len();
  Some(Reanchored {
    layered: false,
    values: walked,
    value: latest_value,
    lists: (lists_before, lists_after),
    latest_list: (latest_before, latest_after),
    blocks_cut,
    bytes_cut,
  })
}

#[cfg(test)]
thread_local! {
  /// A test's switch to the full re-anchor for every change (the oracle the layered one is held to).
  pub(crate) static FULL_REANCHOR_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a change may take the layered / piece-tree fast path ([`overlay`] / [`tree_step`] /
/// [`promote_and_step`]): always, except in a test that asks for the full re-anchor.
pub(crate) fn layered_allowed() -> bool {
  #[cfg(test)]
  if FULL_REANCHOR_ONLY.with(std::cell::Cell::get) {
    return false;
  }
  true
}

/// Builds `PieceTrees` / `BytePlaces` parts from `ops` over `before` -> `after`, checking
/// byte-for-byte that every kept run matches `before` and `after` and that at least one byte
/// is kept (`None` for a whole replace, mismatch, empty output, or invalid offsets).
fn ops_to_parts(ops: &[Op], before: &[u8], after: &[u8]) -> Option<Vec<Part>> {
  let base_len = u64::try_from(before.len()).ok()?;
  let next_len = after.len();
  if next_len == 0 {
    return None;
  }
  let mut parts: Vec<Part> = Vec::with_capacity(ops.len().saturating_mul(2).saturating_add(1));
  let mut pos = 0u64;
  let mut out = 0usize;
  let mut kept_bytes = 0usize;
  for op in ops {
    if op.at > pos {
      let start = pos.min(base_len);
      let end = op.at.min(base_len);
      append_kept_part(
        &mut parts,
        (before, after),
        (start, end),
        (&mut out, &mut kept_bytes),
      )?;
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      OpKind::Overwrite => {
        append_added_part(&mut parts, op.len, &mut out)?;
        pos = pos.saturating_add(op.len);
      }
      OpKind::Insert | OpKind::Extend => append_added_part(&mut parts, op.len, &mut out)?,
      _ => {}
    }
  }
  if pos < base_len {
    append_kept_part(
      &mut parts,
      (before, after),
      (pos, base_len),
      (&mut out, &mut kept_bytes),
    )?;
  }
  (out == next_len && kept_bytes > 0).then_some(parts)
}

/// Validates and appends a `Part::Kept` covering `before[start..end]` against `after[out..]`.
fn append_kept_part(
  parts: &mut Vec<Part>,
  (before, after): (&[u8], &[u8]),
  (start, end): (u64, u64),
  (out, kept_bytes): (&mut usize, &mut usize),
) -> Option<()> {
  if end <= start {
    return Some(());
  }
  let from = usize::try_from(start).ok()?;
  let to = usize::try_from(end).ok()?;
  let len = to.checked_sub(from)?;
  let out_end = out.checked_add(len)?;
  if before.get(from..to)? != after.get(*out..out_end)? {
    return None;
  }
  parts.push(Part::Kept {
    from: start,
    len: u64::try_from(len).ok()?,
  });
  *out = out_end;
  *kept_bytes = kept_bytes.saturating_add(len);
  Some(())
}

/// Appends or coalesces a `Part::Added` run of `len` bytes at output offset `*out`.
fn append_added_part(parts: &mut Vec<Part>, len: u64, out: &mut usize) -> Option<()> {
  let len_usize = usize::try_from(len).ok()?;
  if len_usize == 0 {
    return Some(());
  }
  let at = u64::try_from(*out).ok()?;
  *out = out.checked_add(len_usize)?;
  match parts.last_mut() {
    Some(Part::Added(last)) => last.len = last.len.checked_add(len)?,
    _ => parts.push(Part::Added(Run {
      source: IDENTITIES,
      at,
      len,
    })),
  }
  Some(())
}

/// Bytes of `before` (length `before_len`) not kept by `parts`.
fn removed_bytes(before_len: usize, parts: &[Part]) -> usize {
  let kept: usize = parts
    .iter()
    .filter_map(|part| match part {
      Part::Kept { len, .. } => usize::try_from(*len).ok(),
      Part::Added(_) => None,
    })
    .fold(0usize, usize::saturating_add);
  before_len.saturating_sub(kept)
}

/// Runs `BytePlaces::change` at `seq` on `path_tree` during stage publish, packing all removed
/// slices of `before` into one owned chunk and updating `chunks.tree_places_bytes`, `next_seq`,
/// and `latest_runs` (`live_seqs[seq]` was already registered when the stage queued the step).
fn apply_places_change_staged(
  chunks: &mut Chunks,
  tree: PathTreeHandle,
  seq: u64,
  before: &[u8],
  parts: &[Part],
) -> Option<Vec<Part>> {
  let mut path_tree = chunks.take_path_tree(tree)?;
  let places_before = path_tree.places.bytes();
  let mut owned = Vec::new();
  let mut held_chunk: Option<usize> = None;
  let made = path_tree.places.change(seq, parts, &mut |from, len| {
    let start = usize::try_from(from).map_err(|_| crate::piece_tree::Refusal::OutOfRange)?;
    let width = usize::try_from(len).map_err(|_| crate::piece_tree::Refusal::OutOfRange)?;
    let end = start
      .checked_add(width)
      .ok_or(crate::piece_tree::Refusal::Overflow)?;
    let slice = before
      .get(start..end)
      .ok_or(crate::piece_tree::Refusal::OutOfRange)?;
    let offset = u64::try_from(owned.len()).map_err(|_| crate::piece_tree::Refusal::Overflow)?;
    owned.extend_from_slice(slice);
    let chunk = match held_chunk {
      Some(id) => id,
      None => {
        let id = chunks.add(Vec::new());
        held_chunk = Some(id);
        id
      }
    };
    chunks.retain(chunk);
    Ok((chunk, offset))
  });
  let copied = owned.len();
  if let Some(chunk) = held_chunk
    && let Some(Some((Source::Owned(buf), _))) = chunks.slots.get_mut(chunk)
  {
    chunks.bytes = chunks.bytes.saturating_add(copied);
    *buf = owned;
  }
  let places_after = path_tree.places.bytes();
  chunks.tree_places_bytes = chunks
    .tree_places_bytes
    .saturating_sub(places_before)
    .saturating_add(places_after);
  if let Ok(ref made_parts) = made {
    path_tree.next_seq = seq.saturating_add(1);
    path_tree.latest_runs = path_tree.latest_runs.saturating_add(made_parts.len());
  }
  chunks.put_path_tree(tree, path_tree);
  made.ok()
}

/// Stages ANY change (overwrite, replace, insert, delete, truncate, extend) on a `Repr::Tree`
/// latest value in O(parts) without mutating published `PathTree::places` or `anchor`; the
/// deferred [`RepointKind::TreeStep`] applies in O(parts × log n) at publish and rolls back cleanly on
/// refusal, walking `values == 1` regardless of history length (A-818 piece 2b; A-752 part 3c).
fn tree_step(
  latest: &mut Value,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  let Repr::Tree {
    tree,
    version: prev_version,
    ..
  } = &latest.repr
  else {
    return None;
  };
  let (tree, prev_version) = (*tree, *prev_version);
  if repoints
    .iter()
    .any(|r| matches!(r.0, RepointKind::TreeStep { tree: t, .. } if t == tree))
  {
    return None;
  }
  let (anchor, seq, places_len) = {
    let path_tree = chunks.path_tree(tree)?;
    (
      path_tree.anchor,
      path_tree.next_seq,
      path_tree.places.len().ok()?,
    )
  };
  let (old_block, old_len) = match chunks.slots.get(anchor) {
    Some(Some((Source::Block { block: old, len }, _))) => (*old, *len),
    _ => return None,
  };
  if old_len != latest.len || old_block == block || places_len != u64::try_from(old_len).ok()? {
    return None;
  }
  let before = blocks.bytes(old_block)?;
  let after = blocks.bytes(block)?;
  let new_len = after.len();
  let parts = ops_to_parts(ops, before, after)?;
  let bytes_cut = removed_bytes(old_len, &parts);
  let new_version = chunks.alloc_empty_tree_version();
  if let Some(path_tree) = chunks.path_tree_mut(tree) {
    let count = path_tree.live_seqs.entry(seq).or_default();
    *count = count.saturating_add(1);
  }
  blocks.hold(old_block);
  blocks.hold(block);
  repoints.push(Repoint(RepointKind::TreeStep {
    tree,
    prev_version,
    new_version,
    swap_anchor: Some((block, new_len)),
    old_block,
    seq,
    parts,
  }));
  Some(Reanchored {
    value: Value {
      repr: Repr::Tree {
        tree,
        seq,
        version: new_version,
        extra_chunks: Vec::new(),
      },
      len: new_len,
      own: Some((anchor, new_len)),
    },
    lists: (0, 0),
    latest_list: (0, 0),
    blocks_cut: 1,
    bytes_cut,
    values: 1,
    layered: false,
  })
}

/// Validates that `values` has reached [`PROMOTE_MIN_VALUES`] values sharing `latest`'s anchor and
/// that `(block, ops)` is an offset-shifting edit eligible for promotion to a fresh [`PathTree`].
fn promotion_anchor(
  values: &[&mut Value],
  chunks: &Chunks,
  blocks: &Blocks,
  (block, ops): (Block, &[Op]),
) -> Option<(usize, Block, usize, Vec<Part>)> {
  let latest = values.last()?;
  let [piece] = latest.pieces_slice() else {
    return None;
  };
  if piece.epoch != CURRENT || piece.at != 0 || piece.len != latest.len {
    return None;
  }
  let old_anchor = piece.chunk;
  let (old_block, old_len) = match chunks.slots.get(old_anchor) {
    Some(Some((Source::Block { block: old, len }, _))) => (*old, *len),
    _ => return None,
  };
  if old_len != latest.len || old_block == block {
    return None;
  }
  let before = blocks.bytes(old_block)?;
  let after = blocks.bytes(block)?;
  // Pure `Overwrite` ops are handled by `overlay` (when disjoint and non-noop) or full `reanchor`;
  // only offset-shifting edits promote to a `PathTree`.
  if before == after || !ops.iter().any(|op| op.kind != OpKind::Overwrite) {
    return None;
  }
  let touching_values = values
    .iter()
    .filter(|v| v.pieces_slice().iter().any(|p| p.chunk == old_anchor))
    .count();
  if touching_values < PROMOTE_MIN_VALUES {
    return None;
  }
  let parts = ops_to_parts(ops, before, after)?;
  Some((old_anchor, old_block, old_len, parts))
}

/// Compacts an earlier value to one owned chunk when its `PieceTrees` representation would cost
/// more than its whole bytes (matching `reanchor`'s compaction rule, bounding promotion cost).
fn compact_earlier_for_promotion(
  value: &mut Value,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
) -> bool {
  let tree_cost = value.pieces_slice().len().saturating_mul(TREE_NODE_BYTES);
  if tree_cost <= value.len {
    return false;
  }
  let Some(bytes) = value.materialize(chunks, blocks) else {
    return false;
  };
  let whole = Value::owned(chunks, bytes);
  let old = std::mem::replace(value, whole);
  old.release(chunks, blocks);
  true
}

/// Converts one flattened `Repr::Pieces` value referencing `old_anchor` into a `Repr::Tree` at `seq = 0`.
fn convert_value_to_tree(
  value: &mut Value,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (tree, old_anchor): (PathTreeHandle, usize),
) -> bool {
  let mut runs = Vec::with_capacity(value.pieces_slice().len());
  let mut extra_chunks = Vec::new();
  for p in value.pieces_slice() {
    let (Ok(at), Ok(len)) = (u64::try_from(p.at), u64::try_from(p.len)) else {
      continue;
    };
    if p.chunk == old_anchor {
      runs.push(Run {
        source: IDENTITIES,
        at,
        len,
      });
    } else {
      chunks.retain(p.chunk);
      extra_chunks.push(p.chunk);
      runs.push(Run {
        source: p.chunk.saturating_add(CHUNK_SOURCE_OFFSET),
        at,
        len,
      });
    }
  }
  let Some(version) = chunks.alloc_tree_version_of_runs(&runs) else {
    for chunk in extra_chunks {
      chunks.release(chunk, blocks);
    }
    return false;
  };
  let val_len = value.len;
  let own = value.own;
  let old = std::mem::replace(
    value,
    Value {
      repr: Repr::Tree {
        tree,
        seq: 0,
        version,
        extra_chunks,
      },
      len: val_len,
      own,
    },
  );
  old.release(chunks, blocks);
  true
}

/// Promotes one value touched by `old_anchor` during `promote_and_step`: if flattening resolved
/// every byte of a non-latest value into layer chunks (no remaining `old_anchor` piece), compacts
/// it when its list outweighs its bytes without converting; otherwise compacts when tree nodes
/// would outweigh its bytes, and converts the rest to `Repr::Tree`.
fn promote_one_value(
  value: &mut Value,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (tree, old_anchor): (PathTreeHandle, usize),
  is_latest: bool,
) -> bool {
  let touches_now = is_latest || value.pieces_slice().iter().any(|p| p.chunk == old_anchor);
  if !touches_now {
    compact_pieces_to_owned(value, chunks, blocks);
    return false;
  }
  if !is_latest && compact_earlier_for_promotion(value, chunks, blocks) {
    return false;
  }
  convert_value_to_tree(value, chunks, blocks, (tree, old_anchor))
}

/// Stages a one-time transition of a path from `Repr::Pieces` (initial block + any prior layered
/// overwrites) to a fresh [`PathTree`] with its own fresh anchor chunk holding `block`, deferring
/// the step's `BytePlaces::change` and `PieceTrees::rebuild` to [`RepointKind::TreeStep`] at publish.
///
/// Published state (`old_anchor`, its layers, and published `content_history`) is never mutated
/// during staging; abandoning the stage releases the fresh `PathTree`, its fresh anchor, and all
/// staged `TreeVersionHandle`s automatically, while publishing releases `old_anchor` via
/// `release_forks`. Values layered on unrelated prior anchors are left untouched.
fn promote_and_step(
  values: &mut [&mut Value],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  let (old_anchor, old_block, old_len, parts) =
    promotion_anchor(values, chunks, blocks, (block, ops))?;
  let old_len_u64 = u64::try_from(old_len).ok()?;
  let new_len = blocks.bytes(block)?.len();
  let bytes_cut = removed_bytes(old_len, &parts);
  let latest_before = values.last().map_or(0, |v| v.list_bytes());
  let lists_before = values
    .iter()
    .map(|v| v.list_bytes())
    .fold(0usize, usize::saturating_add);
  // Hold `old_block` before converting values off `old_anchor`, so un-forked callers that drop
  // `old_anchor`'s last ref during promotion keep `old_block` alive until `apply_repoint`.
  blocks.hold(old_block);
  let touched = flatten_touching(values, chunks, blocks, &[old_anchor]);
  let (places, _) = BytePlaces::first(old_len_u64);
  // Allocate a fresh anchor chunk for the new `PathTree` so `old_anchor` stays untouched for
  // published readers until publish releases the old `content_history` fork.
  blocks.hold(block);
  let new_anchor = chunks.add_source(Source::Block {
    block,
    len: new_len,
  });
  chunks.retain(new_anchor);
  let tree = chunks.alloc_path_tree(PathTree {
    anchor: new_anchor,
    places,
    next_seq: 1,
    live_seqs: std::collections::BTreeMap::new(),
    latest_runs: 1,
  });
  let mut promoted_count = 0usize;
  let last_idx = values.len().saturating_sub(1);
  for idx in touched {
    let Some(value) = values.get_mut(idx) else {
      continue;
    };
    if promote_one_value(value, chunks, blocks, (tree, old_anchor), idx == last_idx) {
      promoted_count = promoted_count.saturating_add(1);
    }
  }
  let prev_version = match values.last().map(|v| &v.repr) {
    Some(Repr::Tree { version, .. }) => *version,
    _ => {
      blocks.release(old_block);
      return None;
    }
  };
  let new_version = chunks.alloc_empty_tree_version();
  if let Some(path_tree) = chunks.path_tree_mut(tree) {
    path_tree.live_seqs.insert(0, promoted_count);
    path_tree.live_seqs.insert(1, 1);
  }
  repoints.push(Repoint(RepointKind::TreeStep {
    tree,
    prev_version,
    new_version,
    swap_anchor: None,
    old_block,
    seq: 1,
    parts,
  }));
  let lists_after = values
    .iter()
    .map(|v| v.list_bytes())
    .fold(0usize, usize::saturating_add);
  let latest_after = values.last().map_or(0, |v| v.list_bytes());
  Some(Reanchored {
    value: Value {
      repr: Repr::Tree {
        tree,
        seq: 1,
        version: new_version,
        extra_chunks: Vec::new(),
      },
      len: new_len,
      own: Some((new_anchor, new_len)),
    },
    lists: (lists_before, lists_after),
    latest_list: (latest_before, latest_after),
    blocks_cut: 1,
    bytes_cut,
    values: promoted_count.max(1),
    layered: false,
  })
}

/// Fast O(1) / O(parts × log n) staging-safe re-anchor on the path's `latest` value alone (without
/// allocating a `Vec<&mut Value>` over the entire history): serves both pure layered overwrites and
/// every edit on a tree-backed path (`Repr::Tree`).
pub(crate) fn overlay_latest(
  latest: &mut Value,
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  if !layered_allowed() {
    return None;
  }
  if matches!(latest.repr, Repr::Tree { .. }) {
    return tree_step(latest, chunks, blocks, (block, ops), repoints);
  }
  let mut one = [latest];
  overlay(&mut one, chunks, blocks, (block, ops), repoints)
}

/// Whether `before` and `after` (of one length) hold the same bytes everywhere outside `ranges` (sorted, disjoint):
/// `Some` when they do.
fn unchanged_outside(before: &[u8], after: &[u8], ranges: &[(usize, usize)]) -> Option<()> {
  let len = before.len();
  let mut cursor = 0usize;
  for (start, end) in ranges.iter().copied().chain(std::iter::once((len, len))) {
    if before.get(cursor..start)? != after.get(cursor..start)? {
      return None;
    }
    cursor = end;
  }
  Some(())
}

/// A length-preserving change taken by its path's anchor (module docs, "A layered anchor"; A-803): where the latest
/// value is its anchor whole and `ops` only overwrite bytes inside it, which the new block holds where they did not
/// write, the bytes they overwrote are copied into one owned chunk as the anchor's next layer, the superseded latest
/// value reads the anchor at that layer, and the anchor names the new block: no other value is walked. O(log + the
/// bytes overwritten), against the full re-anchor's every value of the history. `None`, nothing changed, for any other
/// change: the caller re-anchors in full.
fn overlay(
  values: &mut [&mut Value],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (block, ops): (Block, &[Op]),
  repoints: &mut Vec<Repoint>,
) -> Option<Reanchored> {
  let latest = values.last()?;
  let latest_list = latest.list_bytes();
  let [piece] = latest.pieces_slice() else {
    return None;
  };
  if piece.epoch != CURRENT || piece.at != 0 || piece.len != latest.len {
    return None;
  }
  let anchor = piece.chunk;
  let Some(Some((Source::Block { block: old, len }, _))) = chunks.slots.get(anchor) else {
    return None;
  };
  let (old, len) = (*old, *len);
  if len != latest.len || old == block || blocks.len(block) != u64::try_from(len).ok() {
    return None;
  }
  let ranges = overwritten(ops, len)?;
  // A change that overwrote every byte kept nothing: a whole replace, which keeps the earlier block as it is.
  if ranges.first() == Some(&(0, len)) {
    return None;
  }
  // A block held by its object's name alone has no bytes to layer: the full re-anchor's rule (a whole replace) holds.
  let (before, after) = (blocks.bytes(old)?, blocks.bytes(block)?);
  // A change that leaves every byte as it was has nothing to layer: the full re-anchor keeps it as before (its new block
  // may be the old one, where content is held once).
  if before == after {
    return None;
  }
  unchanged_outside(before, after, &ranges)?;
  let number = chunks.layers.get(&anchor).map_or(0, |layers| layers.next);
  if number >= CURRENT.saturating_sub(1) {
    return None;
  }
  // The bytes the change overwrote, as they were, copied into one owned chunk, and the old block let go: whoever else
  // holds it (a branch's map, the identity table), this history then holds only what the change overwrote.
  let mut owned = Vec::with_capacity(
    ranges
      .iter()
      .map(|(start, end)| end.saturating_sub(*start))
      .sum(),
  );
  let mut places = Vec::with_capacity(ranges.len());
  for (start, end) in &ranges {
    places.push(owned.len());
    owned.extend_from_slice(before.get(*start..*end)?);
  }
  let copied = owned.len();
  let held = chunks.add(owned);
  for ((start, end), place) in ranges.iter().zip(places) {
    chunks.retain(held);
    chunks.entries = chunks.entries.saturating_add(LAYER_BYTES);
    let layers = chunks.layers.entry(anchor).or_default();
    let layer_len = end.saturating_sub(*start);
    layers.by_start.insert(
      (*start, number),
      Layer {
        len: layer_len,
        chunk: held,
        at: place,
      },
    );
    layers.by_number.entry(number).or_default().push(*start);
    layers.longest = layers.longest.max(layer_len);
    let at_start = layers.start_longest.entry(*start).or_default();
    *at_start = (*at_start).max(layer_len);
  }
  let layers = chunks.layers.entry(anchor).or_default();
  layers.next = number.saturating_add(1);
  // The superseded latest value reads the anchor as it was: through the layer just made.
  let count = layers.epochs.entry(number).or_default();
  *count = count.saturating_add(1);
  if let Some(superseded) = values.last_mut()
    && let Repr::Pieces(pieces) = &mut superseded.repr
    && let Some(piece) = pieces.first_mut()
  {
    piece.epoch = number;
  }
  // The anchor names the new block and the old one is let go (its overwritten bytes are the layer's) at the stage's
  // publish (A-752 part 3c Unit A), the published values naming the anchor reading it as before until then.
  blocks.hold(block);
  let repoint = Repoint(RepointKind::Layer {
    anchor,
    block,
    len,
    number,
    starts: ranges.iter().map(|(start, _)| *start).collect(),
  });
  repoints.push(repoint);
  let mut value = Value {
    repr: Repr::Pieces(Vec::new()),
    len: 0,
    own: Some((anchor, len)),
  };
  value.push(
    chunks,
    Piece {
      chunk: anchor,
      at: 0,
      len,
      epoch: CURRENT,
    },
  );
  Some(Reanchored {
    value,
    lists: (0, 0),
    latest_list: (latest_list, latest_list),
    blocks_cut: 1,
    bytes_cut: copied,
    values: 1,
    layered: true,
  })
}

/// The byte ranges `ops` overwrite in a file of `len` bytes, in order and merged where they touch: an overwrite's, or a
/// same-length replacement's (a delete and an insert of its length at its offset, as an SDK edit composes it). `None`
/// where an op is anything else or lies past the file, where the ops are out of order, or where they write nothing.
pub(crate) fn overwritten(ops: &[Op], len: usize) -> Option<Vec<(usize, usize)>> {
  let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(ops.len());
  let mut ops = ops.iter().peekable();
  while let Some(op) = ops.next() {
    if replaced_here(op, ops.peek().copied()) {
      ops.next();
    } else if op.kind != OpKind::Overwrite {
      return None;
    }
    let start = usize::try_from(op.at).ok()?;
    let end = start.checked_add(usize::try_from(op.len).ok()?)?;
    if end > len {
      return None;
    }
    if end == start {
      continue;
    }
    match ranges.last_mut() {
      Some((last_start, _)) if start < *last_start => return None,
      Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
      _ => ranges.push((start, end)),
    }
  }
  (!ranges.is_empty()).then_some(ranges)
}

/// Whether `op` and `next` are a same-length replacement at one offset, a delete and an insert of its length, as an SDK
/// edit composes one ([`overwritten`]): an overwrite there, which the caller checks byte for byte against the new block.
fn replaced_here(op: &Op, next: Option<&Op>) -> bool {
  op.kind == OpKind::Delete
    && next
      .is_some_and(|next| next.kind == OpKind::Insert && next.at == op.at && next.len == op.len)
}

/// Whether `value` is `Repr::Pieces` with at least one piece naming a chunk in sorted `targets`.
fn value_touches_chunks(value: &Value, targets: &[usize]) -> bool {
  value
    .pieces_slice()
    .iter()
    .any(|piece| targets.binary_search(&piece.chunk).is_ok())
}

/// Compacts a `Repr::Pieces` value to one owned chunk when its piece list outweighs its bytes.
/// A value reading a block held by its object's name alone keeps its pieces (there are no bytes to own).
fn compact_pieces_to_owned(value: &mut Value, chunks: &mut Chunks, blocks: &mut Blocks) {
  if value.list_bytes() > value.len
    && let Some(bytes) = value.materialize(chunks, blocks)
  {
    let whole = Value::owned(chunks, bytes);
    let old = std::mem::replace(value, whole);
    old.release(chunks, blocks);
  }
}

/// Rebuilds every `Repr::Pieces` value of `values` that touches a chunk in sorted `target_chunks`
/// and reads an anchor through its layers into concrete runs ([`Value::concrete`]), leaving values
/// on unrelated prior anchors untouched. Returns the indices in `values` that touched
/// `target_chunks` before flattening.
fn flatten_touching(
  values: &mut [&mut Value],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  target_chunks: &[usize],
) -> Vec<usize> {
  let mut touched = Vec::new();
  for (idx, value) in values.iter_mut().enumerate() {
    if !value_touches_chunks(value, target_chunks) {
      continue;
    }
    touched.push(idx);
    let Some(std::borrow::Cow::Owned(concrete)) = value.concrete(chunks) else {
      continue;
    };
    let own = value.own;
    let mut rebuilt = Value::rebuilt(chunks, concrete);
    rebuilt.own = own;
    let old = std::mem::replace(&mut **value, rebuilt);
    old.release(chunks, blocks);
  }
  touched
}

/// Remaps every `Repr::Pieces` value at `touched` indices onto `anchor` via `index`.
fn remap_touched_values(
  values: &mut [&mut Value],
  touched: &[usize],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  (index, anchor): (&KeptIndex<'_>, usize),
) {
  for &idx in touched {
    let Some(value) = values.get_mut(idx) else {
      continue;
    };
    let pieces = value.remapped(index, anchor);
    let rebuilt = Value::rebuilt(chunks, pieces);
    let old = std::mem::replace(&mut **value, rebuilt);
    old.release(chunks, blocks);
  }
}

/// Compacts any value at `touched` indices whose piece list outweighs its byte length.
fn compact_touched_values(
  values: &mut [&mut Value],
  touched: &[usize],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
) {
  for &idx in touched {
    let Some(value) = values.get_mut(idx) else {
      continue;
    };
    compact_pieces_to_owned(value, chunks, blocks);
  }
}

/// Cuts each block the kept runs lay in that only `values` still name, and only this history holds, to the runs they
/// name of it: the union of those runs copied into one owned chunk, the pieces moved to it, the block let go
/// ([`reanchor`]). A block another holder keeps (the identity table, a branch) or another path's value names is left
/// whole. The blocks let go and the bytes copied.
fn cut_superseded_blocks(
  values: &mut [&mut Value],
  chunks: &mut Chunks,
  blocks: &mut Blocks,
  kept: &[Kept],
) -> (u64, usize) {
  let mut candidates: Vec<usize> = kept.iter().map(|run| run.chunk).collect();
  candidates.sort_unstable();
  candidates.dedup();
  let (mut cut_blocks, mut cut_bytes) = (0u64, 0usize);
  for chunk in candidates {
    let Some(Some((Source::Block { block, .. }, refs))) = chunks.slots.get(chunk) else {
      continue;
    };
    let named_here = values
      .iter()
      .flat_map(|value| value.pieces_slice().iter())
      .filter(|piece| piece.chunk == chunk)
      .count();
    // A block held by its object's name alone (A-760 (b) 4d) has no bytes to cut to: it is left whole, its hold with it.
    if blocks.holders(*block) != 1 || named_here != *refs || blocks.bytes(*block).is_none() {
      continue;
    }
    // The union of the runs still named, in chunk order: each run's place in the owned copy.
    let mut runs: Vec<(usize, usize)> = values
      .iter()
      .flat_map(|value| value.pieces_slice().iter())
      .filter(|piece| piece.chunk == chunk)
      .map(|piece| (piece.at, piece.at.saturating_add(piece.len)))
      .collect();
    runs.sort_unstable();
    let mut union: Vec<(usize, usize, usize)> = Vec::new();
    let mut owned = Vec::new();
    for (start, end) in runs {
      match union.last_mut() {
        Some((_, last_end, _)) if start <= *last_end => {
          if end > *last_end {
            let from = *last_end;
            owned.extend_from_slice(
              chunks
                .bytes_of(
                  blocks,
                  &Piece {
                    chunk,
                    at: from,
                    len: end.saturating_sub(from),
                    epoch: CURRENT,
                  },
                )
                .unwrap_or_default(),
            );
            *last_end = end;
          }
        }
        _ => {
          let place = owned.len();
          owned.extend_from_slice(
            chunks
              .bytes_of(
                blocks,
                &Piece {
                  chunk,
                  at: start,
                  len: end.saturating_sub(start),
                  epoch: CURRENT,
                },
              )
              .unwrap_or_default(),
          );
          union.push((start, end, place));
        }
      }
    }
    let copied = owned.len();
    let cut = chunks.add(owned);
    for value in values.iter_mut() {
      let Repr::Pieces(pieces) = &mut value.repr else {
        continue;
      };
      for piece in pieces.iter_mut().filter(|piece| piece.chunk == chunk) {
        // The union is sorted by start and disjoint: the run covering the piece is the last starting at or before it,
        // found by a binary search (a scan per piece was O(pieces x runs), A-787 part 2's red).
        let Some((start, _, place)) = union
          .partition_point(|(start, _, _)| *start <= piece.at)
          .checked_sub(1)
          .and_then(|last| union.get(last))
          .filter(|(_, end, _)| piece.at < *end)
        else {
          continue;
        };
        let before = *piece;
        piece.at = place.saturating_add(piece.at.saturating_sub(*start));
        piece.chunk = cut;
        // An owned chunk has no layers: its pieces read it as it is.
        piece.epoch = CURRENT;
        chunks.retain_piece(piece);
        chunks.release_piece(&before, blocks);
      }
    }
    cut_blocks = cut_blocks.saturating_add(1);
    cut_bytes = cut_bytes.saturating_add(copied);
  }
  (cut_blocks, cut_bytes)
}

#[cfg(test)]
mod tests {
  //! The history's oracle: over generated chains of ops on one file, every version's value materializes to exactly
  //! what the engine's `apply` made of the version before it; the chunks a chain holds are its pieces' chunks and no
  //! more (released values free them, and the file blocks they name with them); a version that changes a few bytes of a
  //! large file costs those bytes and its list, not the file; the latest value copies nothing (A-728); and compaction
  //! keeps every version's cost within a whole copy.
  #![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
  )]

  use super::*;
  use crate::dims::Files;
  use proptest::prelude::*;

  /// The remap as it was before [`KeptIndex`]: each piece's cursor looked up by a scan of every kept run, the first in
  /// order covering it. The oracle the index must equal.
  fn remapped_by_scan(value: &Value, kept: &[Kept], anchor: usize) -> Vec<Piece> {
    let mut out = Vec::new();
    for piece in value.pieces_slice() {
      let end = piece.at + piece.len;
      let mut cursor = piece.at;
      while cursor < end {
        let covering = kept
          .iter()
          .find(|run| run.chunk == piece.chunk && run.at <= cursor && cursor < run.at + run.len);
        if let Some(run) = covering {
          let stop = end.min(run.at + run.len);
          out.push(Piece {
            chunk: anchor,
            at: run.out + (cursor - run.at),
            len: stop - cursor,
            epoch: 0,
          });
          cursor = stop;
        } else {
          let stop = kept
            .iter()
            .filter(|run| run.chunk == piece.chunk && run.at > cursor)
            .map(|run| run.at)
            .min()
            .unwrap_or(end)
            .min(end);
          out.push(Piece {
            chunk: piece.chunk,
            at: cursor,
            len: stop - cursor,
            epoch: piece.epoch,
          });
          cursor = stop;
        }
      }
    }
    out
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]

    /// A-787 part 2's red (a re-anchor O(pieces x runs)): do remap generated pieces against generated kept runs over a
    /// few chunks, disjoint or overlapping, by the index; expect exactly what the scan makes.
    #[test]
    fn the_indexed_remap_is_the_scans(
      pieces in prop::collection::vec((0usize..3, 0usize..200, 1usize..40), 0..40),
      runs in prop::collection::vec((0usize..3, 0usize..200, 0usize..40, 0usize..500), 0..40),
    ) {
      let value = Value {
        repr: Repr::Pieces(pieces.iter().map(|&(chunk, at, len)| Piece { chunk, at, len, epoch: CURRENT }).collect()),
        len: 0,
        own: None,
      };
      let kept: Vec<Kept> = runs.iter().map(|&(chunk, at, len, out)| Kept { chunk, at, len, out }).collect();
      let index = KeptIndex::new(&kept);
      let indexed = value.remapped(&index, 9);
      let scanned = remapped_by_scan(&value, &kept, 9);
      prop_assert_eq!(indexed, scanned);
    }
  }

  /// A generated op over a file of `len` bytes: kind, offset share, length, and the post-state offset.
  fn op_of(kind: u8, at: u64, len: u64, src: u64) -> Op {
    let kind = match kind % 5 {
      0 => OpKind::Overwrite,
      1 => OpKind::Insert,
      2 => OpKind::Delete,
      3 => OpKind::Extend,
      _ => OpKind::Truncate,
    };
    Op {
      kind,
      flags: 0,
      path: 0,
      at,
      len,
      src,
    }
  }

  /// The engine's `apply`, restated: the oracle the values are held to.
  fn apply(base: &[u8], ops: &[Op], post: &[u8]) -> Vec<u8> {
    crate::engine::apply_for_tests(base, ops, post)
  }

  /// Ops sorted by offset (the deriver's shape) over a file of `len` bytes, from generated tuples.
  fn ops_over(len: u64, raw: &[(u8, u16, u16, u16)]) -> Vec<Op> {
    let mut ops: Vec<Op> = raw
      .iter()
      .map(|(kind, at, op_len, src)| {
        let at = if len == 0 {
          0
        } else {
          u64::from(*at) % (len + 1)
        };
        op_of(*kind, at, u64::from(*op_len) % 64, u64::from(*src) % 256)
      })
      .collect();
    ops.sort_by_key(|op| op.at);
    ops
  }

  /// The file `f`'s first value: `bytes` set and its block named.
  fn first_value(chunks: &mut Chunks, files: &mut Files, bytes: &[u8]) -> Value {
    files.insert("f", bytes.to_vec());
    let block = files.hold_block_of("f").unwrap();
    Value::named(chunks, files.blocks_mut(), block, bytes.len())
  }

  /// One version as the engine makes it (A-793): the file set to `next`, the latest value superseded, the path's history
  /// re-anchored on the new block, or that block named whole when the ops keep nothing of the latest; the new value
  /// pushed. Whether it re-anchored.
  fn version(
    chunks: &mut Chunks,
    files: &mut Files,
    values: &mut Vec<Value>,
    (ops, next): (&[Op], &[u8]),
  ) -> bool {
    files.insert("f", next.to_vec());
    if let Some(latest) = values.last_mut() {
      latest.supersede();
    }
    let block = files.block_of("f").unwrap();
    // Published at once: no reader stands between this test's re-anchor and its repoint.
    let mut repoints = Vec::new();
    let anchored = reanchor(
      values.iter_mut().collect(),
      chunks,
      files.blocks_mut(),
      (block, ops),
      &mut repoints,
    );
    for repoint in repoints {
      assert_eq!(apply_repoint(chunks, files.blocks_mut(), repoint), Ok(()));
    }
    let (value, anchored) = match anchored {
      Some(done) => (done.value, true),
      None => {
        let block = files.hold_block_of("f").unwrap();
        (
          Value::named(chunks, files.blocks_mut(), block, next.len()),
          false,
        )
      }
    };
    values.push(value);
    anchored
  }

  /// The most of a value of `len` bytes that `ops` can leave unkept: what they overwrite, delete or truncate.
  fn removed_by(ops: &[Op], len: usize) -> usize {
    ops
      .iter()
      .map(|op| match op.kind {
        OpKind::Overwrite | OpKind::Delete => op.len as usize,
        OpKind::Truncate => len.saturating_sub(op.at as usize),
        _ => 0,
      })
      .sum::<usize>()
      .min(len)
  }

  /// Releases every value, then removes the file: neither the chunks nor the blocks may hold anything after.
  fn release_all(chunks: &mut Chunks, files: &mut Files, values: Vec<Value>) {
    for value in values {
      value.release(chunks, files.blocks_mut());
    }
    files.remove("f");
    assert_eq!((chunks.bytes(), files.blocks().live()), (0, 0));
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]
    /// W2, A-728, A-793. Do: from a generated first value, apply generated op chains version after version as the
    /// engine does (the file set, the latest superseded, the history re-anchored on the new block or the block named
    /// whole), checking every value kept so far; then release every value and remove the file. Expect: every version
    /// materializes to `apply`'s bytes; the history owns no more than what the changes removed of the values they
    /// superseded, and the small values compaction stored whole; every list costs at most its value's bytes (or one
    /// piece); the arena's live bytes are exactly what the values' pieces name; the files' arena holds no more blocks
    /// than the current one, the first, and one for each change that kept nothing; and after the release neither the
    /// arena nor the blocks hold anything.
    #[test]
    fn every_version_is_apply_and_shares_what_it_kept(
      first in prop::collection::vec(any::<u8>(), 0..512),
      chain in prop::collection::vec(prop::collection::vec((any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>()), 0..6), 1..12),
      post in prop::collection::vec(any::<u8>(), 256..512),
    ) {
      let mut chunks = Chunks::default();
      let mut files = Files::default();
      let mut values = vec![first_value(&mut chunks, &mut files, &first)];
      let mut bytes = vec![first.clone()];
      let (mut removed, mut ops_total, mut whole_changes) = (0usize, 0usize, 0usize);
      for raw in &chain {
        let previous = bytes.last().unwrap().clone();
        let ops = ops_over(previous.len() as u64, raw);
        let next = apply(&previous, &ops, &post);
        if version(&mut chunks, &mut files, &mut values, (&ops, &next)) {
          removed += removed_by(&ops, previous.len());
        } else {
          whole_changes += 1;
        }
        ops_total += ops.len();
        bytes.push(next);
        // A value compacts only when its pieces outweigh it, and each op adds at most two pieces to it.
        let small = PIECE_BYTES * (2 * ops_total + 3);
        let compacted: usize = bytes.iter().map(Vec::len).filter(|len| *len < small).sum();
        prop_assert!(
          chunks.owned_bytes() <= removed + compacted,
          "owned {} for {} removed and {} in small values", chunks.owned_bytes(), removed, compacted
        );
        prop_assert!(files.blocks().live() <= 2 + whole_changes, "{} blocks", files.blocks().live());
        for (value, expected) in values.iter().zip(&bytes) {
          prop_assert!(value.list_bytes() <= value.len().max(PIECE_BYTES));
          prop_assert!(value.equals((&chunks, files.blocks()), expected));
          prop_assert_eq!(&value.materialize(&chunks, files.blocks()).unwrap(), expected);
        }
        prop_assert_eq!(chunks.referenced_bytes(values.iter()), chunks.bytes());
      }
      for value in values {
        value.release(&mut chunks, files.blocks_mut());
      }
      files.remove("f");
      prop_assert_eq!(chunks.bytes(), 0);
      prop_assert_eq!(files.blocks().live(), 0);
    }
  }

  /// Shape: maximum chain length in `applied_equals_is_the_bytes_compared`, deliberately exceeding
  /// [`PROMOTE_MIN_VALUES`] (`11 + 4 = 15`) so proptest histories cross into `Repr::Tree` (A-948).
  const TREE_CROSSING_CHAIN_MAX: usize = PROMOTE_MIN_VALUES + 4;

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]
    /// §4.16 "The verdict" (the whole-file identity check). Do: from a generated first value, build a head by a
    /// generated chain of versions (each made as the engine makes it, or, at a generated version, stored whole as an
    /// owned copy so it shares nothing); pick a generated base among the versions and generated ops over it, the
    /// head's own last ops among them so the two converge. Expect: `applied_equals` answers exactly whether `apply`
    /// of the ops to the base's bytes equals the head's bytes, for every pick.
    #[test]
    fn applied_equals_is_the_bytes_compared(
      first in prop::collection::vec(any::<u8>(), 0..256),
      chain in prop::collection::vec(prop::collection::vec((any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>()), 0..5), 1..=TREE_CROSSING_CHAIN_MAX),
      whole_at in any::<u8>(),
      pick in any::<u8>(),
      raw in prop::collection::vec((any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>()), 0..5),
      converge in any::<bool>(),
      post in prop::collection::vec(any::<u8>(), 0..300),
    ) {
      let mut chunks = Chunks::default();
      let mut files = Files::default();
      let mut values = vec![first_value(&mut chunks, &mut files, &first)];
      let mut made = vec![(first.clone(), Vec::new())];
      for (n, step) in chain.iter().enumerate() {
        let previous = made.last().unwrap().0.clone();
        let ops = ops_over(previous.len() as u64, step);
        let next = apply(&previous, &ops, &post);
        if n == usize::from(whole_at) % chain.len() {
          files.insert("f", next.clone());
          if let Some(latest) = values.last_mut() {
            latest.supersede();
          }
          values.push(Value::whole(&mut chunks, &next));
        } else {
          version(&mut chunks, &mut files, &mut values, (&ops, &next));
        }
        made.push((next, ops));
      }
      let (head_bytes, head_ops) = made.last().unwrap();
      // Converging: the version before the head, with the ops that made the head of it.
      let at = if converge { made.len() - 2 } else { usize::from(pick) % made.len() };
      let base_bytes = &made[at].0;
      let ops = if converge {
        head_ops.clone()
      } else {
        ops_over(base_bytes.len() as u64, &raw)
      };
      let expected = apply(base_bytes, &ops, &post) == *head_bytes;
      prop_assert_eq!(values[at].applied_equals(
        (&chunks, files.blocks()),
        (&ops, crate::named::Post::inline(&post)),
        values.last().unwrap(),
      ), expected);
    }
  }

  /// Shape: initial file length and truncate offset from shrunk proptest seed
  /// `cc 121041b2caafef65e20a20553673ef7d57c3fdd29ff693c37a5fadb95bc87eac` (A-948).
  const SEED_INITIAL_LEN: usize = 208;
  /// Shape: truncate offset from the same shrunk proptest seed (A-948).
  const SEED_TRUNCATE_AT: usize = 108;

  /// Builds a history that crosses [`PROMOTE_MIN_VALUES`] via layered overwrites and promotes to
  /// `Repr::Tree` on `Truncate` at [`SEED_TRUNCATE_AT`], then applies a `Value::whole` replacement
  /// and a subsequent `reanchor` (A-948).
  fn build_promoted_tree_then_whole_reanchor(
    chunks: &mut Chunks,
    files: &mut Files,
  ) -> (Vec<Value>, Vec<Vec<u8>>, usize) {
    let initial: Vec<u8> = (0..SEED_INITIAL_LEN)
      .map(|byte| (byte % 251) as u8)
      .collect();
    let mut values = vec![first_value(chunks, files, &initial)];
    let mut history_bytes = vec![initial];
    for step in 0..PROMOTE_MIN_VALUES {
      let mut next = history_bytes.last().unwrap().clone();
      let offset = step % SEED_TRUNCATE_AT;
      let patch = [next[offset].wrapping_add(1)];
      let ops = vec![op_of(0, offset as u64, 1, 0)];
      next = apply(&next, &ops, &patch);
      version(chunks, files, &mut values, (&ops, &next));
      history_bytes.push(next);
    }
    let truncate_ops = vec![op_of(4, SEED_TRUNCATE_AT as u64, 36, 0)];
    let truncated = apply(history_bytes.last().unwrap(), &truncate_ops, &[]);
    version(chunks, files, &mut values, (&truncate_ops, &truncated));
    let promoted = values.len() - 1;
    assert!(
      matches!(values[promoted].repr, Repr::Tree { .. }),
      "non-vacuity: truncate past PROMOTE_MIN_VALUES must promote to Repr::Tree"
    );
    history_bytes.push(truncated.clone());
    // `whole_at` step (empty ops): replaces the file block and pushes a `Repr::Pieces` owned copy.
    files.insert("f", truncated.clone());
    values.last_mut().unwrap().supersede();
    values.push(Value::whole(chunks, &truncated));
    history_bytes.push(truncated.clone());
    // Follow-up `reanchor` over `Repr::Pieces` head with earlier `Repr::Tree` values in the slice.
    version(chunks, files, &mut values, (&[], &truncated));
    history_bytes.push(truncated);
    (values, history_bytes, promoted)
  }

  /// A-948 (pinned regression for seed
  /// `cc 121041b2caafef65e20a20553673ef7d57c3fdd29ff693c37a5fadb95bc87eac`): Do build a history
  /// that promotes to `Repr::Tree` on `Truncate` at offset 108 of a 208-byte file, follow it with
  /// a `Value::whole` replacement and a subsequent `reanchor`, then compare earlier `Repr::Tree`
  /// versions against the head via `applied_equals` (both matching and mismatching ops). Expect:
  /// every earlier `Repr::Tree` version retains its bytes across `reanchor`, `applied_equals`
  /// matches `apply` byte-for-byte on both matching and mismatching ops, and releasing every value
  /// leaves zero live chunks or blocks.
  #[test]
  fn applied_equals_survives_whole_replace_and_reanchor_after_tree_promotion() {
    let mut chunks = Chunks::default();
    let mut files = Files::default();
    let (values, history_bytes, promoted) =
      build_promoted_tree_then_whole_reanchor(&mut chunks, &mut files);
    let head = values.last().unwrap();
    let head_bytes = history_bytes.last().unwrap();
    for (value, expected) in values.iter().zip(&history_bytes) {
      assert_eq!(
        value.materialize(&chunks, files.blocks()).as_ref(),
        Some(expected)
      );
    }
    assert!(values[promoted].applied_equals(
      (&chunks, files.blocks()),
      (&[], crate::named::Post::inline(&[])),
      head,
    ));
    let before_truncate = promoted - 1;
    let truncate_ops = vec![op_of(4, SEED_TRUNCATE_AT as u64, 36, 0)];
    assert!(values[before_truncate].applied_equals(
      (&chunks, files.blocks()),
      (&truncate_ops, crate::named::Post::inline(&[])),
      head,
    ));
    let flip = [head_bytes[0].wrapping_add(1)];
    let overwrite_zero = vec![op_of(0, 0, 1, 0)];
    assert!(!values[promoted].applied_equals(
      (&chunks, files.blocks()),
      (&overwrite_zero, crate::named::Post::inline(&flip)),
      head,
    ));
    let same = [head_bytes[0]];
    assert!(values[promoted].applied_equals(
      (&chunks, files.blocks()),
      (&overwrite_zero, crate::named::Post::inline(&same)),
      head,
    ));
    release_all(&mut chunks, &mut files, values);
  }

  /// A-948: Do call `Value::runs_equal_pieces` with explicit zero-length `Piece { len: 0, .. }`
  /// entries in leading, interior, and trailing positions (including unbacked `chunk: usize::MAX`
  /// zero-length entries that would fail `bytes_of` if `theirs.find(|p| p.len > 0)` were reverted
  /// to `theirs.next()`), across both `Applied::Shared` and `Applied::Post` runs and mismatching
  /// bytes. Expect: matching runs return `true` across all zero-length placements and mismatching
  /// runs return `false`.
  #[test]
  fn runs_equal_pieces_skips_zero_length_pieces_in_all_positions() {
    let mut chunks = Chunks::default();
    let files = Files::default();
    let left_chunk = chunks.add(b"abcd".to_vec());
    let right_chunk = chunks.add(b"efgh".to_vec());
    let left_piece = Piece {
      chunk: left_chunk,
      at: 0,
      len: 4,
      epoch: CURRENT,
    };
    let right_piece = Piece {
      chunk: right_chunk,
      at: 0,
      len: 4,
      epoch: CURRENT,
    };
    let zero_unbacked = Piece {
      chunk: usize::MAX,
      at: 0,
      len: 0,
      epoch: CURRENT,
    };
    let zero_backed = Piece {
      chunk: left_chunk,
      at: 0,
      len: 0,
      epoch: CURRENT,
    };
    let matching_runs = || {
      vec![
        Applied::Shared(left_piece),
        Applied::Post { src: 0, len: 4 },
      ]
    };
    let post = crate::named::Post::inline(b"efgh");

    // Leading, interior, and trailing zero-length pieces individually and combined.
    let leading = [zero_unbacked, left_piece, right_piece];
    let interior = [left_piece, zero_backed, zero_unbacked, right_piece];
    let all_positions = [
      zero_unbacked,
      left_piece,
      zero_backed,
      zero_unbacked,
      right_piece,
      zero_unbacked,
    ];
    for pieces in [&leading[..], &interior[..], &all_positions[..]] {
      assert!(Value::runs_equal_pieces(
        (&chunks, files.blocks()),
        (matching_runs(), post),
        pieces,
      ));
    }
    let mismatch_post = crate::named::Post::inline(b"efgX");
    assert!(!Value::runs_equal_pieces(
      (&chunks, files.blocks()),
      (matching_runs(), mismatch_post),
      &all_positions,
    ));
    // Direct-call exhaustion checks: trailing unread bytes inside `current` or trailing non-zero
    // pieces in `theirs` must return `false`, while empty runs against only zero-length pieces match.
    let short_run = vec![Applied::Post { src: 0, len: 2 }];
    assert!(!Value::runs_equal_pieces(
      (&chunks, files.blocks()),
      (short_run, crate::named::Post::inline(b"ab")),
      &[left_piece],
    ));
    assert!(!Value::runs_equal_pieces(
      (&chunks, files.blocks()),
      (vec![Applied::Shared(left_piece)], post),
      &[left_piece, zero_unbacked, right_piece],
    ));
    assert!(Value::runs_equal_pieces(
      (&chunks, files.blocks()),
      (Vec::new(), post),
      &[zero_unbacked, zero_backed],
    ));
    assert!(!Value::runs_equal_pieces(
      (&chunks, files.blocks()),
      (Vec::new(), post),
      &[zero_unbacked, left_piece],
    ));
  }

  /// A version's bytes from the piece tree, each run read from its source.
  fn tree_bytes(
    trees: &crate::piece_tree::PieceTrees,
    version: &crate::piece_tree::Version,
    sources: &[Vec<u8>],
  ) -> Vec<u8> {
    let mut out = Vec::new();
    let len = trees.len(version).unwrap();
    trees
      .read(version, (0, len), &mut |run| {
        out.extend_from_slice(&sources[run.source][run.at as usize..(run.at + run.len) as usize]);
      })
      .unwrap();
    out
  }

  /// The parts the engine's `segments` make of a change to a version of `len` bytes, its added runs in source
  /// `source`; the whole next value in source `whole` when the post-state is shorter than an op declares (`apply`
  /// clamps, and the re-anchor treats it as a whole replace).
  fn parts_of(
    len: u64,
    ops: &[Op],
    (post_len, source, whole, next_len): (u64, usize, usize, u64),
  ) -> Vec<crate::piece_tree::Part> {
    use crate::engine::Segment;
    use crate::piece_tree::{Part, Run};
    let segments = crate::engine::segments(len, ops);
    let clamped = segments
      .iter()
      .any(|segment| matches!(*segment, Segment::Post { src, len } if src + len > post_len));
    if clamped {
      return vec![Part::Added(Run {
        source: whole,
        at: 0,
        len: next_len,
      })];
    }
    segments
      .iter()
      .map(|segment| match *segment {
        Segment::Base { start, len } => Part::Kept { from: start, len },
        Segment::Post { src, len } => Part::Added(Run {
          source,
          at: src,
          len,
        }),
      })
      .collect()
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]
    /// A-818 piece 1, the oracle (main's order of 2026-11-21 09:40: every version's reads equal to today's re-anchor).
    /// Do: from a generated first value, apply generated op chains version after version, both as the engine makes
    /// them today (the history re-anchored on each new block, A-793/A-809) and as a persistent piece tree a version
    /// rebuilt from the one before by the engine's own `segments`; after every change read every version kept so far,
    /// whole and at a generated range, both ways. Expect: every version's bytes and every range of them are the
    /// re-anchored value's and `apply`'s, however many versions came after it.
    #[test]
    fn every_piece_tree_version_reads_as_the_reanchored_history(
      first in prop::collection::vec(any::<u8>(), 0..512),
      chain in prop::collection::vec(prop::collection::vec((any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>()), 0..6), 1..16),
      post in prop::collection::vec(any::<u8>(), 256..512),
      range in (any::<u16>(), any::<u16>()),
    ) {
      use crate::piece_tree::{PieceTrees, Run};
      let mut chunks = Chunks::default();
      let mut files = Files::default();
      let mut values = vec![first_value(&mut chunks, &mut files, &first)];
      let mut trees = PieceTrees::default();
      let mut sources = vec![first.clone(), post.clone()];
      let mut versions = vec![trees.of_runs(&[Run { source: 0, at: 0, len: first.len() as u64 }]).unwrap()];
      let mut bytes = vec![first.clone()];
      for raw in &chain {
        let previous = bytes.last().unwrap().clone();
        let ops = ops_over(previous.len() as u64, raw);
        let next = apply(&previous, &ops, &post);
        version(&mut chunks, &mut files, &mut values, (&ops, &next));
        sources.push(next.clone());
        let parts = parts_of(previous.len() as u64, &ops, (post.len() as u64, 1, sources.len() - 1, next.len() as u64));
        let made = trees.rebuild(versions.last().unwrap(), &parts).unwrap();
        versions.push(made);
        bytes.push(next);
        for ((value, tree), expected) in values.iter().zip(&versions).zip(&bytes) {
          let read = tree_bytes(&trees, tree, &sources);
          prop_assert_eq!(&read, expected);
          prop_assert_eq!(&read, &value.materialize(&chunks, files.blocks()).unwrap());
          let len = expected.len();
          let from = if len == 0 { 0 } else { usize::from(range.0) % len };
          let take = usize::from(range.1) % (len - from + 1);
          let mut cut = Vec::new();
          trees.read(tree, (from as u64, take as u64), &mut |run| {
            cut.extend_from_slice(&sources[run.source][run.at as usize..(run.at + run.len) as usize]);
          }).unwrap();
          let reanchored = value.read((&chunks, files.blocks()), from, from + take).unwrap();
          prop_assert_eq!(&cut, &reanchored);
          prop_assert_eq!(&cut[..], &expected[from..from + take]);
        }
      }
      for tree in versions {
        trees.release(tree);
      }
      prop_assert_eq!(trees.live(), 0);
      release_all(&mut chunks, &mut files, values);
    }
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]
    /// A-818 piece 2a, the oracle (main's ruling of 2026-11-21 10:35: every version's reads equal to today's
    /// re-anchor). Do: from a generated first value, apply generated op chains version after version, both as the
    /// engine makes them today and as trees of byte identities whose places one index keeps (`crate::byte_places`):
    /// the engine's own `segments` the parts, each removed range copied out of the file before the change, a change
    /// whose post-state is short a whole replace; after every change read every version, whole and at a generated
    /// range; retire the versions before a generated floor once. Expect: every retained version's bytes and range are
    /// the re-anchored value's and `apply`'s; the stored bytes are no more than what the changes removed.
    #[test]
    fn every_identity_version_reads_as_the_reanchored_history(
      first in prop::collection::vec(any::<u8>(), 0..512),
      chain in prop::collection::vec(prop::collection::vec((any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>()), 0..6), 1..16),
      post in prop::collection::vec(any::<u8>(), 256..512),
      range in (any::<u16>(), any::<u16>()),
      floor_at in any::<u8>(),
    ) {
      use crate::byte_places::{BytePlaces, Place};
      use crate::piece_tree::{Part, PieceTrees};
      let mut chunks = Chunks::default();
      let mut files = Files::default();
      let mut values = vec![first_value(&mut chunks, &mut files, &first)];
      let mut trees = PieceTrees::default();
      let (mut places, run) = BytePlaces::first(first.len() as u64);
      let mut versions = vec![trees.of_runs(&run.into_iter().collect::<Vec<_>>()).unwrap()];
      let mut stored: Vec<Vec<u8>> = Vec::new();
      let mut bytes = vec![first.clone()];
      let (mut floor, mut removed) = (0usize, 0usize);
      for (step, raw) in chain.iter().enumerate() {
        let previous = bytes.last().unwrap().clone();
        let ops = ops_over(previous.len() as u64, raw);
        let next = apply(&previous, &ops, &post);
        version(&mut chunks, &mut files, &mut values, (&ops, &next));
        let mut parts = parts_of(previous.len() as u64, &ops, (post.len() as u64, 1, 1, next.len() as u64));
        if parts.iter().filter_map(|part| match part { Part::Kept { len, .. } => Some(*len), Part::Added(_) => None }).sum::<u64>() + parts.iter().filter_map(|part| match part { Part::Added(run) => Some(run.len), Part::Kept { .. } => None }).sum::<u64>() != next.len() as u64 {
          parts = vec![Part::Added(crate::piece_tree::Run { source: 1, at: 0, len: next.len() as u64 })];
        }
        let made = places.change((step + 1) as u64, &parts, &mut |at, len| {
          removed += len as usize;
          stored.push(previous[at as usize..(at + len) as usize].to_vec());
          Ok((stored.len() - 1, 0))
        }).unwrap();
        let tree = trees.rebuild(versions.last().unwrap(), &made).unwrap();
        versions.push(tree);
        bytes.push(next);
        if step == usize::from(floor_at) % chain.len() {
          floor = step;
          places.retire_through(floor as u64, &mut |chunk| stored[chunk].clear());
        }
        let newest = bytes.last().unwrap().clone();
        let read = |tree: &crate::piece_tree::Version, (from, take): (u64, u64)| {
          let mut out = Vec::new();
          trees.read(tree, (from, take), &mut |run| {
            places.locate((run.at, run.len), &mut |place| match place {
              Place::Current { at, len } => out.extend_from_slice(&newest[at as usize..(at + len) as usize]),
              Place::Stored { chunk, at, len } => out.extend_from_slice(&stored[chunk][at as usize..(at + len) as usize]),
            }).unwrap();
          }).unwrap();
          out
        };
        for ((value, tree), expected) in values.iter().zip(&versions).zip(&bytes).skip(floor) {
          prop_assert_eq!(&read(tree, (0, expected.len() as u64)), expected);
          prop_assert_eq!(&value.materialize(&chunks, files.blocks()).unwrap(), expected);
          let len = expected.len();
          let from = if len == 0 { 0 } else { usize::from(range.0) % len };
          let take = usize::from(range.1) % (len - from + 1);
          let cut = read(tree, (from as u64, take as u64));
          prop_assert_eq!(&cut, &value.read((&chunks, files.blocks()), from, from + take).unwrap());
        }
        let held: usize = stored.iter().map(Vec::len).sum();
        prop_assert!(held <= removed);
      }
      for tree in versions {
        trees.release(tree);
      }
      prop_assert_eq!(trees.live(), 0);
      release_all(&mut chunks, &mut files, values);
    }
  }

  /// W2, A-793. Do: a 1 MiB file, then 64 versions each overwriting 64 bytes of its own range, made as the engine
  /// makes them; then release everything. Expect: the history holds the current file's block, which the latest names
  /// and every earlier version shares, and the 64 bytes each change overwrote, owned; not the first file's block (A-728
  /// part 2 kept it whole), and not 64 copies of the file; every version reads back; nothing is left after the release.
  #[test]
  fn small_overwrites_of_a_large_file_cost_what_they_wrote() {
    const FILE: usize = 1 << 20;
    const EDIT: u64 = 64;
    const EDITS: usize = 64;
    let mut chunks = Chunks::default();
    let mut files = Files::default();
    let mut bytes: Vec<u8> = (0..FILE).map(|n| (n % 251) as u8).collect();
    let mut values = vec![first_value(&mut chunks, &mut files, &bytes)];
    let mut versions = vec![bytes.clone()];
    for n in 0..EDITS {
      let at = (n * FILE / EDITS) as u64;
      let post = vec![n as u8; EDIT as usize];
      let ops = [op_of(0, at, EDIT, 0)];
      let next = apply(&bytes, &ops, &post);
      assert!(
        version(&mut chunks, &mut files, &mut values, (&ops, &next)),
        "edit {n} re-anchored"
      );
      bytes = next;
      versions.push(bytes.clone());
    }
    assert_eq!(
      chunks.owned_bytes(),
      EDITS * EDIT as usize,
      "each change's overwritten bytes, once"
    );
    assert_eq!(
      chunks.bytes(),
      FILE + EDITS * (EDIT as usize + LAYER_BYTES),
      "the current block, and each change's layer: its bytes and its entry"
    );
    assert_eq!(files.blocks().live(), 1, "the current file's block alone");
    for (value, expected) in values.iter().zip(&versions) {
      assert_eq!(
        &value.materialize(&chunks, files.blocks()).unwrap(),
        expected
      );
    }
    release_all(&mut chunks, &mut files, values);
  }

  /// A-728, A-793. Do: a file's block named as a value; a small overwrite made over it; then a whole replace of the
  /// result; then the file removed and every value released. Expect: naming copies no byte; the overwrite cuts the
  /// first block to its 8 overwritten bytes and lets it go; the whole replace keeps nothing of the value it supersedes,
  /// so that version's block stays as its bytes beside the replacing file's; every value reads back exactly, the first
  /// ones after the file is gone; nothing is left after the release.
  #[test]
  fn a_whole_replace_keeps_the_block_it_replaced() {
    let mut files = Files::default();
    let first: Vec<u8> = (0..4096u32)
      .map(|n| u8::try_from(n % 251).unwrap())
      .collect();
    let mut chunks = Chunks::default();
    let mut values = vec![first_value(&mut chunks, &mut files, &first)];
    assert_eq!(chunks.owned_bytes(), 0, "naming the block copies nothing");
    assert_eq!(chunks.bytes(), first.len());
    let ops = [op_of(0, 100, 8, 0)];
    let next = apply(&first, &ops, &[7u8; 8]);
    assert!(version(&mut chunks, &mut files, &mut values, (&ops, &next)));
    assert_eq!(
      chunks.owned_bytes(),
      8,
      "the first block cut to the 8 bytes overwritten"
    );
    assert_eq!(files.blocks().live(), 1, "the first block let go");
    let replace = [op_of(4, 0, 0, 0), op_of(3, 0, 16, 0)];
    let replaced = apply(&next, &replace, &[9u8; 16]);
    assert!(
      !version(&mut chunks, &mut files, &mut values, (&replace, &replaced)),
      "a whole replace keeps nothing"
    );
    assert_eq!(chunks.owned_bytes(), 8);
    assert_eq!(
      files.blocks().live(),
      2,
      "the replaced version's block and the replacing file's"
    );
    files.remove("f");
    read_back_then_released(&mut chunks, &mut files, values, &[&first, &next, &replaced]);
  }

  /// Every one of `values` reads back as its `expected` bytes; then each is released, and nothing is left.
  fn read_back_then_released(
    chunks: &mut Chunks,
    files: &mut Files,
    values: Vec<Value>,
    expected: &[&Vec<u8>],
  ) {
    for (value, expected) in values.iter().zip(expected) {
      assert_eq!(
        &&value.materialize(chunks, files.blocks()).unwrap(),
        expected
      );
    }
    for value in values {
      value.release(chunks, files.blocks_mut());
    }
    assert_eq!((chunks.bytes(), files.blocks().live()), (0, 0));
  }

  /// A-728 part 4, A-793. Do: overwrite 4 bytes of a file while another holder keeps its first block (as the identity
  /// table or a branch's map would); then let that holder go. Expect the re-anchor to move the kept runs to the new
  /// block but not cut the first block, which the other holder keeps: nothing copied, the 4 overwritten bytes still read
  /// from it; every value reads back; nothing is left after the release.
  #[test]
  fn a_reanchor_leaves_a_block_another_holder_keeps() {
    FULL_REANCHOR_ONLY.with(|full| full.set(true));
    let mut files = Files::default();
    let mut chunks = Chunks::default();
    let first = vec![1u8; 512];
    let mut values = vec![first_value(&mut chunks, &mut files, &first)];
    let held = files.hold_block_of("f").unwrap();
    let ops = [op_of(0, 10, 4, 0)];
    let next = apply(&first, &ops, &[2u8; 4]);
    assert!(version(&mut chunks, &mut files, &mut values, (&ops, &next)));
    assert_eq!(
      chunks.owned_bytes(),
      0,
      "a block another holder keeps is not cut"
    );
    assert_eq!(
      files.blocks().live(),
      2,
      "the held first block and the current one"
    );
    files.blocks_mut().release(held);
    for (value, expected) in values.iter().zip([&first, &next]) {
      assert_eq!(
        &value.materialize(&chunks, files.blocks()).unwrap(),
        expected
      );
    }
    release_all(&mut chunks, &mut files, values);
    FULL_REANCHOR_ONLY.with(|full| full.set(false));
  }

  /// A-803 (the layered anchor's rule). Do: overwrite 4 bytes of a file while another holder keeps its first block; then
  /// let that holder go. Expect the change to take the layered path, copy the 4 bytes it overwrote as the anchor's
  /// layer and let its hold on the first block go, so the first block lives only while the other holder keeps it; every
  /// value reads back; nothing is left after the release.
  #[test]
  fn a_layered_change_copies_what_it_overwrote_whoever_holds_the_block() {
    let mut files = Files::default();
    let mut chunks = Chunks::default();
    let first = vec![1u8; 512];
    let mut values = vec![first_value(&mut chunks, &mut files, &first)];
    let held = files.hold_block_of("f").unwrap();
    let ops = [op_of(0, 10, 4, 0)];
    let next = apply(&first, &ops, &[2u8; 4]);
    assert!(version(&mut chunks, &mut files, &mut values, (&ops, &next)));
    assert_eq!(chunks.owned_bytes(), 4, "the overwritten bytes, copied");
    files.blocks_mut().release(held);
    assert_eq!(
      files.blocks().live(),
      1,
      "the current block alone once the holder goes"
    );
    for (value, expected) in values.iter().zip([&first, &next]) {
      assert_eq!(
        &value.materialize(&chunks, files.blocks()).unwrap(),
        expected
      );
    }
    release_all(&mut chunks, &mut files, values);
  }

  /// Allocates a `TreeVersionHandle`, releases it, and allocates a fresh version that reuses the
  /// same slot with an advanced generation, returning `(stale, fresh)`.
  fn alloc_reused_tree_version_pair(chunks: &mut Chunks) -> (TreeVersionHandle, TreeVersionHandle) {
    let stale = chunks
      .alloc_tree_version_of_runs(&[Run {
        source: IDENTITIES,
        at: 0,
        len: 8,
      }])
      .unwrap();
    assert!(chunks.tree_version(stale).is_some());
    chunks.release_tree_version(stale);
    assert!(chunks.tree_version(stale).is_none());
    let fresh = chunks
      .alloc_tree_version_of_runs(&[Run {
        source: IDENTITIES,
        at: 0,
        len: 16,
      }])
      .unwrap();
    assert_eq!(fresh.slot, stale.slot, "slot must be reused");
    assert_ne!(
      fresh.generation, stale.generation,
      "generation must advance on slot reuse"
    );
    (stale, fresh)
  }

  /// Builds a `Repr::Tree` value pointing at `stale` and verifies `concrete`/`materialize` refuse it.
  fn assert_stale_tree_value_returns_none(
    chunks: &mut Chunks,
    files: &Files,
    stale: TreeVersionHandle,
  ) {
    let (places, _) = BytePlaces::first(16);
    let anchor = chunks.add(vec![0u8; 16]);
    chunks.retain(anchor);
    let tree = chunks.alloc_path_tree(PathTree {
      anchor,
      places,
      next_seq: 1,
      live_seqs: std::collections::BTreeMap::new(),
      latest_runs: 1,
    });
    let stale_value = Value {
      repr: Repr::Tree {
        tree,
        seq: 0,
        version: stale,
        extra_chunks: Vec::new(),
      },
      len: 8,
      own: None,
    };
    assert!(stale_value.concrete(chunks).is_none());
    assert!(stale_value.materialize(chunks, files.blocks()).is_none());
  }

  /// CLAUDE.md §3 (generational handles). Do: allocate a `TreeVersionHandle`, release it so its
  /// slot enters `free_tree_versions` with a bumped generation, then allocate a new version that
  /// reuses the same slot. Expect: the stale handle returns `None` from `tree_version` and
  /// `fill_tree_version` (both as source and as target), `Value::concrete`/`materialize` return
  /// `None` rather than silent empty bytes, and stale `retain_tree_version`/`release_tree_version`
  /// leave the live occupant intact.
  #[test]
  fn stale_tree_version_handle_returns_none_and_never_aliases_reused_slot() {
    let mut chunks = Chunks::default();
    let files = Files::default();
    let (stale, fresh) = alloc_reused_tree_version_pair(&mut chunks);
    assert!(chunks.tree_version(stale).is_none());
    assert!(chunks.fill_tree_version(stale, fresh, &[]).is_none());
    assert!(chunks.fill_tree_version(fresh, stale, &[]).is_none());
    assert!(chunks.tree_version(fresh).is_some());
    let live_before = chunks.piece_trees.live();
    chunks.retain_tree_version(stale);
    chunks.release_tree_version(stale);
    assert_eq!(chunks.piece_trees.live(), live_before);
    assert_eq!(chunks.tree_nodes_bytes, live_before * TREE_NODE_BYTES);
    assert!(chunks.tree_version(fresh).is_some());
    assert_stale_tree_value_returns_none(&mut chunks, &files, stale);
    chunks.release_tree_version(fresh);
    assert_eq!(chunks.piece_trees.live(), 0);
    assert_eq!(chunks.tree_nodes_bytes, 0);
  }

  /// A-818 piece 2b / R3. Do: verify compile-time `FIRST_PLACE_BYTES` against a live
  /// `BytePlaces::first(1)` and check the derived `PROMOTE_MIN_VALUES` break-even threshold.
  /// Expect: `FIRST_PLACE_BYTES == BytePlaces::first(1).0.bytes()` and `PROMOTE_MIN_VALUES == 11`
  /// on 64-bit targets.
  #[test]
  fn promotion_threshold_matches_first_place_bytes() {
    assert_eq!(FIRST_PLACE_BYTES, BytePlaces::first(1).0.bytes());
    #[cfg(target_pointer_width = "64")]
    assert_eq!(PROMOTE_MIN_VALUES, 11);
    #[cfg(not(target_pointer_width = "64"))]
    assert!(PROMOTE_MIN_VALUES > 0);
  }

  /// Allocates a `PathTreeHandle`, retires it so its slot re-enters `free_trees` with a bumped
  /// generation, and allocates a fresh `PathTree` reusing the same slot, returning `(stale, fresh)`.
  fn alloc_reused_path_tree_pair(chunks: &mut Chunks) -> (PathTreeHandle, PathTreeHandle) {
    let make = |chunks: &mut Chunks, byte: u8| {
      let (places, _) = BytePlaces::first(16);
      let anchor = chunks.add(vec![byte; 16]);
      chunks.retain(anchor);
      chunks.alloc_path_tree(PathTree {
        anchor,
        places,
        next_seq: 1,
        live_seqs: std::collections::BTreeMap::from([(0, 1)]),
        latest_runs: 1,
      })
    };
    let stale = make(chunks, 1);
    assert!(chunks.path_tree(stale).is_some());
    let retired = chunks.retire_path_tree(stale).expect("live slot retires");
    chunks.tree_places_bytes = chunks
      .tree_places_bytes
      .saturating_sub(retired.places.bytes());
    assert!(chunks.path_tree(stale).is_none());
    let fresh = make(chunks, 2);
    assert_eq!(fresh.slot, stale.slot, "slot must be reused");
    assert_ne!(
      fresh.generation, stale.generation,
      "generation must advance on slot reuse"
    );
    (stale, fresh)
  }

  /// Builds a `Repr::Tree` value naming `stale` and verifies reads miss and `hold`/`release`
  /// leave `fresh`'s `live_seqs` untouched.
  fn assert_stale_path_tree_value_leaves_fresh_intact(
    chunks: &mut Chunks,
    files: &mut Files,
    (stale, fresh): (PathTreeHandle, PathTreeHandle),
  ) {
    let version = chunks
      .alloc_tree_version_of_runs(&[Run {
        source: IDENTITIES,
        at: 0,
        len: 16,
      }])
      .unwrap();
    let stale_value = Value {
      repr: Repr::Tree {
        tree: stale,
        seq: 0,
        version,
        extra_chunks: Vec::new(),
      },
      len: 16,
      own: None,
    };
    assert!(stale_value.concrete(chunks).is_none());
    assert!(stale_value.materialize(chunks, files.blocks()).is_none());
    let live_seqs_before = chunks.path_tree(fresh).unwrap().live_seqs.clone();
    stale_value.hold(chunks);
    assert_eq!(chunks.path_tree(fresh).unwrap().live_seqs, live_seqs_before);
    stale_value.clone().release(chunks, files.blocks_mut());
    stale_value.release(chunks, files.blocks_mut());
    assert_eq!(chunks.path_tree(fresh).unwrap().live_seqs, live_seqs_before);
  }

  /// CLAUDE.md §3 (generational handles). Do: allocate a `PathTreeHandle`, retire it so its slot
  /// re-enters `free_trees` with a bumped generation, then allocate a fresh `PathTree` reusing the
  /// same slot. Expect: every lookup/take/retire on the stale handle returns `None`, a `Repr::Tree`
  /// value carrying the stale handle returns `None` from `concrete`/`materialize`, and stale
  /// `hold`/`release` leave the fresh occupant's `live_seqs` intact.
  #[test]
  fn stale_path_tree_handle_returns_none_and_never_aliases_reused_slot() {
    let mut chunks = Chunks::default();
    let mut files = Files::default();
    let (stale, fresh) = alloc_reused_path_tree_pair(&mut chunks);
    assert!(chunks.path_tree(stale).is_none());
    assert!(chunks.path_tree_mut(stale).is_none());
    assert!(chunks.take_path_tree(stale).is_none());
    assert!(chunks.retire_path_tree(stale).is_none());
    assert_stale_path_tree_value_leaves_fresh_intact(&mut chunks, &mut files, (stale, fresh));
    assert!(chunks.path_tree(fresh).is_some());
  }

  /// Builds a live single-version `PathTree` backed by `files["old"]` for `apply_repoint` refusal
  /// tests, returning `(tree, anchor_slot, prev_version, new_version, old_block)`.
  fn setup_tree_repoint_fixture(
    chunks: &mut Chunks,
    files: &mut Files,
    prev_len: u64,
  ) -> (
    PathTreeHandle,
    usize,
    TreeVersionHandle,
    TreeVersionHandle,
    Block,
  ) {
    files.insert("old", b"0123456789abcdef".to_vec());
    let old_block = files.hold_block_of("old").unwrap();
    let anchor = chunks.add_source(Source::Block {
      block: old_block,
      len: 16,
    });
    chunks.retain(anchor);
    let (places, _) = BytePlaces::first(16);
    let tree = chunks.alloc_path_tree(PathTree {
      anchor,
      places,
      next_seq: 1,
      live_seqs: std::collections::BTreeMap::from([(0, 1), (1, 1)]),
      latest_runs: 1,
    });
    let prev = chunks
      .alloc_tree_version_of_runs(&[Run {
        source: IDENTITIES,
        at: 0,
        len: prev_len,
      }])
      .unwrap();
    let next = chunks.alloc_empty_tree_version();
    (tree, anchor, prev, next, old_block)
  }

  /// Asserts that `chunks.slots[anchor]` still holds `expected` as its `Source::Block`.
  fn assert_anchor_block(chunks: &Chunks, anchor: usize, expected: Block) {
    let found = match chunks.slots.get(anchor) {
      Some(Some((Source::Block { block, .. }, _))) => Some(*block),
      _ => None,
    };
    assert_eq!(
      found,
      Some(expected),
      "anchor block changed on early refusal"
    );
  }

  /// Exercises pre-places `apply_repoint` refusals (missing layer anchor, stale tree handle,
  /// stale target version, unordered `BytePlaces::change`, missing old block), asserting each
  /// returns its typed `RepointRefused` and leaves the anchor intact.
  fn assert_repoint_precheck_refusals(
    chunks: &mut Chunks,
    files: &mut Files,
    (tree, anchor, prev, next, old_block): (
      PathTreeHandle,
      usize,
      TreeVersionHandle,
      TreeVersionHandle,
      Block,
    ),
  ) {
    let layer_block = files.hold_block_of("swap").unwrap();
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::Layer {
          anchor: 99,
          block: layer_block,
          len: 16,
          number: 1,
          starts: Vec::new(),
        }),
      ),
      Err(RepointRefused::MissingLayerAnchor)
    );
    let (stale_tree, _fresh_tree) = alloc_reused_path_tree_pair(chunks);
    let swap = files.hold_block_of("swap").unwrap();
    files.blocks_mut().hold(old_block);
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::TreeStep {
          tree: stale_tree,
          prev_version: prev,
          new_version: next,
          swap_anchor: Some((swap, 16)),
          old_block,
          seq: 1,
          parts: vec![Part::Kept { from: 0, len: 16 }],
        }),
      ),
      Err(RepointRefused::MissingTreeAnchor)
    );
    let (stale_ver, _fresh_ver) = alloc_reused_tree_version_pair(chunks);
    let swap = files.hold_block_of("swap").unwrap();
    files.blocks_mut().hold(old_block);
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::TreeStep {
          tree,
          prev_version: prev,
          new_version: stale_ver,
          swap_anchor: Some((swap, 16)),
          old_block,
          seq: 1,
          parts: vec![Part::Kept { from: 0, len: 16 }],
        }),
      ),
      Err(RepointRefused::FillVersion)
    );
    assert_anchor_block(chunks, anchor, old_block);
  }

  /// Exercises `PlacesChange`, `MissingOldBlock`, and post-places `PieceTrees::rebuild`
  /// (`FillVersion`) refusals from `apply_repoint`.
  fn assert_repoint_places_and_fill_refusals(
    chunks: &mut Chunks,
    files: &mut Files,
    (tree, anchor, prev, next, old_block): (
      PathTreeHandle,
      usize,
      TreeVersionHandle,
      TreeVersionHandle,
      Block,
    ),
  ) {
    let swap = files.hold_block_of("swap").unwrap();
    files.blocks_mut().hold(old_block);
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::TreeStep {
          tree,
          prev_version: prev,
          new_version: next,
          swap_anchor: Some((swap, 16)),
          old_block,
          seq: 1,
          parts: vec![
            Part::Kept { from: 8, len: 8 },
            Part::Kept { from: 0, len: 8 },
          ],
        }),
      ),
      Err(RepointRefused::PlacesChange)
    );
    assert_anchor_block(chunks, anchor, old_block);
    files.insert("gone", b"ZZZZZZZZZZZZZZZZ".to_vec());
    let gone_block = files.block_of("gone").unwrap();
    files.remove("gone");
    let swap = files.hold_block_of("swap").unwrap();
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::TreeStep {
          tree,
          prev_version: prev,
          new_version: next,
          swap_anchor: Some((swap, 16)),
          old_block: gone_block,
          seq: 1,
          parts: vec![Part::Kept { from: 0, len: 16 }],
        }),
      ),
      Err(RepointRefused::MissingOldBlock)
    );
    assert_anchor_block(chunks, anchor, old_block);
    let (short_tree, _, short_prev, short_next, short_old) =
      setup_tree_repoint_fixture(chunks, files, 4);
    let swap = files.hold_block_of("swap").unwrap();
    files.blocks_mut().hold(short_old);
    assert_eq!(
      apply_repoint(
        chunks,
        files.blocks_mut(),
        Repoint(RepointKind::TreeStep {
          tree: short_tree,
          prev_version: short_prev,
          new_version: short_next,
          swap_anchor: Some((swap, 16)),
          old_block: short_old,
          seq: 1,
          parts: vec![Part::Kept { from: 0, len: 16 }],
        }),
      ),
      Err(RepointRefused::FillVersion)
    );
  }

  /// AGENTS.md §2 item 9 (no swallowed publish errors). Do: invoke `apply_repoint` with each
  /// failure mode of `RepointKind::TreeStep` and `RepointKind::Layer` (missing layer anchor,
  /// stale tree handle, stale version handle, unordered `BytePlaces::change`, missing old block,
  /// and `PieceTrees::rebuild` out-of-range failure). Expect: each returns its typed
  /// `RepointRefused` variant, pre-places refusals leave the anchor chunk intact, and no temporary
  /// block hold leaks.
  #[test]
  fn apply_repoint_returns_typed_refusals_and_never_swallows_failures() {
    let mut chunks = Chunks::default();
    let mut files = Files::default();
    files.insert("swap", b"XXXXXXXXXXXXXXXX".to_vec());
    let fixture = setup_tree_repoint_fixture(&mut chunks, &mut files, 16);
    assert_repoint_precheck_refusals(&mut chunks, &mut files, fixture);
    assert_repoint_places_and_fill_refusals(&mut chunks, &mut files, fixture);
  }
}
