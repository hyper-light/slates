//! A green's current state as persistent maps (§4.16 "A green made at another green's version"; §4.17.1 shared piece
//! 1's second half; A-534): each dimension of the state (files, IPC nodes, directories, modes, symbolic links, hard
//! links, extended attributes, and the reverse map of hard links) is a persistent radix tree ([`crate::ptrie`]) keyed by
//! the path's bytes, whose nodes live in an arena of their own. A green made at another green's version forks every
//! root (one count each) and shares every node until one of the two changes a key, which copies only that key's path
//! (path copying, Driscoll, Sarnak, Sleator and Tarjan, "Making data structures persistent", JCSS 1989, tier A).
//!
//! **Why a radix tree.** A green's maps were ordered maps keyed by the path string, so making a green at another's
//! version copied them: O(the tree) for every branch, which is what §4.17.1 item 4 forbids (a branch of the kernel tree,
//! 97,229 files, would copy each one's name and bytes). A persistent balanced tree keyed by the whole path would make the
//! copy O(1) too, but Subversion's copy (§4.17.4, g292) re-roots a whole subtree under another path, and a tree keyed by
//! whole paths must re-key every entry for it, O(the subtree). A radix tree's keys are its edges: a prefix is one node,
//! so a subtree grafts under another prefix in O(its depth) ([`crate::ptrie::Ptrie::graft`]). Its byte order is the
//! string order, so every walk yields keys in the order the ordered maps did, which every encoding relies on.
//!
//! **What a key costs to read.** A walk assembles each key from its edges, so readers yield owned strings, never a
//! borrow of a stored key: a stored whole key would be wrong after a graft.
//!
//! **Files hold blocks.** A file's bytes are a block of [`Blocks`], counted by the map nodes naming it, so copying a node
//! on a path costs a count, never the file's bytes; a block is freed with its last holder. The other holders are the
//! green's identity table ([`crate::held`], A-716) and its content history ([`crate::history`], A-728), whose latest
//! value of a file is the file's block, so a changed file's bytes are held once.
//! A block made of the whole of a content-plane object (one named run, A-760) keeps that object's identity
//! ([`Blocks::name`]), and a block made any other way has none, so the green can later hold such a file by its name in
//! place of its bytes (A-760 (b)).
//!
//! **Attributes keep their order.** An attribute's key is its path with every NUL escaped ([`NUL_ESCAPED`]), then
//! [`PATH_END`], then its name: escaping keeps byte order, and the path's end sorts before any continuation of it, so a
//! walk yields `(path, name)` in the order of the ordered map of pairs it replaces, and one path's attributes are one
//! prefix.
//!
//! **Arenas are lent.** A green that stands alone owns its arenas. The greens of a [`crate::engine::Lineage`] share the
//! lineage's: the lineage lends them to a green for the length of one call ([`Arenas`]), so there is one owner of every
//! node and no shared-ownership pointer (CLAUDE.md R2).
//!
//! **A tree is copied by reference (A-542, Copy's maps).** A path's tree is its own key and the keys that start with it
//! and `/`. [`Dim::hold_tree`] holds the source's keys beneath it as one subtree, [`Dim::graft_tree`] grafts them
//! beneath the destination ([`crate::ptrie::Ptrie::graft`]) and sets the destination's own key to the source's value
//! (the engine holds every source of a commit before it grafts any, A-626): two descents, two counts and the copies of
//! the nodes on the destination's path, O(the paths' lengths) whatever the tree holds, and no walk
//! ([`crate::ptrie::Nodes::visited`] does not move). A file's copy is one more holder of its block, never its bytes.
//! An attribute's tree is two prefixes, the path's own attributes and its descendants' ([`Xattrs::hold_tree`],
//! [`Xattrs::graft_tree`]). The destination must be absent with nothing beneath it, as Subversion's copy needs
//! (§4.17.4 item 3.2), and the subtree is held before anything is grafted, so a copy into the source's own subtree sees
//! the source as it was. The root's tree is every key (A-586: a stock client copies `^/` into a child of itself): the
//! whole map is held and grafted beneath the destination, and the root's own key, which came with it, is moved to the
//! destination's own key (for attributes, its own prefix is cut away from beneath the destination,
//! [`crate::ptrie::Ptrie::cut`]). The root is never a destination: it is always present. A tree is taken away again by
//! [`Dim::cut_tree`], a copy's inverse, which a green made at a version before a copy runs.

use std::collections::BTreeSet;

use crate::ptrie::{Holders, Nodes, Plain, Ptrie, Releasing};
use crate::reaped::{Reapable, Reaped};
use crate::special::SpecialNode;

mod copy;

pub(crate) use copy::{Held, HeldAttributes};

/// A path's key bytes as the string they were made from. Keys enter only as strings and a walk reassembles one whole,
/// so the lossy arm never runs; it keeps the conversion total, as the no-panic rule asks.
fn text(key: Vec<u8>) -> String {
  String::from_utf8(key)
    .unwrap_or_else(|refused| String::from_utf8_lossy(refused.as_bytes()).into_owned())
}

/// One dimension's map: its root, and the arena its nodes live in (module docs, "Arenas are lent").
#[derive(Debug)]
pub(crate) struct Dim<V> {
  root: Ptrie<V>,
  nodes: Nodes<V>,
}

// By hand: a derived `Default` would ask it of the values, which an empty map holds none of.
impl<V> Default for Dim<V> {
  fn default() -> Self {
    Dim {
      root: Ptrie::default(),
      nodes: Nodes::default(),
    }
  }
}

impl<V: Clone> Dim<V> {
  /// The value under `key`.
  pub(crate) fn get(&self, key: impl AsRef<[u8]>) -> Option<&V> {
    self.root.get(&self.nodes, key.as_ref())
  }

  /// Whether the map holds `key`.
  pub(crate) fn contains_key(&self, key: impl AsRef<[u8]>) -> bool {
    self.root.contains_key(&self.nodes, key.as_ref())
  }

  /// Whether `key` exists and every node on its path from the root has `holders == 1` (unshared with any fork/graft).
  pub(crate) fn is_unique_path(&self, key: impl AsRef<[u8]>) -> bool {
    self.root.is_unique_path(&self.nodes, key.as_ref())
  }

  /// Sets `key` to `value`; the value it replaced.
  pub(crate) fn insert(&mut self, key: impl AsRef<[u8]>, value: V) -> Option<V> {
    self
      .root
      .insert(&mut self.nodes, key.as_ref(), value, &mut Plain)
  }

  /// Takes `key` out; its value.
  pub(crate) fn remove(&mut self, key: impl AsRef<[u8]>) -> Option<V> {
    self.root.remove(&mut self.nodes, key.as_ref(), &mut Plain)
  }

