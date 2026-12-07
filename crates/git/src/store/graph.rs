//! The store read as upload-pack's commit graph (A-640 part 1; §4.17.2 "A fetch"): A-614's [`Repository`] answering
//! A-615's [`Graph`], so the negotiation reads a repository's rows, versions and D(k) without either module naming the
//! other's internals.
//!
//! **What it reads.** A node is an object's position, the store's own handle: its id is its position row, its kind,
//! length and commit row (generation number, committer date, root tree, parents by position) its object row. A tree's
//! entries and a tag's object are read from the object's bytes by A-590's parsers, as the store's own walks read them,
//! a submodule's commit left out (no object of this repository). A green's versions are the store's chain: version `v`
//! is the chain's `v`-th, numbered from 0, D(v) the positions it brought, and the greens a commit heads the store's own
//! head map. Whether a version fast-forwarded the one before is the verdict the store gave its move at admission
//! (`Move::is_fast_forward`), found again by the store's rule: both heads are commits, and the later is the earlier or
//! reaches it, searched back through the commit rows no lower than the earlier head's generation. A tag moved onto
//! itself is no fast-forward, as the store judged it.
//!
//! **Refs.** The store holds greens, not names: the caller (the server, which keeps the repository's record) names each
//! ref's green. Every ref's head is a tip; the refs under `refs/tags/` whose head is an annotated tag are the tags
//! `include-tag` reads.
//!
//! **Positions met again** (A-911; goal 93, main 01a20182's sample of a partial clone: 22,771 of 23,095 samples under
//! [`StoreGraph::named`], clone-again's 71,056,607 content reads for 425,179 objects). A tree's entries are named by
//! id, and each becomes a position through the index, a lookup across its runs. A walk opens each tree once, but a
//! tree's versions repeat most of its entries: a root tree's unchanged entries are met again in every commit's root.
//! So the ids met are resolved through a [`PositionCache`], exact and of a fixed size, owned by the answer across its
//! steps and lent to each step's graph: a set-associative table of (id, position) slots, sized from the work as the walk
//! meets it (the entries one sent commit's trees resolve, the root tree's first), so its cost is the walk's working
//! set, never an entry an object (§4.17.1 "A fetch's answer" rule 1). Charged to the answer's admission as it grows;
//! with no room it stays as it is, down to no slots, where every lookup misses: the same code, the walk as slow as
//! before, never refused for it.
//!
//! **A tree read in one unit.** A walk takes a tree's entries one a unit (`negotiation::objects`), but reads the tree's
//! ids in one: its bytes parsed whole ([`StoreGraph::entry_ids`]). That parse is not sliced: on git/git's clone its
//! largest tree is 62,061 bytes, under the step quantum's bytes (~94,797 at the bench machine's copy rate; main 01a20182's
//! git leg at 2dd25afe6, 2026-11-25). The longest tree a fetch parsed is counted
//! (`vcs_store.git_upload.tree_parse_bytes_most`), so a repository whose tree passes the quantum shows it.
//!
//! **Faults.** The trait reads cannot fail, and a store whose index and content agree never fails them. Where one does
//! (a position with no row, a tree or tag git's parser refuses), the read answers nothing and the first fault is kept
//! ([`StoreGraph::fault`]); the service refuses an answer made while one was kept, so a broken store never yields a
//! wrong pack.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use slates_vcs::ContentStore;

use super::abbrev::Abbrev;
use super::{Chain, Place, Repository, StoreRefused};
use crate::negotiation::{CommitRow, Graph};
use crate::object_name::{Kind, ObjectId};
use crate::positions::Positions;
use crate::store::rows::ObjectRow;
use crate::{Admission, PastAdmission};

/// Format: what every tag ref's name begins with.
const TAGS: &[u8] = b"refs/tags/";

/// A ref, as the caller names it: its full name and its green.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamedRef<'n> {
  /// Its full name (`refs/heads/main`).
  pub name: &'n [u8],
  /// Its green in the store.
  pub green: u64,
}

/// A read the store could not make while it was read as a graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphFault {
  /// A position with no rows.
  NoRow {
    /// The position.
    position: u64,
  },
  /// The store refused a read (an object's bytes, a tree or tag git's parser refuses).
  Store(StoreRefused),
}

/// A repository's store, and the refs that name its greens, read as the negotiation's [`Graph`].
pub struct StoreGraph<'r> {
  /// The repository.
  repository: &'r Repository,
  /// The null name of the repository's format, what a node with no rows is read as (and kept as a fault).
  null: ObjectId,
  /// The content its objects are in.
  store: &'r ContentStore,
  /// The refs, each naming its green.
  refs: &'r [NamedRef<'r>],
  /// The first read that failed, if any.
  fault: Cell<Option<GraphFault>>,
  /// The positions of ids met lately (module docs, **Positions met again**): none of its own unless lent one.
  positions: RefCell<PositionCache>,
}