  /// The value under `key`, to change in place: the nodes on its path made this map's own first, so no other map that
  /// shares them sees the change ([`crate::ptrie::Ptrie::get_mut`]), the values of the nodes it copies told `holders`
  /// they gained a holder: a map whose values name a resource outside the arena, forked (A-752 part 3c U8, the
  /// content history's chunks).
  pub(crate) fn get_mut_held(
    &mut self,
    key: impl AsRef<[u8]>,
    holders: &mut impl crate::ptrie::Holders<V>,
  ) -> Option<&mut V> {
    self.root.get_mut(&mut self.nodes, key.as_ref(), holders)
  }

  /// [`Dim::insert`], its copied nodes' values told `holders` ([`Dim::get_mut_held`]).
  pub(crate) fn insert_held(
    &mut self,
    key: impl AsRef<[u8]>,
    value: V,
    holders: &mut impl crate::ptrie::Holders<V>,
  ) -> Option<V> {
    self
      .root
      .insert(&mut self.nodes, key.as_ref(), value, holders)
  }

  /// [`Dim::remove`], its copied nodes' values told `holders` ([`Dim::get_mut_held`]).
  pub(crate) fn remove_held(
    &mut self,
    key: impl AsRef<[u8]>,
    holders: &mut impl crate::ptrie::Holders<V>,
  ) -> Option<V> {
    self.root.remove(&mut self.nodes, key.as_ref(), holders)
  }

  /// [`Dim::release_fork`], each value whose last node is freed told `holders` ([`Dim::get_mut_held`]).
  pub(crate) fn release_fork_held(
    &mut self,
    mut fork: Dim<V>,
    holders: &mut impl crate::ptrie::Holders<V>,
  ) {
    fork.root.release(&mut self.nodes, holders);
  }

  /// Every key and value, in key order.
  pub(crate) fn iter(&self) -> impl Iterator<Item = (String, &V)> + '_ {
    self
      .root
      .iter(&self.nodes)
      .map(|(key, value)| (text(key), value))
  }

  /// Every key, in order.
  pub(crate) fn keys(&self) -> impl Iterator<Item = String> + '_ {
    self.iter().map(|(key, _)| key)
  }

  /// Every value, in key order.
  pub(crate) fn values(&self) -> impl Iterator<Item = &V> + '_ {
    self.root.iter(&self.nodes).map(|(_, value)| value)
  }

  /// The keys that start with `prefix`, counted with no walk: one descent.
  pub(crate) fn prefix_len(&self, prefix: &str) -> usize {
    self.root.prefix_len(&self.nodes, prefix.as_bytes())
  }

  /// [`Dim::prefix`] as a cursor that borrows nothing between its keys: one descent now, a key a
  /// [`Dim::cursor_next`].
  pub(crate) fn prefix_cursor(&self, prefix: &str) -> crate::ptrie::Cursor {
    self.root.prefix_cursor(&self.nodes, prefix.as_bytes())
  }

  /// `cursor`'s next key and value in this map: none once its walk has ended.
  pub(crate) fn cursor_next(&self, cursor: &mut crate::ptrie::Cursor) -> Option<(String, &V)> {
    cursor
      .next(&self.nodes)
      .map(|(key, value)| (text(key), value))
  }

  /// The keys that start with `prefix` and their values, in key order: one descent, then the keys it answers.
  pub(crate) fn prefix(&self, prefix: &str) -> impl Iterator<Item = (String, &V)> + '_ {
    self
      .root
      .prefix(&self.nodes, prefix.as_bytes())
      .map(|(key, value)| (text(key), value))
  }

  /// The values the map holds, without a walk.
  pub(crate) fn len(&self) -> usize {
    self.root.len(&self.nodes)
  }

  /// A map holding exactly this one's values, sharing every node: its root counted once more here, its arena left
  /// here (module docs, "Arenas are lent").
  pub(crate) fn fork(&mut self) -> Dim<V> {
    Dim {
      root: self.root.fork(&mut self.nodes),
      nodes: Nodes::default(),
    }
  }

  /// Exchanges this map's arena with `nodes`.
  pub(crate) fn swap_arena(&mut self, nodes: &mut Nodes<V>) {
    std::mem::swap(&mut self.nodes, nodes);
  }

  /// Exchanges this map's arena with `other`'s.
  pub(crate) fn lend(&mut self, other: &mut Dim<V>) {
    std::mem::swap(&mut self.nodes, &mut other.nodes);
  }

  /// This map's hold on its nodes, to give back a node a step in its arena ([`Arenas::release_step`]); the map is
  /// empty after, and no node is freed until the steps run.
  pub(crate) fn releasing(&mut self) -> Releasing {
    self.root.releasing()
  }

  /// Exchanges this map with `fork`, a fork of it holding no arena, the arena staying in this field (A-752 part 3c
  /// U6): the fork's root here, with the arena, and this one's in `fork`. Twice is none.
  pub(crate) fn swap_with_fork(&mut self, fork: &mut Dim<V>) {
    std::mem::swap(self, fork);
    self.lend(fork);
  }

  /// Gives `fork`'s hold on its nodes back in this map's arena, `fork` holding none: what a stage's copies of nodes
  /// cost, freed; the nodes this map shares with it stay (A-752 part 3c U6).
  pub(crate) fn release_fork(&mut self, mut fork: Dim<V>) {
    fork.root.release(&mut self.nodes, &mut Plain);
  }

  /// The nodes this map's arena holds live: what a test holds a stage's release to (A-752 part 3c U6).
  #[cfg(test)]
  pub(crate) fn live_nodes(&self) -> usize {
    self.nodes.live()
  }

  /// The nodes walks of this map's arena visited, while it holds its arena ([`Nodes::visited`]).
  pub(crate) fn visited(&self) -> u64 {
    self.nodes.visited()
  }
}

/// A file's bytes: its place in [`Blocks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Block(usize);

/// One block: its bytes, its length, its holders, the content-plane object its bytes are whole, if it was made so (A-760
/// (b), [`Blocks::name`]), and the plain BLAKE3 of its bytes ([`Blocks::digest`], A-873): what the green's identity
/// entry for a file holds in place of its bytes. A named block holds no bytes (A-760 (b) 4d): its object holds them in
/// the owner's content plane, held there for as long as the block stands ([`NameHold`]); its bytes are lent to it only
/// for a judge that reads them ([`Blocks::lend`]), and let go after ([`Blocks::let_named_bytes_go`]). The digest is
/// computed lazily on first [`Blocks::digest`] read (avoiding O(file_size) BLAKE3 on every edit when identity is not
/// read) and cleared whenever a block's bytes are mutated in place or appended.
#[derive(Debug)]
struct Slot {
  bytes: Option<Vec<u8>>,
  len: u64,
  holders: u64,
  name: Option<crate::named::Identity>,
  digest: std::cell::Cell<Option<[u8; 32]>>,
}