/// Derived: the slots a [`PositionCache`] gives each id one sent commit resolves, at least. A direct-mapped table of `m`
/// slots holding `n` keys loses about `1 − e^(−n/m)` of them to a slot another took (each key's slot is uniform: an id
/// is a uniform hash); at a load of at most 1/8 that is under 12 % of the ids met again, and the slots, rounded up to a
/// power of two, hold the load between 1/16 and 1/8.
const SLOTS_AN_ID: u64 = 8;

/// Derived: the slots of one set of a [`PositionCache`], the ids its first bytes name among them, least recently used
/// put out. At [`SLOTS_AN_ID`]'s load of at most 1/8 a slot, a set of `w` ways holds `w/8` ids on average (Poisson,
/// each id's set uniform); the ids past its `w` are put out, `E[(X − w)⁺] / (w/8)` of them: about 12 % for one way (the
/// direct-mapped table), 0.9 % for two, 0.03 % for four. Four is the least at which under 1 in 1,000 ids met again are
/// put out by another's, at the same slots and bytes. Measured (main 01a20182's A/B of 2026-11-25, git/git's clone,
/// three interleaved rounds): misses 11,438,922 direct-mapped against 3,963,393 at four ways (−65 %), the median first
/// pack byte 45.8 → 38.4 s for a clone, 34.0 → 26.5 for a clone again, 28.4 → 22.7 for a partial clone; 32 slots an id,
/// direct-mapped, missed 3,717,726 at four times the bytes and was no faster, so not taken.
/// Measured: four ways, the A/B above.
const WAYS: usize = 4;

/// The positions of the ids a walk met lately (A-911, module docs **Positions met again**): exact, set-associative, an id
/// in one of the [`WAYS`] slots of the set its first bytes name, the least recently used put out. Sized from the work, as the walk meets it: the most ids one sent commit's trees
/// resolved, times [`SLOTS_AN_ID`], to a power of two. It costs `slots × size_of::<Slot>()` (48 bytes a slot), charged
/// to the answer's admission as it grows, so at tens of thousands of concurrent fetches its memory is bounded by theirs:
/// an answer whose room cannot take the next size keeps the size it has, none at first, and is counted
/// ([`PositionCounts::unroomed`]).
#[derive(Debug, Default)]
pub struct PositionCache {
  /// The slots: an id and its position, or none.
  slots: Vec<Option<(ObjectId, u64)>>,
  /// The ids resolved since the walk's last sent commit began.
  met: u64,
  /// The most ids one sent commit resolved.
  most: u64,
  /// The bytes of the trees the walk opened since its last sent commit began.
  trees_met: u64,
  /// The most bytes of trees one sent commit opened: the read cache's breadth ([`Repository::widen_read_cache`]).
  trees_most: u64,
  /// Whether a size the work asked for was refused room (counted once an answer).
  unroomed: bool,
  /// What it did since it was last asked.
  counts: PositionCounts,
}

/// What a [`PositionCache`] did: the ids it resolved through the index (a lookup each), those it answered itself, and
/// whether a size the work asked was refused room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PositionCounts {
  /// Ids resolved through the index.
  pub lookups: u64,
  /// Ids the cache answered.
  pub hits: u64,
  /// Of the ids resolved through the index, those whose set was full, its least recently used then put out to take
  /// it. An upper bound on the ids lost to another's slot, not their count: an id met the first time also finds its set
  /// full once the cache is warm (A-911's 40-commit line: 59 of 157 lookups counted, where nearly every miss is a first
  /// meeting). The A/B of more ways against more slots read lookups and time.
  pub conflicts: u64,
  /// Answers whose cache was refused the room its work asked (one an answer).
  pub unroomed: u64,
  /// The most entries one unit of the answer's walk took (`negotiation::Counters::entries_most`), told with these.
  pub entries_most: u64,
  /// The longest tree the walk read and parsed in one unit, in bytes: what a unit reading a tree whole costs, a tree's
  /// size being its user's (main 01a20182's order of 2026-11-25: read on a whole clone against the step quantum's bytes).
  pub tree_bytes_most: u64,
  /// The most deltas one tree's read applied going back up its chain in the store, and their sum over the walk's tree
  /// reads (main 01a20182's order of 2026-11-25: what a 0.45 to 0.59 ms `open_tree` spends, its parse or its read).
  pub tree_deltas_most: u64,
  /// The deltas the walk's tree reads applied, summed.
  pub tree_deltas: u64,
  /// Of those, each read's past its first, summed: what a read cache that kept every chain whole could have spared, since
  /// a read of a tree stored as a delta applies that delta itself whatever is kept (main 01a20182's A/B of 2026-11-25:
  /// 1,811,031 deltas over about 1.4 million reads, so whether the cache's order can gain is this share).
  pub tree_deltas_past_one: u64,
  /// The walk's tree reads that inflated their chain's root, an entry whole in its pack (`Repository::
  /// last_read_inflated_base`): the roots inflated, where `tree_deltas` is the steps rebuilt over them. A read walks its
  /// tree's chain down to the first entry kept or the root, then rebuilds each step back up, keeping the root and every
  /// step's result; so the read cache spares both a root's inflation and the steps above it, and this count with
  /// `tree_deltas` is what it did not spare.
  ///
  /// Derived: reuse = this ÷ distinct, the times each root was inflated; headroom = this − distinct, the inflations an
  /// order keeping every root could spare. Distinct, the roots the walk's trees' chains end at, is read offline from
  /// the pushed pack (`git verify-pack -v`: the whole entries that a delta's chain ends at), never counted here.
  /// Shape: at least distinct on a walk reading every tree, each root met once at least; a star fixture of 9 bases
  /// (main's order of 2026-11-26) read 44 kept oldest-laid first.
  pub tree_bases_inflated: u64,
  /// The walk's tree reads that found the tree, or an entry of its chain, kept by the read cache.
  pub read_cache_hits: u64,
  /// The times the walk widened the read cache before a tree's read (`Repository::widen_read_cache`).
  pub read_cache_widened: u64,
  /// The times its admission refused the read cache the room a tree's read asked.
  pub read_cache_refused: u64,
  /// The most bytes the read cache was allowed to keep.
  pub read_cache_budget_most: u64,
}