/// A hold the green's blocks take or give back on a content-plane object (A-760 (b) 4d): one for each block named for
/// it that holds no bytes, taken when the block is made and given back when it is freed, drained by the owner
/// ([`Blocks::take_holds`]), which holds the object in its plane for as long as a block names it. Recorded only once
/// the owner tracks the blocks ([`Blocks::track`]): a replica's or a scratch engine's record none. The owner gives a
/// tracked engine's holds back before it drops it ([`Blocks::give_back`]); blocks dropped tracked with a hold still
/// live are a bug, counted ([`dropped_with_holds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameHold {
  /// A block named for the object was made.
  Take(crate::named::Identity),
  /// A block named for the object was freed.
  Give(crate::named::Identity),
}

/// What a file taken out of [`Files`] held: its bytes, or the object it was held by alone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
  /// Its bytes.
  Bytes(Vec<u8>),
  /// The object it was held by.
  Named(crate::named::Identity),
}

/// The bytes of current files, each block with the count of the map nodes naming it (module docs, "Files hold
/// blocks").
#[derive(Debug, Default)]
pub(crate) struct Blocks {
  /// Each block's slot; `None` once freed.
  slots: Vec<Option<Slot>>,
  /// Freed slots, reused before the arena grows.
  free: Vec<usize>,
  /// The holds made and freed blocks named for an object took and gave back since the owner last drained them.
  holds: Vec<NameHold>,
  /// The live blocks named for each object, so a lend finds them with no walk.
  named: std::collections::BTreeMap<crate::named::Identity, Vec<usize>>,
  /// The named blocks lent their bytes since the last [`Blocks::let_named_bytes_go`].
  lent: Vec<usize>,
  /// Whether the owner tracks the blocks' holds ([`Blocks::track`]).
  track: bool,
}