/// Masks a 64-bit hash to a power-of-two table set (`mask == sets - 1`) before narrowing to `W`,
/// so 32-bit (`i686`) targets spread across all sets instead of collapsing hashes with non-zero
/// upper 32 bits onto set `mask`.
#[inline]
fn hash_slot_as<W: TryFrom<u64> + Default>(hash: u64, mask: u64) -> W {
  W::try_from(hash & mask).unwrap_or_default()
}

impl PositionCache {
  /// Extracts the leading 64-bit little-endian hash word from `id`.
  #[inline]
  fn hash_prefix(id: &ObjectId) -> u64 {
    let mut first = [0u8; core::mem::size_of::<u64>()];
    for (to, from) in first.iter_mut().zip(id.as_bytes()) {
      *to = *from;
    }
    u64::from_le_bytes(first)
  }

  /// The slots of the set `id` lives in: its first bytes, under the sets' mask, [`WAYS`] slots each (fewer where the
  /// slots are fewer). With no slots, none.
  fn set_of(&self, id: &ObjectId) -> core::ops::Range<usize> {
    let ways = WAYS.min(self.slots.len()).max(1);
    let mask = self
      .slots
      .len()
      .checked_div(ways)
      .unwrap_or(0)
      .wrapping_sub(1);
    let set: usize = hash_slot_as(Self::hash_prefix(id), crate::to_u64(mask));
    let start = set.saturating_mul(ways);
    start..start.saturating_add(ways)
  }

  /// The position of `id`: its set's, where a slot of it holds `id` (moved to the set's front, most recently used),
  /// else `resolve`'s, kept at the set's front, its least recently used put out where the set is full.
  fn position(&mut self, id: &ObjectId, resolve: impl FnOnce() -> Option<u64>) -> Option<u64> {
    self.met = self.met.saturating_add(1);
    let set = self.set_of(id);
    if let Some(ways) = self.slots.get_mut(set.clone())
      && let Some(way) = ways
        .iter()
        .position(|slot| slot.as_ref().is_some_and(|(held, _)| held == id))
      && let Some(used) = ways.get_mut(..=way)
    {
      used.rotate_right(1);
      if let Some(Some((_, position))) = used.first() {
        self.counts.hits = self.counts.hits.saturating_add(1);
        return Some(*position);
      }
    }
    self.counts.lookups = self.counts.lookups.saturating_add(1);
    if self
      .slots
      .get(set.clone())
      .is_some_and(|ways| ways.iter().all(Option::is_some))
    {
      self.counts.conflicts = self.counts.conflicts.saturating_add(1);
    }
    let position = resolve()?;
    self.keep(set, (*id, position));
    Some(position)
  }

  /// Keeps `held` at the front of the slots `set`, its least recently used (or an empty slot) put out.
  fn keep(&mut self, set: core::ops::Range<usize>, held: (ObjectId, u64)) {
    if let Some(ways) = self.slots.get_mut(set) {
      ways.rotate_right(1);
      if let Some(front) = ways.first_mut() {
        *front = Some(held);
      }
    }
  }

  /// A sent commit's trees begin: the ids the last one resolved measured, and the cache grown to what that asks.
  fn commit_begun(&mut self, admission: &mut Admission) {
    self.most = self.most.max(self.met);
    self.met = 0;
    self.trees_most = self.trees_most.max(self.trees_met);
    self.trees_met = 0;
    self.grow_within(admission);
  }

  /// Grows to the size the work has asked so far, charged to `admission`; refused room, it keeps its size, counted once.
  fn grow_within(&mut self, admission: &mut Admission) {
    let asked = self
      .most
      .saturating_mul(SLOTS_AN_ID)
      .checked_next_power_of_two();
    let Some(asked) = asked.and_then(|slots| usize::try_from(slots).ok()) else {
      return;
    };
    let have = self.slots.len();
    if asked <= have {
      return;
    }
    let more = u64::try_from(asked.saturating_sub(have))
      .unwrap_or(u64::MAX)
      .saturating_mul(
        u64::try_from(core::mem::size_of::<Option<(ObjectId, u64)>>()).unwrap_or(u64::MAX),
      );
    if admission.charge(more).is_err() {
      if !self.unroomed {
        self.unroomed = true;
        self.counts.unroomed = self.counts.unroomed.saturating_add(1);
      }
      return;
    }
    let held = core::mem::replace(&mut self.slots, vec![None; asked]);
    for (id, position) in held.into_iter().flatten().rev() {
      let set = self.set_of(&id);
      self.keep(set, (id, position));
    }
  }