/// Tracked blocks dropped with a hold still live (taken and not given back, or owed to the owner): the bug signal of a
/// leaked hold, zero in every correct use.
static DROPPED_WITH_HOLDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many tracked blocks were dropped with a hold still live, in this process ([`Blocks::give_back`]).
pub(crate) fn dropped_with_holds() -> u64 {
  DROPPED_WITH_HOLDS.load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Blocks {
  fn drop(&mut self) {
    if self.track && !(self.holds.is_empty() && self.named.is_empty()) {
      DROPPED_WITH_HOLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
  }
}

impl Blocks {
  /// A new block holding `bytes`, with one holder; its BLAKE3 digest is deferred until [`Blocks::digest`] is asked.
  fn add(&mut self, bytes: Vec<u8>) -> Block {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self.place(Slot {
      bytes: Some(bytes),
      len,
      holders: 1,
      name: None,
      digest: std::cell::Cell::new(None),
    })
  }

  /// A new block holding the object `name` by name alone (A-760 (b) 4d), with one holder; its hold taken
  /// ([`NameHold::Take`]). Its digest is the object's identity, the plain BLAKE3 of its bytes (A-873).
  fn add_named(&mut self, name: crate::named::Identity) -> Block {
    if self.track {
      self.holds.push(NameHold::Take(name));
    }
    let block = self.place(Slot {
      bytes: None,
      len: name.len,
      holders: 1,
      name: Some(name),
      digest: std::cell::Cell::new(Some(name.hash)),
    });
    self.named.entry(name).or_default().push(block.0);
    block
  }

  /// `slot` placed in a free slot, or one more.
  fn place(&mut self, slot: Slot) -> Block {
    if let Some(at) = self.free.pop()
      && let Some(place) = self.slots.get_mut(at)
    {
      *place = Some(slot);
      return Block(at);
    }
    self.slots.push(Some(slot));
    Block(self.slots.len().saturating_sub(1))
  }

  /// A block's bytes, where it holds them: none for a block held by its object's name alone (A-760 (b) 4d) and for one
  /// that is gone (never, while a node names it). A named block's unlent read is noted for the verdict reading it
  /// (`crate::unlent`), which is then refused rather than computed over the missing bytes.
  pub(crate) fn bytes(&self, block: Block) -> Option<&[u8]> {
    let slot = self.slots.get(block.0).and_then(Option::as_ref)?;
    if slot.bytes.is_none()
      && let Some(name) = slot.name
    {
      crate::unlent::note(name);
    }
    slot.bytes.as_deref()
  }

  /// A block's content: its bytes, or the object it is held by alone (A-760 (b) 4d). None for a block that is gone.
  pub(crate) fn content(&self, block: Block) -> Option<crate::engine::Content<'_>> {
    let slot = self.slots.get(block.0).and_then(Option::as_ref)?;
    match (&slot.bytes, slot.name) {
      (Some(bytes), _) => Some(crate::engine::Content::Bytes(bytes)),
      (None, Some(name)) => Some(crate::engine::Content::Named(name)),
      (None, None) => None,
    }
  }

  /// A block's length, whether it holds its bytes or its object's name. None for a block that is gone.
  pub(crate) fn len(&self, block: Block) -> Option<u64> {
    self
      .slots
      .get(block.0)
      .and_then(Option::as_ref)
      .map(|slot| slot.len)
  }

  /// The content-plane object `block`'s bytes are the whole of, when it was made of one ([`Files::insert_named`]).
  /// None for any other block.
  pub(crate) fn name(&self, block: Block) -> Option<crate::named::Identity> {
    self
      .slots
      .get(block.0)
      .and_then(Option::as_ref)
      .and_then(|slot| slot.name)
  }

  /// Lends every live block named for `name` the object's `bytes` for the verdict that reads them (A-760 (b) 4d; main
  /// 01a20182's ruling: a base is read through the owner's plane, as runs are), until [`Blocks::let_named_bytes_go`].
  /// How many blocks took them: none for bytes of another length or digest than the name's, or a name no block holds.
  pub(crate) fn lend(&mut self, name: crate::named::Identity, bytes: Vec<u8>) -> usize {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if len != name.len || *blake3::hash(&bytes).as_bytes() != name.hash {
      return 0;
    }
    let Some(places) = self.named.get(&name) else {
      return 0;
    };
    let mut bytes = Some(bytes);
    let mut lent = 0usize;
    for (at, place) in places.iter().enumerate() {
      let Some(Some(slot)) = self.slots.get_mut(*place) else {
        continue;
      };
      if slot.bytes.is_some() {
        continue;
      }
      // The last block takes the buffer itself; any other a copy (two files of one text: rare).
      slot.bytes = if at.saturating_add(1) == places.len() {
        bytes.take()
      } else {
        bytes.clone()
      };
      self.lent.push(*place);
      lent = lent.saturating_add(1);
    }
    lent
  }

  /// Lets go every lent named block's bytes ([`Blocks::lend`]): what the owner does once the verdict that read them is
  /// committed, so a named block holds no bytes between steps. O(the blocks lent).
  pub(crate) fn let_named_bytes_go(&mut self) {
    for place in std::mem::take(&mut self.lent) {
      if let Some(Some(slot)) = self.slots.get_mut(place)
        && slot.name.is_some()
      {
        slot.bytes = None;
      }
    }
  }

  /// The holds taken and given back since the last drain ([`NameHold`]), handed over: none while untracked.
  pub(crate) fn take_holds(&mut self) -> Vec<NameHold> {
    std::mem::take(&mut self.holds)
  }

  /// Every hold the blocks still take given back, with those owed, and their tracking ended: what the owner applies
  /// before it lets the engine go, so the store holds nothing for it. Untracked blocks owe none.
  pub(crate) fn give_back(&mut self) -> Vec<NameHold> {
    if !self.track {
      return Vec::new();
    }
    let mut given = std::mem::take(&mut self.holds);
    for (name, places) in &self.named {
      given.extend(places.iter().map(|_| NameHold::Give(*name)));
    }
    self.track = false;
    given
  }

  /// The blocks' holds tracked from now on ([`NameHold`]), and those owed: a hold taken for every live named block when
  /// tracking begins, so the owner's store holds each object once a block, else what changed since the last drain.
  pub(crate) fn track(&mut self) -> Vec<NameHold> {
    if self.track {
      return self.take_holds();
    }
    self.track = true;
    self
      .named
      .iter()
      .flat_map(|(name, places)| places.iter().map(|_| NameHold::Take(*name)))
      .collect()
  }

  /// A block's length and the plain BLAKE3 of its bytes (A-873): cached on first read, a named block's its object's
  /// identity, or its bytes hashed now and memoized for a newly added, appended, or in-place-patched block.
  /// None for a block that is gone.
  pub(crate) fn digest(&self, block: Block) -> Option<(u64, [u8; 32])> {
    let slot = self.slots.get(block.0).and_then(Option::as_ref)?;
    let digest = match (slot.digest.get(), &slot.bytes) {
      (Some(digest), _) => digest,
      (None, Some(bytes)) => {
        let computed = *blake3::hash(bytes).as_bytes();
        slot.digest.set(Some(computed));
        computed
      }
      (None, None) => return None,
    };
    Some((slot.len, digest))
  }

  /// Mutable slice of an unnamed block's bytes for an in-place length-preserving overwrite once the caller has
  /// verified unique ownership (both map path uniqueness and block holder count) and archived overwritten ranges
  /// into the history layer. Clears the deferred digest so any subsequent `digest()` hashes the updated bytes.
  pub(crate) fn bytes_mut_unique(&mut self, block: Block) -> Option<&mut [u8]> {
    let slot = self.slots.get_mut(block.0).and_then(Option::as_mut)?;
    if slot.name.is_some() {
      return None;
    }
    slot.digest.set(None);
    slot.bytes.as_deref_mut()
  }

  /// The bytes the blocks named for a content-plane object hold (A-760 (b) 4d): none between steps, since such a block
  /// holds its object by name alone. The non-vacuity counter of the bytes held once.
  pub(crate) fn named_bytes_held(&self) -> u64 {
    self
      .slots
      .iter()
      .flatten()
      .filter(|slot| slot.name.is_some())
      .fold(0u64, |total, slot| {
        let held = slot.bytes.as_ref().map_or(0, Vec::len);
        total.saturating_add(u64::try_from(held).unwrap_or(u64::MAX))
      })
  }

  /// How many live blocks are named for an object (A-760 (b) 4d), each one hold of it.
  pub(crate) fn named_blocks(&self) -> usize {
    self.named.values().map(Vec::len).sum()
  }

  /// One more holder of `block`.
  pub(crate) fn hold(&mut self, block: Block) {
    if let Some(Some(slot)) = self.slots.get_mut(block.0) {
      slot.holders = slot.holders.saturating_add(1);
    }
  }

  /// How many hold `block`: map nodes, the identity table and the content history (zero for a block that is gone).
  pub(crate) fn holders(&self, block: Block) -> u64 {
    match self.slots.get(block.0) {
      Some(Some(slot)) => slot.holders,
      _ => 0,
    }
  }

  /// Appends `bytes` to `block`'s bytes: a staged text's next piece (A-716, [`crate::held::Staged`]), whose block no
  /// other holder shares while it is staged and which holds its bytes. A staged block is named by nothing, and its bytes
  /// change, so it keeps no name.
  pub(crate) fn append(&mut self, block: Block, bytes: &[u8]) {
    if let Some(Some(slot)) = self.slots.get_mut(block.0)
      && let Some(held) = slot.bytes.as_mut()
    {
      held.extend_from_slice(bytes);
      slot.len = u64::try_from(held.len()).unwrap_or(u64::MAX);
      slot.name = None;
      slot.digest.set(None);
    }
  }

  /// One holder of `block` fewer; the block is freed with its last, a named one's hold given back.
  pub(crate) fn release(&mut self, block: Block) {
    let _ = self.released(block);
  }

  /// [`Blocks::release`], the bytes a freed block held moved into `reaped`, to be dropped elsewhere ([`crate::reaped`]).
  pub(crate) fn release_reaping(&mut self, block: Block, reaped: &mut Reaped) {
    if let Some(bytes) = self.released(block) {
      reaped.bytes(bytes);
    }
  }

  /// One holder of `block` fewer, its bytes never copied: with its last the block is freed ([`Blocks::last_gone`]), and
  /// the bytes it held are given back. None while another holder remains, or for a block that is gone.
  fn released(&mut self, block: Block) -> Option<Vec<u8>> {
    let slot = self.slots.get_mut(block.0)?.as_mut()?;
    if slot.holders > 1 {
      slot.holders = slot.holders.saturating_sub(1);
      return None;
    }
    self.last_gone(block.0)?.0
  }

  /// One holder of `block` fewer, and what it held: its bytes moved out with the last holder (copied while another
  /// remains), or the object it was held by alone. None for a block that is gone.
  fn take(&mut self, block: Block) -> Option<Taken> {
    let slot = self.slots.get_mut(block.0)?.as_mut()?;
    if slot.holders > 1 {
      slot.holders = slot.holders.saturating_sub(1);
      return Some(match (&slot.bytes, slot.name) {
        (Some(bytes), None) => Taken::Bytes(bytes.clone()),
        (_, Some(name)) => Taken::Named(name),
        (None, None) => Taken::Bytes(Vec::new()),
      });
    }
    Some(match self.last_gone(block.0)? {
      (_, Some(name)) => Taken::Named(name),
      (Some(bytes), None) => Taken::Bytes(bytes),
      (None, None) => Taken::Bytes(Vec::new()),
    })
  }

  /// The block at `index` freed with its last holder: its slot reused next, and a named one's hold given back (tracked
  /// when the owner tracks them) and its place among its object's let go. What its slot held: its bytes and its object.
  fn last_gone(
    &mut self,
    index: usize,
  ) -> Option<(Option<Vec<u8>>, Option<crate::named::Identity>)> {
    let slot = self.slots.get_mut(index)?.take()?;
    self.free.push(index);
    if let Some(name) = slot.name {
      if self.track {
        self.holds.push(NameHold::Give(name));
      }
      if let Some(places) = self.named.get_mut(&name) {
        places.retain(|place| *place != index);
        if places.is_empty() {
          self.named.remove(&name);
        }
      }
    }
    Some((slot.bytes, slot.name))
  }

  /// The blocks alive.
  #[cfg(test)]
  pub(crate) fn live(&self) -> usize {
    self.slots.len().saturating_sub(self.free.len())
  }
}

impl Holders<Block> for Blocks {
  fn copied(&mut self, value: &Block) {
    self.hold(*value);
  }

  fn freed(&mut self, value: Block) {
    self.release(value);
  }
}

/// The holders of a released map's values that name nothing outside the arena ([`Arenas::release_step`]): each value's
/// heap moved into the [`Reaped`], never dropped on the shard (A-920); a freed node's label and child list go back to
/// the arena's stores (A-920 unit 0).
struct ReapValues<'a>(&'a mut Reaped);