  /// What it did since this was last asked.
  pub fn take_counts(&mut self) -> PositionCounts {
    core::mem::take(&mut self.counts)
  }
}

impl<'r> StoreGraph<'r> {
  /// `repository`'s objects in `store`, with `refs` naming its greens.
  pub fn new(
    repository: &'r Repository,
    store: &'r ContentStore,
    refs: &'r [NamedRef<'r>],
  ) -> StoreGraph<'r> {
    StoreGraph {
      repository,
      store,
      null: ObjectId::null(repository.format()),
      refs,
      fault: Cell::new(None),
      positions: RefCell::new(PositionCache::default()),
    }
  }

  /// This graph, resolving ids through `positions` (module docs, **Positions met again**).
  pub fn with_positions(mut self, positions: PositionCache) -> StoreGraph<'r> {
    self.positions = RefCell::new(positions);
    self
  }

  /// What its cache of positions did since this was last asked (A-911).
  pub fn take_position_counts(&self) -> PositionCounts {
    self.positions.borrow_mut().take_counts()
  }

  /// The positions it resolved through, to keep for the answer's next step.
  pub fn into_positions(self) -> PositionCache {
    self.positions.into_inner()
  }

  /// The first read that failed, if any: an answer made while one did is refused.
  pub fn fault(&self) -> Option<GraphFault> {
    self.fault.get()
  }

  /// The object `green`'s current version names, by position: `None` for a green with no version, or one deleted.
  pub fn head(&self, green: u64) -> Option<u64> {
    self.chain(green).and_then(Chain::head)
  }

  /// Keeps `fault` when it is the first.
  fn failed(&self, fault: GraphFault) {
    if self.fault.get().is_none() {
      self.fault.set(Some(fault));
    }
  }

  /// The id and row of the object at `position`.
  fn row(&self, position: u64) -> Option<(ObjectId, ObjectRow)> {
    self.indexed_at(position).map(|(id, row, _)| (id, row))
  }

  /// The id, row, and root content of the object at `position` in a single index lookup pair (A-911 (b): its id's row
  /// was read twice); a fault where either is missing.
  fn indexed_at(&self, position: u64) -> Option<(ObjectId, ObjectRow, slates_vcs::ContentId)> {
    let found = self.repository.id_at(self.store, position).and_then(|id| {
      self
        .repository
        .indexed(self.store, &id)
        .map(|(row, content)| (id, row, content))
    });
    if found.is_none() {
      self.failed(GraphFault::NoRow { position });
    }
    found
  }

  /// Records the read-cache and delta counters from the most recent tree read.
  fn record_tree_read(&self, row_len: u64) {
    let deltas = self.repository.last_read_deltas();
    let mut positions = self.positions.borrow_mut();
    positions.counts.tree_bytes_most = positions.counts.tree_bytes_most.max(row_len);
    positions.counts.tree_deltas_most = positions.counts.tree_deltas_most.max(deltas);
    positions.counts.tree_deltas = positions.counts.tree_deltas.saturating_add(deltas);
    positions.counts.tree_deltas_past_one = positions
      .counts
      .tree_deltas_past_one
      .saturating_add(deltas.saturating_sub(1));
    if self.repository.last_read_found_kept() {
      positions.counts.read_cache_hits = positions.counts.read_cache_hits.saturating_add(1);
    }
    if self.repository.last_read_inflated_base() {
      positions.counts.tree_bases_inflated = positions.counts.tree_bases_inflated.saturating_add(1);
    }
  }

  /// The objects the object at `position` names, read from its bytes: a tree's entries or a tag's object.
  fn named(&self, position: u64) -> Vec<u64> {
    self
      .ids_named(position, false)
      .iter()
      .filter_map(|id| self.position_of(id))
      .collect()
  }

  /// The ids the object at `position` names, read from its bytes: a tree's entries (only subtrees
  /// when `trees_only` is true) or a tag's object (the tree's bytes counted,
  /// [`PositionCounts::tree_bytes_most`]); none, a fault kept, where it cannot be read.
  fn ids_named(&self, position: u64, trees_only: bool) -> Vec<ObjectId> {
    let Some((id, row, content)) = self.indexed_at(position) else {
      return Vec::new();
    };
    let kind = row.kind;
    let row_len = row.len;
    let place = Place::Indexed { row, content };
    let named = match kind {
      Kind::Tree => {
        let named = self
          .repository
          .tree_references(self.store, &id, &place, trees_only);
        self.record_tree_read(row_len);
        named
      }
      Kind::Tag => self
        .repository
        .tag_reference(self.store, &id, &place)
        .map(|target| vec![target]),
      Kind::Commit | Kind::Blob => Ok(Vec::new()),
    };
    match named {
      Ok(ids) => ids,
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        Vec::new()
      }
    }
  }

  /// Unresolved entry ids of `tree` that differ from already-visited tree `against`, paired with matching-name
  /// changed subtree ids so unchanged entries skip index lookups completely. When `trees_only` is
  /// true, non-directory entries are skipped before returning.
  fn diff_ids_named(
    &self,
    tree: u64,
    against: u64,
    trees_only: bool,
  ) -> Vec<(ObjectId, Option<ObjectId>)> {
    let Some((id, row, content)) = self.indexed_at(tree) else {
      return Vec::new();
    };
    if row.kind != Kind::Tree {
      return Vec::new();
    }
    let base = self
      .repository
      .id_at(self.store, against)
      .and_then(|base_id| self.repository.indexed(self.store, &base_id))
      .filter(|(base_row, _)| base_row.kind == Kind::Tree);
    let Some((base_row, base_content)) = base else {
      return self
        .ids_named(tree, trees_only)
        .into_iter()
        .map(|oid| (oid, None))
        .collect();
    };
    let row_len = row.len;
    let diff = self.repository.tree_diff_references(
      self.store,
      (&id, &row, content),
      (&base_row, base_content),
      trees_only,
    );
    self.record_tree_read(row_len);
    match diff {
      Ok(pairs) => pairs,
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        Vec::new()
      }
    }
  }

  /// Entries of `tree` that differ from already-visited tree `against`, paired with matching-name
  /// changed subtrees so unchanged entries skip index lookups completely.
  fn diff_named(&self, tree: u64, against: u64) -> Vec<(u64, Option<u64>)> {
    self
      .diff_ids_named(tree, against, false)
      .iter()
      .filter_map(|(oid, counterpart)| {
        let pos = self.position_of(oid)?;
        let base_pos = counterpart.as_ref().and_then(|base| self.position_of(base));
        Some((pos, base_pos))
      })
      .collect()
  }

  /// The entries of the tree at `position`, each with its name, read from its bytes: none when it is no tree or the
  /// store cannot read it (kept as a fault).
  fn named_entries_of(&self, position: u64) -> Vec<(u64, Vec<u8>)> {
    let Some((id, row, content)) = self.indexed_at(position) else {
      return Vec::new();
    };
    if row.kind != Kind::Tree {
      return Vec::new();
    }
    let place = Place::Indexed { row, content };
    match self
      .repository
      .tree_named_references(self.store, &id, &place)
    {
      Ok(named) => named
        .into_iter()
        .filter_map(|(id, name)| self.position_of(&id).map(|position| (position, name)))
        .collect(),
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        Vec::new()
      }
    }
  }

  /// The bytes of the object `id` names when it is of `kind`, its length charged to `admission` before they are read
  /// (A-640 part 4: the blob a `sparse:oid` filter reads its patterns from; a commit or a tag git describes when it
  /// lists an abbreviation's objects): `None` when the store holds no object of that name and kind, or cannot read it
  /// (kept as a fault).
  pub(crate) fn object_bytes(
    &self,
    id: &ObjectId,
    kind: Kind,
    admission: &mut Admission,
  ) -> Result<Option<Vec<u8>>, PastAdmission> {
    let Some((row, content)) = self.repository.indexed(self.store, id) else {
      return Ok(None);
    };
    if row.kind != kind {
      return Ok(None);
    }
    admission.charge(row.len)?;
    let place = Place::Indexed { row, content };
    match self.repository.bytes_of(self.store, id, &place) {
      Ok(bytes) => Ok(Some(bytes.into_owned())),
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        Ok(None)
      }
    }
  }

  /// The objects whose names begin with `abbrev`'s digits, in name order, each by name, position and kind (A-640 part
  /// 4: an abbreviated name's objects, `Repository::abbreviated`).
  pub(crate) fn abbreviated(
    &self,
    abbrev: &Abbrev,
  ) -> impl Iterator<Item = (ObjectId, u64, Kind)> + use<'r> {
    self
      .repository
      .abbreviated(self.store, abbrev)
      .map(|(id, row)| (id, row.position, row.kind))
  }

  /// How many digits of `id`'s name git writes for it with `core.abbrev` unset: the fewest from git's default that no
  /// other object's name begins with (A-640 part 4, `Repository::unique_digits`).
  pub(crate) fn unique_digits(&self, id: &ObjectId) -> usize {
    self
      .repository
      .unique_digits(self.store, id, self.repository.default_digits())
  }

  /// What git's tree walk finds for `path` in the tree at `position` (A-640 part 4: a `sparse:oid` filter's
  /// `<rev>:<path>`, walked as `find_tree_entry` walks it), a submodule's commit an entry like any other: the entry's
  /// object and the path left below it. `None` when the walk finds nothing or the object at `position` is no tree; a
  /// tree the store cannot read is kept as a fault.
  pub(crate) fn tree_entry<'p>(
    &self,
    position: u64,
    path: &'p [u8],
  ) -> Option<(ObjectId, &'p [u8])> {
    let (id, row, content) = self.indexed_at(position)?;
    if row.kind != Kind::Tree {
      return None;
    }
    let place = Place::Indexed { row, content };
    match self.repository.tree_entry(self.store, &id, &place, path) {
      Ok(found) => found,
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        None
      }
    }
  }

  /// The position of `id`, a fault when the store does not hold it.
  fn position_of(&self, id: &ObjectId) -> Option<u64> {
    let position = self
      .positions
      .borrow_mut()
      .position(id, || self.repository.indexed_position(self.store, id));
    if position.is_none() {
      self.failed(GraphFault::Store(StoreRefused::Missing { id: *id }));
    }
    position
  }

  /// `green`'s chain.
  fn chain(&self, green: u64) -> Option<&'r Chain> {
    self.repository.chains.get(&green)
  }

  /// The head of `green`'s version `version`.
  fn head_of(&self, green: u64, version: u64) -> Option<u64> {
    let index = usize::try_from(version).ok()?;
    self.chain(green)?.versions.get(index)?.head
  }

  /// Whether the commit at `later` is the commit at `earlier` or reaches it, searched back through parents no lower
  /// than `earlier`'s generation; never when either is no commit.
  fn reaches(&self, later: u64, earlier: u64) -> bool {
    let Some(floor) = self.commit(earlier).map(|row| row.generation) else {
      return false;
    };
    let mut seen = BTreeSet::new();
    let mut stack = vec![later];
    while let Some(commit) = stack.pop() {
      if commit == earlier {
        return true;
      }
      let above = self
        .commit(commit)
        .is_some_and(|row| row.generation >= floor);
      if above && seen.insert(commit) {
        stack.extend(self.parents(commit));
      }
    }
    false
  }
}

impl Graph for StoreGraph<'_> {
  type Node = u64;
  type Green = u64;

  fn node(&self, id: &ObjectId) -> Option<u64> {
    self.repository.indexed_position(self.store, id)
  }

  fn id(&self, node: u64) -> ObjectId {
    match self.repository.id_at(self.store, node) {
      Some(id) => id,
      None => {
        self.failed(GraphFault::NoRow { position: node });
        self.null
      }
    }
  }

  fn kind(&self, node: u64) -> Kind {
    // Read from the landing's runs by type, no row read: a walk asks every entry's type (A-722 part 3's partial clone).
    self.repository.kind_at(node).unwrap_or_else(|| {
      self.failed(GraphFault::NoRow { position: node });
      Kind::Blob
    })
  }

  fn commit(&self, node: u64) -> Option<CommitRow<u64>> {
    if let Some((tree, date, generation)) = self.repository.commit_header_at(self.store, node) {
      return Some(CommitRow {
        generation,
        date,
        tree,
      });
    }
    // Preserve exact fault reporting when the position has no object row at all.
    let _ = self.row(node);
    None
  }

  fn parents(&self, commit: u64) -> impl Iterator<Item = u64> {
    match self.repository.commit_parents_at(self.store, commit) {
      Some(parents) => parents.into_iter(),
      None => {
        let _ = self.row(commit);
        super::rows::SmallParents::default().into_iter()
      }
    }
  }

  fn entries(&self, tree: u64) -> impl Iterator<Item = u64> {
    self.named(tree).into_iter()
  }

  fn diff_entries(&self, tree: u64, against: u64) -> Vec<(u64, Option<u64>)> {
    self.diff_named(tree, against)
  }

  fn diff_entry_ids(&self, tree: u64, against: u64) -> Vec<(ObjectId, Option<ObjectId>)> {
    self.diff_ids_named(tree, against, false)
  }

  fn diff_tree_entry_ids(&self, tree: u64, against: u64) -> Vec<(ObjectId, Option<ObjectId>)> {
    self.diff_ids_named(tree, against, true)
  }

  fn entry_ids(&self, tree: u64) -> Vec<ObjectId> {
    self.ids_named(tree, false)
  }

  fn tree_entry_ids(&self, tree: u64) -> Vec<ObjectId> {
    self.ids_named(tree, true)
  }

  fn entry_node(&self, id: &ObjectId) -> Option<u64> {
    self.position_of(id)
  }

  fn commit_begun(&self, admission: &mut Admission) {
    self.positions.borrow_mut().commit_begun(admission);
  }

  fn opening_tree(&self, tree: u64, admission: &mut Admission) {
    let Some((_, row)) = self.row(tree) else {
      return;
    };
    let mut positions = self.positions.borrow_mut();
    positions.trees_met = positions.trees_met.saturating_add(row.len);
    let breadth = positions.trees_most.max(positions.trees_met);
    let widening = self.repository.widen_read_cache(breadth, admission);
    let budget = self.repository.read_cache_budget();
    let counts = &mut positions.counts;
    match widening {
      super::Widening::Grown => {
        counts.read_cache_widened = counts.read_cache_widened.saturating_add(1);
      }
      super::Widening::Refused => {
        counts.read_cache_refused = counts.read_cache_refused.saturating_add(1);
      }
      super::Widening::Enough => {}
    }
    counts.read_cache_budget_most = counts.read_cache_budget_most.max(budget);
  }

  fn named_entries(&self, tree: u64) -> impl Iterator<Item = (u64, Vec<u8>)> {
    self.named_entries_of(tree).into_iter()
  }

  fn size(&self, blob: u64) -> u64 {
    match self.repository.len_at(self.store, blob) {
      Some(len) => len,
      None => {
        self.failed(GraphFault::NoRow { position: blob });
        0
      }
    }
  }

  fn target(&self, tag: u64) -> Option<u64> {
    match self.repository.tag_target_at(self.store, tag) {
      Some(Some(target)) => Some(target),
      Some(None) => self.named(tag).first().copied(),
      None => {
        let _ = self.row(tag);
        None
      }
    }
  }

  fn tips(&self) -> impl Iterator<Item = u64> {
    self
      .refs
      .iter()
      .filter_map(|named| self.chain(named.green).and_then(Chain::head))
  }

  fn tags(&self) -> impl Iterator<Item = u64> {
    self
      .refs
      .iter()
      .filter(|named| named.name.starts_with(TAGS))
      .filter_map(|named| self.chain(named.green).and_then(Chain::head))
      .filter(|head| self.kind(*head) == Kind::Tag)
  }

  fn greens_at(&self, head: u64) -> impl Iterator<Item = (u64, u64)> {
    self
      .repository
      .heads
      .get(&head)
      .into_iter()
      .flatten()
      .filter_map(|green| {
        let versions = self.chain(*green)?.versions.len();
        let current = u64::try_from(versions.checked_sub(1)?).ok()?;
        Some((*green, current))
      })
  }

  fn versions_at(&self, green: u64, head: u64) -> impl Iterator<Item = u64> {
    self
      .chain(green)
      .map(|chain| chain.versions.as_slice())
      .unwrap_or_default()
      .iter()
      .enumerate()
      .filter(move |(_, version)| version.head == Some(head))
      .filter_map(|(index, _)| u64::try_from(index).ok())
  }

  fn fast_forward(&self, green: u64, version: u64) -> bool {
    let Some(before) = version.checked_sub(1) else {
      return false;
    };
    match (self.head_of(green, before), self.head_of(green, version)) {
      (Some(earlier), Some(later)) => self.reaches(later, earlier),
      _ => false,
    }
  }

  fn brought_ready(&self, green: u64, version: u64) -> bool {
    usize::try_from(version)
      .ok()
      .and_then(|index| self.repository.value_of(green, index).ok().flatten())
      .is_some()
  }

  fn brought(&self, green: u64, version: u64) -> impl Iterator<Item = u64> {
    self
      .brought_set(green, version)
      .iter()
      .collect::<Vec<u64>>()
      .into_iter()
  }

  fn brought_set(&self, green: u64, version: u64) -> Positions {
    let read = usize::try_from(version)
      .map_err(|_| StoreRefused::NoVersion { green, version })
      .and_then(|index| self.repository.brought(self.store, green, index));
    match read {
      Ok(positions) => positions,
      Err(StoreRefused::NoVersion { .. }) => Positions::new(),
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        Positions::new()
      }
    }
  }

  fn tips_from(&self, from: usize) -> impl Iterator<Item = (usize, u64)> {
    self
      .refs
      .iter()
      .enumerate()
      .skip(from)
      .filter_map(|(at, named)| Some((at, self.chain(named.green).and_then(Chain::head)?)))
  }

  fn tags_from(&self, from: usize) -> impl Iterator<Item = (usize, u64)> {
    self
      .refs
      .iter()
      .enumerate()
      .skip(from)
      .filter(|(_, named)| named.name.starts_with(TAGS))
      .filter_map(|(at, named)| Some((at, self.chain(named.green).and_then(Chain::head)?)))
      .filter(|(_, head)| self.kind(*head) == Kind::Tag)
  }

  fn reached_head(&self, head: u64) -> Option<(u64, u64)> {
    self.greens_at(head).find(|&(green, version)| {
      usize::try_from(version)
        .ok()
        .and_then(|index| self.repository.value_of(green, index).ok().flatten())
        .is_some()
    })
  }

  fn reached_set(&self, green: u64, version: u64) -> Option<Positions> {
    let index = usize::try_from(version).ok()?;
    match self.repository.reached(self.store, green, index) {
      Ok(positions) => Some(positions),
      Err(StoreRefused::Deferred { .. } | StoreRefused::NoVersion { .. }) => None,
      Err(refused) => {
        self.failed(GraphFault::Store(refused));
        None
      }
    }
  }

  fn is_waiting(&self) -> bool {
    self.repository.peek_waiting().is_some()
  }
}