impl<V: Reapable> Holders<V> for ReapValues<'_> {
  fn copied(&mut self, _value: &V) {}

  fn freed(&mut self, value: V) {
    value.reap(self.0);
  }
}

/// The files' blocks as the holders of a released files map ([`Arenas::release_step`]): a freed node's block let go as
/// [`Blocks`] lets it go, the bytes a freed block held moved into the [`Reaped`] (A-920); a freed node's label and child list
/// go back to the arena's stores (A-920 unit 0).
struct ReapBlocks<'a> {
  blocks: &'a mut Blocks,
  reaped: &'a mut Reaped,
}

impl Holders<Block> for ReapBlocks<'_> {
  fn copied(&mut self, value: &Block) {
    self.blocks.hold(*value);
  }

  fn freed(&mut self, value: Block) {
    self.blocks.release_reaping(value, self.reaped);
  }
}

/// The current files: a map from path to block, and the blocks (module docs).
#[derive(Debug, Default)]
pub(crate) struct Files {
  map: Dim<Block>,
  blocks: Blocks,
}

impl Files {
  /// A file's content: its bytes, or the object it is held by alone (A-760 (b) 4d).
  pub(crate) fn get(&self, path: impl AsRef<[u8]>) -> Option<crate::engine::Content<'_>> {
    self
      .map
      .get(path)
      .and_then(|block| self.blocks.content(*block))
  }

  /// A file's length, whether its block holds its bytes or its object's name.
  pub(crate) fn len_of(&self, path: impl AsRef<[u8]>) -> Option<u64> {
    self.map.get(path).and_then(|block| self.blocks.len(*block))
  }

  /// Whether `path` is a file.
  pub(crate) fn contains_key(&self, path: impl AsRef<[u8]>) -> bool {
    self.map.contains_key(path)
  }

  /// Whether `path` exists in this map with no shared ancestor node in any fork or grafted subtree.
  pub(crate) fn is_unique_path(&self, path: impl AsRef<[u8]>) -> bool {
    self.map.is_unique_path(path)
  }

  /// Sets `path`'s bytes; the bytes it replaced are let go.
  pub(crate) fn insert(&mut self, path: impl AsRef<[u8]>, bytes: Vec<u8>) {
    let block = self.blocks.add(bytes);
    self.set_block(path, block);
  }

  /// Sets `path` to the whole of the content-plane object `name`, held by its name alone (A-760 (b) 4d: a file made
  /// whole of one named run, or restored named); the content it replaced is let go.
  pub(crate) fn insert_named(&mut self, path: impl AsRef<[u8]>, name: crate::named::Identity) {
    let block = self.blocks.add_named(name);
    self.set_block(path, block);
  }

  /// Sets `path` to `block`, its one holder; the block it replaced is let go.
  fn set_block(&mut self, path: impl AsRef<[u8]>, block: Block) {
    let replaced =
      self
        .map
        .root
        .insert(&mut self.map.nodes, path.as_ref(), block, &mut self.blocks);
    if let Some(replaced) = replaced {
      self.blocks.release(replaced);
    }
  }

  /// Takes `path` out; what it held ([`Taken`]).
  pub(crate) fn remove(&mut self, path: impl AsRef<[u8]>) -> Option<Taken> {
    let removed = self
      .map
      .root
      .remove(&mut self.map.nodes, path.as_ref(), &mut self.blocks)?;
    self.blocks.take(removed)
  }

  /// Every file and its content, in path order.
  pub(crate) fn iter(&self) -> impl Iterator<Item = (String, crate::engine::Content<'_>)> + '_ {
    self
      .map
      .iter()
      .filter_map(|(path, block)| Some((path, self.blocks.content(*block)?)))
  }

  /// Every file's path, in order.
  pub(crate) fn keys(&self) -> impl Iterator<Item = String> + '_ {
    self.map.keys()
  }

  /// The paths that start with `prefix`, in order: one descent, then the paths it answers.
  pub(crate) fn keys_with_prefix(&self, prefix: &str) -> impl Iterator<Item = String> + '_ {
    self.map.prefix(prefix).map(|(path, _)| path)
  }

  /// Every file's content, in path order.
  pub(crate) fn values(&self) -> impl Iterator<Item = crate::engine::Content<'_>> + '_ {
    self
      .map
      .values()
      .filter_map(|block| self.blocks.content(*block))
  }

  /// The files under `prefix`, counted with no walk: one descent.
  pub(crate) fn prefix_len(&self, prefix: &str) -> usize {
    self.map.prefix_len(prefix)
  }

  /// [`Files::prefix`] as a cursor that borrows nothing between its files ([`Files::cursor_next`]).
  pub(crate) fn prefix_cursor(&self, prefix: &str) -> crate::ptrie::Cursor {
    self.map.prefix_cursor(prefix)
  }

  /// `cursor`'s next file and its content, as [`Files::prefix`] answers them: none once its walk has ended.
  pub(crate) fn cursor_next(
    &self,
    cursor: &mut crate::ptrie::Cursor,
  ) -> Option<(String, crate::engine::Content<'_>)> {
    loop {
      let (path, block) = self.map.cursor_next(cursor)?;
      if let Some(content) = self.blocks.content(*block) {
        return Some((path, content));
      }
    }
  }

  /// The files under `prefix` and their content, in path order.
  pub(crate) fn prefix(
    &self,
    prefix: &str,
  ) -> impl Iterator<Item = (String, crate::engine::Content<'_>)> + '_ {
    self
      .map
      .prefix(prefix)
      .filter_map(|(path, block)| Some((path, self.blocks.content(*block)?)))
  }

  /// [`Blocks::lend`].
  pub(crate) fn lend_named(&mut self, name: crate::named::Identity, bytes: Vec<u8>) -> usize {
    self.blocks.lend(name, bytes)
  }

  /// [`Blocks::let_named_bytes_go`].
  pub(crate) fn let_named_bytes_go(&mut self) {
    self.blocks.let_named_bytes_go();
  }

  /// [`Blocks::take_holds`].
  pub(crate) fn take_holds(&mut self) -> Vec<NameHold> {
    self.blocks.take_holds()
  }

  /// `path`'s file's length and the plain BLAKE3 of its bytes ([`Blocks::digest`]): what its identity entry holds.
  pub(crate) fn digest_of(&self, path: impl AsRef<[u8]>) -> Option<(u64, [u8; 32])> {
    self
      .map
      .get(path)
      .and_then(|block| self.blocks.digest(*block))
  }

  /// The content-plane object `path`'s file is the whole of, when its block was made of one ([`Blocks::name`]).
  pub(crate) fn name_of(&self, path: impl AsRef<[u8]>) -> Option<crate::named::Identity> {
    self
      .map
      .get(path)
      .and_then(|block| self.blocks.name(*block))
  }

  /// The block `path`'s file holds, with no holder added: what a reader that holds it later names (A-728).
  pub(crate) fn block_of(&self, path: impl AsRef<[u8]>) -> Option<Block> {
    self.map.get(path).copied()
  }

  /// The block `path`'s file holds, given one more holder: what a held text shares with the file (A-716, the green's
  /// identity table), so holding a file's text copies no byte. None for no file at `path`.
  pub(crate) fn hold_block_of(&mut self, path: impl AsRef<[u8]>) -> Option<Block> {
    let block = *self.map.get(path)?;
    self.blocks.hold(block);
    Some(block)
  }

  /// A new block holding `bytes`, with one holder and named by no path (A-716: a text held before any file names it).
  pub(crate) fn add_unnamed_block(&mut self, bytes: Vec<u8>) -> Block {
    self.blocks.add(bytes)
  }

  /// Appends `bytes` to a staged text's block (A-716, [`crate::held::Staged`]).
  pub(crate) fn append_to_block(&mut self, block: Block, bytes: &[u8]) {
    self.blocks.append(block, bytes);
  }

  /// A held block's content: its bytes, or the object it is held by alone; none for a block that is gone (never, while
  /// the table holds it).
  pub(crate) fn block_content(&self, block: Block) -> Option<crate::engine::Content<'_>> {
    self.blocks.content(block)
  }

  /// One holder of a held block fewer; the block is freed with its last.
  pub(crate) fn release_block(&mut self, block: Block) {
    self.blocks.release(block);
  }

  /// The blocks, for a reader of a block a green's content history names (A-728: the history's latest value is the
  /// file's block).
  pub(crate) fn blocks(&self) -> &Blocks {
    &self.blocks
  }

  /// The blocks, for the history to hold or let go of a block it names (A-728).
  pub(crate) fn blocks_mut(&mut self) -> &mut Blocks {
    &mut self.blocks
  }

  /// [`Dim::fork`]: the blocks stay with the arena.
  pub(crate) fn fork(&mut self) -> Files {
    Files {
      map: self.map.fork(),
      blocks: Blocks::default(),
    }
  }

  /// Exchanges this map's arena and blocks with `nodes` and `blocks`.
  pub(crate) fn swap_arena(&mut self, nodes: &mut Nodes<Block>, blocks: &mut Blocks) {
    self.map.swap_arena(nodes);
    std::mem::swap(&mut self.blocks, blocks);
  }

  /// Exchanges this map's arena and blocks with `other`'s.
  pub(crate) fn lend(&mut self, other: &mut Files) {
    self.map.lend(&mut other.map);
    std::mem::swap(&mut self.blocks, &mut other.blocks);
  }

  /// [`Dim::swap_with_fork`]: the arena and the blocks staying in this field (A-752 part 3c U7).
  pub(crate) fn swap_with_fork(&mut self, fork: &mut Files) {
    std::mem::swap(self, fork);
    self.lend(fork);
  }

  /// [`Dim::release_fork`]: the blocks the freed nodes held let go with them, so a block the stage copied a node of is
  /// released once, by the last node holding it (A-752 part 3c U7).
  pub(crate) fn release_fork(&mut self, mut fork: Files) {
    fork.map.root.release(&mut self.map.nodes, &mut self.blocks);
  }

  /// The blocks live and the nodes the map's arena holds live: what a test holds a stage's release to (A-752 part 3c U7).
  #[cfg(test)]
  pub(crate) fn live(&self) -> (usize, usize) {
    (self.blocks.live(), self.map.live_nodes())
  }

  /// [`Dim::releasing`]: the blocks are let go as their nodes are freed.
  pub(crate) fn releasing(&mut self) -> Releasing {
    self.map.releasing()
  }

  /// [`Dim::visited`].
  pub(crate) fn visited(&self) -> u64 {
    self.map.visited()
  }
}

/// Format: the bytes that end a path in an attribute's key (module docs, "Attributes keep their order"): two NULs,
/// which sort before every escaped byte of a longer path.
const PATH_END: [u8; 2] = [0, 0];

/// Format: a NUL inside a path, escaped so it never reads as [`PATH_END`] and still sorts first.
const NUL_ESCAPED: [u8; 2] = [0, 1];

/// `path`'s bytes with every NUL escaped: the start of every attribute key of `path` and of the paths beneath it.
fn escaped(path: &str) -> Vec<u8> {
  let mut key = Vec::with_capacity(path.len().saturating_add(PATH_END.len()));
  for byte in path.bytes() {
    match byte {
      0 => key.extend_from_slice(&NUL_ESCAPED),
      other => key.push(other),
    }
  }
  key
}

/// The key prefix every attribute of `path` shares: its escaped bytes and [`PATH_END`].
fn path_key(path: &str) -> Vec<u8> {
  let mut key = escaped(path);
  key.extend_from_slice(&PATH_END);
  key
}

/// The key of `(path, name)`.
fn attribute_key(path: &str, name: &str) -> Vec<u8> {
  let mut key = path_key(path);
  key.extend_from_slice(name.as_bytes());
  key
}

/// `(path, name)` from an attribute's key; the inverse of [`attribute_key`].
fn split_key(key: &[u8]) -> (String, String) {
  let mut path = Vec::with_capacity(key.len());
  let mut rest = key;
  while let Some((first, after)) = rest.split_first() {
    if *first == 0 {
      match after.split_first() {
        // An escaped NUL of the path.
        Some((1, tail)) => {
          path.push(0);
          rest = tail;
          continue;
        }
        // The path's end: the name follows.
        Some((0, tail)) => return (text(path), text(tail.to_vec())),
        _ => break,
      }
    }
    path.push(*first);
    rest = after;
  }
  (text(path), String::new())
}