#[cfg(test)]
#[path = "../tests/store_graph.rs"]
mod tests;

#[cfg(test)]
mod position_cache_hash_slot_tests {
  use std::collections::BTreeSet;

  use super::{PositionCache, WAYS, hash_slot_as};
  use crate::object_name::{MAX_RAW_LEN, ObjectFormat, ObjectId, SHA1_RAW_LEN};

  /// Constructs an [`ObjectId`] of `format` whose leading 64-bit LE word equals `hash`.
  fn id_with_prefix(format: ObjectFormat, hash: u64, fill: u8) -> ObjectId {
    let prefix = hash.to_le_bytes();
    match format {
      ObjectFormat::Sha1 => {
        let mut raw = [fill; SHA1_RAW_LEN];
        raw[..8].copy_from_slice(&prefix);
        ObjectId::from_bytes(format, &raw).unwrap()
      }
      ObjectFormat::Sha256 => {
        let mut raw = [fill; MAX_RAW_LEN];
        raw[..8].copy_from_slice(&prefix);
        ObjectId::from_bytes(format, &raw).unwrap()
      }
    }
  }

  /// Verifies 64 high-bit `ObjectId`s of `format` spread across all `sets` in `cache` under both
  /// `hash_slot_as::<u32>` (`i686` model) and `PositionCache::set_of`.
  fn assert_high_bit_ids_spread(
    cache: &PositionCache,
    format: ObjectFormat,
    sets: usize,
    fill: u8,
  ) {
    let mask = u64::try_from(sets - 1).unwrap();
    let mut seen_32 = BTreeSet::new();
    for idx in 0..64_u8 {
      // Every leading 64-bit LE word sets bits 32..63 non-zero (would collapse to `mask == 63`
      // under `u32::try_from(hash).unwrap_or(u32::MAX) & 63`).
      let hash = (u64::from(idx.wrapping_add(1)) << 32) | u64::from(idx);
      assert!(hash > u64::from(u32::MAX));
      let id = id_with_prefix(format, hash, fill);
      let slot_32 = hash_slot_as::<u32>(PositionCache::hash_prefix(&id), mask);
      let range = cache.set_of(&id);
      assert_eq!(range.len(), WAYS);
      assert_eq!(range.start, usize::try_from(slot_32).unwrap() * WAYS);
      seen_32.insert(slot_32);
    }
    assert_eq!(seen_32.len(), sets);
  }