/// The extended attributes: a map from `(path, name)` to value, keyed as the module docs say.
#[derive(Debug, Default)]
pub(crate) struct Xattrs {
  map: Dim<Vec<u8>>,
}

impl Xattrs {
  /// `name`'s value on `path`.
  pub(crate) fn get(&self, path: &str, name: &str) -> Option<&Vec<u8>> {
    self.map.get(attribute_key(path, name))
  }

  /// Whether `path` carries `name`.
  pub(crate) fn contains_key(&self, path: &str, name: &str) -> bool {
    self.map.contains_key(attribute_key(path, name))
  }

  /// Sets `name` on `path`; the value it replaced.
  pub(crate) fn insert(&mut self, path: &str, name: &str, value: Vec<u8>) -> Option<Vec<u8>> {
    self.map.insert(attribute_key(path, name), value)
  }

  /// Takes `name` off `path`; its value.
  pub(crate) fn remove(&mut self, path: &str, name: &str) -> Option<Vec<u8>> {
    self.map.remove(attribute_key(path, name))
  }

  /// Every attribute, in `(path, name)` order.
  pub(crate) fn iter(&self) -> impl Iterator<Item = ((String, String), &Vec<u8>)> + '_ {
    self
      .map
      .root
      .iter(&self.map.nodes)
      .map(|(key, value)| (split_key(&key), value))
  }

  /// Every attribute of `path`'s tree, `(path, name)`: its own and its descendants', two descents and the keys they
  /// answer (A-626: what a replace takes away).
  pub(crate) fn iter_tree(&self, path: &str) -> impl Iterator<Item = (String, String)> + '_ {
    let own = self.map.root.prefix(&self.map.nodes, &path_key(path));
    let mut beneath = escaped(path);
    beneath.push(b'/');
    let below = self.map.root.prefix(&self.map.nodes, &beneath);
    own.chain(below).map(|(key, _)| split_key(&key))
  }

  /// `path`'s attributes, names in order, with their values: one descent, then its own keys.
  pub(crate) fn of(&self, path: &str) -> impl Iterator<Item = (String, &Vec<u8>)> + '_ {
    self
      .map
      .root
      .prefix(&self.map.nodes, &path_key(path))
      .map(|(key, value)| (split_key(&key).1, value))
  }

  /// [`Dim::fork`].
  pub(crate) fn fork(&mut self) -> Xattrs {
    Xattrs {
      map: self.map.fork(),
    }
  }

  /// [`Dim::swap_arena`].
  pub(crate) fn swap_arena(&mut self, nodes: &mut Nodes<Vec<u8>>) {
    self.map.swap_arena(nodes);
  }

  /// [`Dim::lend`].
  pub(crate) fn lend(&mut self, other: &mut Xattrs) {
    self.map.lend(&mut other.map);
  }

  /// [`Dim::swap_with_fork`].
  pub(crate) fn swap_with_fork(&mut self, fork: &mut Xattrs) {
    self.map.swap_with_fork(&mut fork.map);
  }

  /// [`Dim::release_fork`].
  pub(crate) fn release_fork(&mut self, fork: Xattrs) {
    self.map.release_fork(fork.map);
  }

  /// [`Dim::live_nodes`].
  #[cfg(test)]
  pub(crate) fn live_nodes(&self) -> usize {
    self.map.live_nodes()
  }

  /// [`Dim::releasing`].
  pub(crate) fn releasing(&mut self) -> Releasing {
    self.map.releasing()
  }

  /// [`Dim::visited`].
  pub(crate) fn visited(&self) -> u64 {
    self.map.visited()
  }
}

/// A green's nine maps' holds being given back a node a step (A-575: a green retired from its lineage), each map's in
/// its own arena ([`Arenas::release_step`]).
#[derive(Debug, Default)]
pub(crate) struct GreenRelease {
  pub(crate) files: Releasing,
  pub(crate) specials: Releasing,
  pub(crate) dirs: Releasing,
  pub(crate) modes: Releasing,
  pub(crate) symlinks: Releasing,
  pub(crate) hardlinks: Releasing,
  pub(crate) xattrs: Releasing,
  pub(crate) links_to: Releasing,
  /// The content history's (A-920 unit 1).
  pub(crate) content_history: Releasing,
}

impl GreenRelease {
  /// Whether every map's hold has been given back.
  pub(crate) fn is_done(&self) -> bool {
    [
      &self.files,
      &self.specials,
      &self.dirs,
      &self.modes,
      &self.symlinks,
      &self.hardlinks,
      &self.xattrs,
      &self.links_to,
      &self.content_history,
    ]
    .iter()
    .all(|releasing| releasing.is_done())
  }
}

/// The arenas a lineage's greens share (module docs, "Arenas are lent"): one per dimension, the files' blocks, and the
/// content history's (A-920 unit 1: its keys and nodes the arena's runs and slots, so a retired member's history frees
/// no key or tree node to the heap; only its entry lists go to the reaper).
#[derive(Debug, Default)]
pub(crate) struct Arenas {
  pub(crate) files: Nodes<Block>,
  pub(crate) blocks: Blocks,
  pub(crate) specials: Nodes<SpecialNode>,
  pub(crate) dirs: Nodes<()>,
  pub(crate) modes: Nodes<u32>,
  pub(crate) symlinks: Nodes<String>,
  pub(crate) hardlinks: Nodes<String>,
  pub(crate) xattrs: Nodes<Vec<u8>>,
  pub(crate) links_to: Nodes<BTreeSet<String>>,
  pub(crate) content_history: Nodes<crate::history::Entries>,
}

impl Arenas {
  /// One node of `release` given back, in the first map whose release is not done (the files' with their blocks): a
  /// node is freed, and its value let go, when no other green's map names it. False once every map's is done.
  ///
  /// What the freed nodes and their values held is moved into `reaped`, never dropped here (A-920: the release's frees
  /// are the reaper's, [`crate::reaped`]).
  pub(crate) fn release_step(&mut self, release: &mut GreenRelease, reaped: &mut Reaped) -> bool {
    let blocks = &mut self.blocks;
    self.files.release_step(
      &mut release.files,
      &mut ReapBlocks {
        blocks,
        reaped: &mut *reaped,
      },
    ) || self
      .specials
      .release_step(&mut release.specials, &mut ReapValues(&mut *reaped))
      || self
        .dirs
        .release_step(&mut release.dirs, &mut ReapValues(&mut *reaped))
      || self
        .modes
        .release_step(&mut release.modes, &mut ReapValues(&mut *reaped))
      || self
        .symlinks
        .release_step(&mut release.symlinks, &mut ReapValues(&mut *reaped))
      || self
        .hardlinks
        .release_step(&mut release.hardlinks, &mut ReapValues(&mut *reaped))
      || self
        .xattrs
        .release_step(&mut release.xattrs, &mut ReapValues(&mut *reaped))
      || self
        .links_to
        .release_step(&mut release.links_to, &mut ReapValues(&mut *reaped))
      || self
        .content_history
        .release_step(&mut release.content_history, &mut ReapValues(reaped))
  }

  /// The nodes walks of every dimension visited: what a branch must leave unmoved (A-534's non-vacuity count).
  pub(crate) fn visited(&self) -> u64 {
    [
      self.files.visited(),
      self.specials.visited(),
      self.dirs.visited(),
      self.modes.visited(),
      self.symlinks.visited(),
      self.hardlinks.visited(),
      self.xattrs.visited(),
      self.links_to.visited(),
      self.content_history.visited(),
    ]
    .into_iter()
    .fold(0u64, u64::saturating_add)
  }

  /// The nodes every dimension copied because another holder named them.
  pub(crate) fn copied(&self) -> u64 {
    [
      self.files.copied(),
      self.specials.copied(),
      self.dirs.copied(),
      self.modes.copied(),
      self.symlinks.copied(),
      self.hardlinks.copied(),
      self.xattrs.copied(),
      self.links_to.copied(),
      self.content_history.copied(),
    ]
    .into_iter()
    .fold(0u64, u64::saturating_add)
  }

  /// The nodes alive in every dimension's arena.
  pub(crate) fn live(&self) -> usize {
    [
      self.files.live(),
      self.specials.live(),
      self.dirs.live(),
      self.modes.live(),
      self.symlinks.live(),
      self.hardlinks.live(),
      self.xattrs.live(),
      self.links_to.live(),
      self.content_history.live(),
    ]
    .into_iter()
    .fold(0usize, usize::saturating_add)
  }

  /// Links that named no node in any arena: zero in every correct use.
  pub(crate) fn missing(&self) -> u64 {
    [
      self.files.missing(),
      self.specials.missing(),
      self.dirs.missing(),
      self.modes.missing(),
      self.symlinks.missing(),
      self.hardlinks.missing(),
      self.xattrs.missing(),
      self.links_to.missing(),
      self.content_history.missing(),
    ]
    .into_iter()
    .fold(0u64, u64::saturating_add)
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use super::*;

  /// A-534. Do: set attributes on paths that are prefixes of one another, hold a NUL or end in high bytes, then walk
  /// them and read each path's own. Expect: the walk yields `(path, name)` in the order of an ordered map of pairs,
  /// every key splits back to its pair, and a path's attributes never include a longer path's.
  #[test]
  fn attribute_keys_keep_the_order_of_pairs_and_split_back() {
    let pairs = [
      ("a", "x"),
      ("a", ""),
      ("a/b", "y"),
      ("a\0b", "z"),
      ("a\0", "w"),
      ("ab", "v"),
      ("", "u"),
      ("a\u{ff}", "t"),
    ];
    let mut xattrs = Xattrs::default();
    let mut model: BTreeMap<(String, String), Vec<u8>> = BTreeMap::new();
    for (index, (path, name)) in pairs.iter().enumerate() {
      let value = vec![u8::try_from(index).unwrap()];
      xattrs.insert(path, name, value.clone());
      model.insert(((*path).to_owned(), (*name).to_owned()), value);
    }
    let walked: Vec<((String, String), Vec<u8>)> = xattrs
      .iter()
      .map(|(key, value)| (key, value.clone()))
      .collect();
    let expected: Vec<((String, String), Vec<u8>)> = model.clone().into_iter().collect();
    assert_eq!(walked, expected);
    for path in ["a", "a\0", "", "ab"] {
      let own: Vec<String> = xattrs.of(path).map(|(name, _)| name).collect();
      let expected: Vec<String> = model
        .keys()
        .filter(|(at, _)| at == path)
        .map(|(_, name)| name.clone())
        .collect();
      assert_eq!(own, expected, "the attributes of {path:?}");
    }
  }

  /// Give `files`' hold back a node a step until nothing is left of it.
  fn release_a_node_a_step(files: &mut Files) {
    let mut releasing = files.releasing();
    while files
      .map
      .nodes
      .release_step(&mut releasing, &mut files.blocks)
    {}
  }

  /// A-534, A-575. Do: put a file, fork the map, change the file in the fork and remove another, then release both
  /// maps a node a step. Expect: each map reads its own bytes, the original's blocks are untouched by the fork's changes
  /// and by the fork's release, and once both are released every node and every block is gone.
  #[test]
  fn a_forked_files_map_shares_blocks_until_changed_and_frees_them_with_the_last_holder() {
    let mut files = Files::default();
    files.insert("a", b"one".to_vec());
    files.insert("b", b"two".to_vec());
    let mut fork = files.fork();
    files.lend(&mut fork);
    fork.insert("a", b"changed".to_vec());
    assert_eq!(fork.remove("b"), Some(Taken::Bytes(b"two".to_vec())));
    fork.lend(&mut files);
    assert_eq!(files.get("a"), Some(crate::engine::Content::Bytes(b"one")));
    assert_eq!(files.get("b"), Some(crate::engine::Content::Bytes(b"two")));
    files.lend(&mut fork);
    assert_eq!(
      fork.get("a"),
      Some(crate::engine::Content::Bytes(b"changed"))
    );
    assert_eq!(fork.get("b"), None);
    release_a_node_a_step(&mut fork);
    fork.lend(&mut files);
    assert_eq!(files.get("a"), Some(crate::engine::Content::Bytes(b"one")));
    release_a_node_a_step(&mut files);
    assert_eq!(files.map.nodes.live(), 0, "every node freed");
    assert_eq!(files.blocks.live(), 0, "every block freed");
  }
}