  /// Verifies 16 live lookups across distinct high-bit sets (`> WAYS`) hit with zero conflicts.
  fn assert_live_high_bit_lookups_hit(cache: &mut PositionCache) {
    let ids: Vec<ObjectId> = (0..16_u8)
      .map(|idx| {
        id_with_prefix(
          ObjectFormat::Sha1,
          (0xbeef_cafe_u64 << 32) | u64::from(idx),
          0x33,
        )
      })
      .collect();
    for (pos, id) in ids.iter().enumerate() {
      let expected = u64::try_from(pos).unwrap();
      assert_eq!(cache.position(id, || Some(expected)), Some(expected));
    }
    for (pos, id) in ids.iter().enumerate() {
      let expected = u64::try_from(pos).unwrap();
      assert_eq!(cache.position(id, || None), Some(expected));
    }
    let counts = cache.take_counts();
    assert_eq!((counts.lookups, counts.hits, counts.conflicts), (16, 16, 0));
  }

  /// W9 sibling regression (`PositionCache::set_of` 32-bit `i686` hash-slot narrowing):
  /// Do: evaluate `hash_slot_as::<u32>` and `PositionCache::set_of` across explicit high-bit 64-bit
  /// hashes, 64 SHA-1 and 64 SHA-256 `ObjectId`s with non-zero upper 32 bits, an empty cache, and a
  /// live 256-slot cache populated with 16 high-bit IDs spanning distinct sets.
  /// Expect: masking happens BEFORE narrowing so 32-bit (`W = u32`) targets preserve low masked
  /// bits and spread across all 64 sets rather than collapsing onto `mask`, empty caches map
  /// out-of-bounds with zero spurious conflicts, and all 16 live lookups hit with zero conflicts.
  #[test]
  fn position_cache_set_of_masks_before_narrowing_for_high_64bit_hashes_and_32bit_targets() {
    let cases = [
      (0xdead_beef_0000_002a_u64, 63_u64, 0x2a_u32),
      (u64::MAX, 63, 63),
      ((1_u64 << 63) | 0x15, 127, 0x15),
      ((1_u64 << 32) | 0x07, 4095, 0x07),
      (0xffff_ffff_8000_0001_u64, u64::from(u32::MAX), 0x8000_0001),
      (0x1234_5678_9abc_def0_u64, 0, 0),
    ];
    for (hash, mask, expected) in cases {
      assert_eq!(hash_slot_as::<u32>(hash, mask), expected);
      assert_eq!(
        hash_slot_as::<usize>(hash, mask),
        usize::try_from(expected).unwrap()
      );
    }

    let sets = 64_usize;
    let mut cache = PositionCache {
      slots: vec![None; sets * WAYS],
      ..PositionCache::default()
    };
    assert_high_bit_ids_spread(&cache, ObjectFormat::Sha1, sets, 0x11);
    assert_high_bit_ids_spread(&cache, ObjectFormat::Sha256, sets, 0x22);

    let mut empty = PositionCache::default();
    let sample_id = id_with_prefix(ObjectFormat::Sha1, 0xfefe_fefe_fefe_fefe, 0xfe);
    assert!(empty.slots.get(empty.set_of(&sample_id)).is_none());
    assert_eq!(empty.position(&sample_id, || Some(7)), Some(7));
    assert_eq!(empty.take_counts().conflicts, 0);

    assert_live_high_bit_lookups_hit(&mut cache);
  }
}
