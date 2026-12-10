//! A Subversion repository's head texts held by the green, by content identity (S4 slice 2, step c1; A-727 (c); A-716;
//! rule (B): the green keeps the head's files, the repository store their history).
//!
//! **What it does.** Each text a file of the repository's head holds is held in the green's held table
//! (`slates_merge::held`) by path: the head file's own block, one more holder, so no byte is copied. A revision that
//! lands releases the texts the paths it changed held before it, a directory's files with it, and holds the texts they
//! hold after it, a copied directory's files with it ([`released_before`], [`held_after`], [`follow`]). A green made
//! again by a recovery holds none (the table is not in its checkpoint, A-716 slice 1c), so the recovery holds every
//! file of the head, in byte order, once the records are replayed ([`rehold_head`]): the same table every time.
//!
//! **Reading** (c3). [`HeadTexts`] is the Subversion sources' text source (`slates_svn::migration::TextSource`). A text
//! of the head is read from the green, which holds it (borrowed, no copy-out). Any other text is read from the one place
//! the records say it is kept, never tried in turn: a text a commit stored (main's ruling (B)) from the content store by
//! its identity, its length the records'; a text whose bytes a property list holds too from the records, the only text
//! bytes they hold (the KeptText move: the records keep no text). A text kept in neither is no text. A read takes a
//! piece at a time (`text_at`): the green's bytes from the offset, the store's window holding it, or the records' bytes
//! from it; nothing is made whole.
//!
//! **Room.** The table's entries are bounded by what the shard could admit, an entry its identity, its block and its
//! count: [`set_room`] derives it before each hold, so a hold past it is refused typed and counted, and the text read
//! from where the records keep it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use slates_db::catalog::{RepositoryId, VolumeId as DbVolumeId};
use slates_machine::{Derived, derived};
use slates_merge::engine::Green;
use slates_store::owner::{MadeTexts, OwnerError, StoreHandle};
use slates_store::store::{FallbackText, PIECE_BYTES, PlannedText, StoreError, TextReadPlan};
use slates_svn::index::{Action, ChangedPath, ContentIdentity, Index, NodeKind};
use slates_svn::migration::{Repository as SvnRecords, TextReading, TextSource};

use crate::state::ShardState;
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, HelperCancelGuard, InFlightBatchGuard, ParallelReadBudget, ParallelReadError,
  ParallelReadOptions, ShardBudgetGuard, VerifiedBatch, execute_verified_plan,
};

/// Counter: head texts the green holds by path (S4 c1).
pub(crate) const HELD: &str = "vcs_store.svn_texts.held";
/// Counter: holds or releases the green's table refused (its room, no file at the path): the text is read from the
/// records.
pub(crate) const REFUSED: &str = "vcs_store.svn_texts.refused";

/// Shape: what one entry of the green's held table holds, for its room: the identity, the block's index and the count,
/// and a map node's three words.
const ENTRY_BYTES: u64 =
  (size_of::<ContentIdentity>() + 2 * size_of::<u64>() + 3 * size_of::<usize>()) as u64;

/// One retained historical base-text piece in [`Pieces::cached`], stamped for LRU eviction.
#[derive(Debug)]
struct CachedPiece {
  /// The cached text bytes starting at the map key's offset.
  bytes: Vec<u8>,
  /// Monotonic insertion tick for O(log N) LRU eviction.
  tick: u64,
}

/// Text pieces read through the node's changeset store for drives waiting on them (C2 stage B part 2; module docs,
/// "Reading"): active reader holds live in `pinned` (counted by [`Pieces::len`]), while recently released and
/// directory-prefetched non-HEAD base texts live in bounded LRU `cached`. Every cached byte and active double-buffered
/// prefetch reservation (`inflight_bytes`) is charged to `state.store.budget` via `charge_retention` /
/// `credit_retention`, bounded by `min(cache_budget_room(budget), piece_cache_ceiling - inflight_bytes)` (after
/// `content_holder::charge_held`, collapsing to 0 under a pressure hold with zero `budget.admittable()` room) on
/// insert/demote and prefetch planning, evicted on mapped-budget misses by [`evict_cached_for`] before growing from the
/// shared pool for bounded volume admission, clone, restore, or resize reservations, and reclaimed back to 0 by
/// [`reclaim_if_idle`] once an `svn://`, DAV, `svn+ssh`, or `svn_export` read finishes or drops with no active pinned
/// reader and no in-flight double-buffered prefetch (`inflight_bytes == 0`) on the shard.
#[derive(Debug, Default)]
pub(crate) struct Pieces {
  /// Pieces pinned by an active waiting reader (`FetchedPiece`), keyed by `(identity, offset)`.
  pinned: BTreeMap<(ContentIdentity, u64), (Vec<u8>, usize)>,
  /// Bounded LRU pool of retained/prefetched historical base texts, keyed by `(identity, offset)`.
  cached: BTreeMap<(ContentIdentity, u64), CachedPiece>,
  /// Eviction order `(tick, identity, offset)` matching `cached`.
  lru: BTreeSet<(u64, ContentIdentity, u64)>,
  /// Total payload bytes currently retained in `cached` (charged to `ShardBudget`).
  cached_bytes: u64,
  /// Bytes currently reserved in `ShardBudget` for in-flight or ready double-buffered prefetches.
  inflight_bytes: u64,
  /// Monotonic tick counter for LRU ordering.
  tick: u64,
}

impl Pieces {
  /// How many pieces are actively pinned by waiting readers (`svn_pieces_held`).
  #[cfg(test)]
  pub(crate) fn len(&self) -> usize {
    self.pinned.len()
  }

  /// Payload bytes currently retained in `cached`.
  #[cfg(test)]
  pub(crate) fn cached_bytes(&self) -> u64 {
    self.cached_bytes
  }

  /// Bytes currently reserved for in-flight or ready double-buffered prefetches.
  #[cfg(test)]
  pub(crate) fn inflight_bytes(&self) -> u64 {
    self.inflight_bytes
  }

  /// Whether no waiting reader currently holds a pinned piece on this shard.
  fn pinned_is_empty(&self) -> bool {
    self.pinned.is_empty()
  }

  /// The piece of `identity` holding `offset`, from `offset` on, checking pinned holds then the
  /// bounded base-text cache.
  pub(super) fn at(&self, identity: &ContentIdentity, offset: u64) -> Option<&[u8]> {
    lookup_piece_in(&self.pinned, identity, offset, |(bytes, _)| {
      bytes.as_slice()
    })
    .or_else(|| {
      lookup_piece_in(&self.cached, identity, offset, |entry| {
        entry.bytes.as_slice()
      })
    })
  }

  /// Whether `identity` at offset 0 is already resident in `pinned` or `cached`.
  fn holds_start(&self, identity: &ContentIdentity) -> bool {
    self.pinned.contains_key(&(*identity, 0)) || self.cached.contains_key(&(*identity, 0))
  }

  /// Promotes an exact cached `(identity, offset)` piece into `pinned` if present, crediting its
  /// retention charge back to `budget` and avoiding a store round-trip.
  fn promote_cached(
    &mut self,
    budget: &mut slates_mem::budget::ShardBudget,
    identity: ContentIdentity,
    offset: u64,
  ) -> bool {
    let key = (identity, offset);
    let Some(entry) = self.cached.remove(&key) else {
      return false;
    };
    self.lru.remove(&(entry.tick, identity, offset));
    self.credit_bytes(budget, u64::try_from(entry.bytes.len()).unwrap_or(u64::MAX));
    self.pin(key, entry.bytes);
    true
  }

  /// Pins `bytes` at `key` for one waiting reader.
  fn pin(&mut self, key: (ContentIdentity, u64), bytes: Vec<u8>) {
    let held = self.pinned.entry(key).or_insert((bytes, 0));
    held.1 = held.1.saturating_add(1);
  }

  /// Total `ShardBudget` bytes available to `cached` if all current cached entries were evicted
  /// (exact unpromised headroom plus `self.cached_bytes`, excluding other committed bytes and
  /// `self.inflight_bytes`).
  fn cache_budget_room(&self, budget: &slates_mem::budget::ShardBudget) -> u64 {
    let other_committed = budget.committed().saturating_sub(self.cached_bytes);
    budget
      .capacity()
      .saturating_sub(other_committed)
      .saturating_sub(budget.headroom())
      .saturating_sub(budget.hold())
  }

  /// Retains `bytes` at `key` inside the bounded LRU cache charged to `budget` under
  /// `min(cache_budget_room(budget), region_cap - inflight_bytes)` (draining `cached` and refusing
  /// whenever `budget` is under a pressure hold with zero `admittable()` room), evicting oldest
  /// entries first and dropping `bytes` if it exceeds the live cap or `charge_retention` refuses
  /// it. Returns whether `bytes` was cached.
  fn insert_cached(
    &mut self,
    budget: &mut slates_mem::budget::ShardBudget,
    key: (ContentIdentity, u64),
    bytes: Vec<u8>,
    region_cap: u64,
  ) -> bool {
    if budget.hold() > 0 && budget.admittable() == 0 {
      self.evict_to(budget, 0);
      return false;
    }
    if let Some(old) = self.cached.remove(&key) {
      self.lru.remove(&(old.tick, key.0, key.1));
      self.credit_bytes(budget, u64::try_from(old.bytes.len()).unwrap_or(u64::MAX));
    }
    let available_region = region_cap.saturating_sub(self.inflight_bytes);
    let cap = self.cache_budget_room(budget).min(available_region);
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size == 0 || size > cap {
      self.evict_to(budget, cap);
      return false;
    }
    self.evict_to(budget, cap.saturating_sub(size));
    if budget.charge_retention(size).is_err() {
      return false;
    }
    self.tick = self.tick.saturating_add(1);
    let tick = self.tick;
    self.cached.insert(key, CachedPiece { bytes, tick });
    self.lru.insert((tick, key.0, key.1));
    self.cached_bytes = self.cached_bytes.saturating_add(size);
    true
  }

  /// Reserves `bytes` in `budget` for a 1-deep double-buffered prefetch within `region_cap`,
  /// verifying that `bytes` fits in both `region_cap - inflight_bytes` and live `ShardBudget` room
  /// before evicting oldest consumed entries from `cached`, so a refused reservation never
  /// destructively evicts live cache and `cached_bytes + inflight_bytes <= region_cap` holds.
  fn reserve_inflight(
    &mut self,
    budget: &mut slates_mem::budget::ShardBudget,
    bytes: u64,
    region_cap: u64,
  ) -> bool {
    let ceiling = region_cap.saturating_sub(self.inflight_bytes);
    let total_budget = self.cache_budget_room(budget);
    if (budget.hold() > 0 && budget.admittable() == 0)
      || bytes == 0
      || bytes > ceiling
      || bytes > total_budget
    {
      return false;
    }
    let target = ceiling
      .saturating_sub(bytes)
      .min(total_budget.saturating_sub(bytes));
    self.evict_to(budget, target);
    if bytes > budget.admittable() || budget.charge_retention(bytes).is_err() {
      return false;
    }
    self.inflight_bytes = self.inflight_bytes.saturating_add(bytes);
    true
  }

  /// Reserves `bytes` in `budget` for an active parallel wire batch (`loaded` / `wire_slabs`),
  /// evicting `cached` entries if needed while strictly respecting `ShardBudget` and pressure holds.
  fn reserve_active_batch(
    &mut self,
    budget: &mut slates_mem::budget::ShardBudget,
    bytes: u64,
  ) -> bool {
    if (budget.hold() > 0 && budget.admittable() == 0) || bytes == 0 {
      return bytes == 0;
    }
    let total_budget = self.cache_budget_room(budget);
    if bytes > total_budget {
      return false;
    }
    self.evict_to(budget, total_budget.saturating_sub(bytes));
    if bytes > budget.admittable() || budget.charge_retention(bytes).is_err() {
      return false;
    }
    self.inflight_bytes = self.inflight_bytes.saturating_add(bytes);
    true
  }

  /// Releases `bytes` of in-flight double-buffered prefetch reservation back to `budget`.
  fn release_inflight(&mut self, budget: &mut slates_mem::budget::ShardBudget, bytes: u64) {
    let released = bytes.min(self.inflight_bytes);
    self.inflight_bytes = self.inflight_bytes.saturating_sub(released);
    if released > 0 {
      budget.credit_retention(released);
    }
  }

  /// Evicts oldest cached entries until `cached_bytes <= target`, crediting every evicted byte
  /// back to `budget`.
  fn evict_to(&mut self, budget: &mut slates_mem::budget::ShardBudget, target: u64) {
    while self.cached_bytes > target {
      let Some((tick, identity, offset)) = self.lru.pop_first() else {
        self.cached.clear();
        self.credit_bytes(budget, self.cached_bytes);
        break;
      };
      let matches_tick = self
        .cached
        .get(&(identity, offset))
        .is_some_and(|entry| entry.tick == tick);
      if !matches_tick {
        continue;
      }
      if let Some(removed) = self.cached.remove(&(identity, offset)) {
        self.credit_bytes(
          budget,
          u64::try_from(removed.bytes.len()).unwrap_or(u64::MAX),
        );
      }
    }
  }

  /// Credits up to `self.cached_bytes` back to `budget` and decrements `self.cached_bytes`.
  fn credit_bytes(&mut self, budget: &mut slates_mem::budget::ShardBudget, bytes: u64) {
    let credited = bytes.min(self.cached_bytes);
    self.cached_bytes = self.cached_bytes.saturating_sub(credited);
    if credited > 0 {
      budget.credit_retention(credited);
    }
  }
}

/// Looks up the latest entry for `identity` starting at or before `offset` in `map` and returns the
/// non-empty tail starting at `offset`.
fn lookup_piece_in<'a, V>(
  map: &'a BTreeMap<(ContentIdentity, u64), V>,
  identity: &ContentIdentity,
  offset: u64,
  bytes_of: impl FnOnce(&'a V) -> &'a [u8],
) -> Option<&'a [u8]> {
  let ((_, start), value) = map
    .range(..=(*identity, offset))
    .next_back()
    .filter(|((text, _), _)| text == identity)?;
  let skip = usize::try_from(offset.checked_sub(*start)?).ok()?;
  bytes_of(value).get(skip..).filter(|rest| !rest.is_empty())
}

/// Derived byte ceiling for the bounded LRU base-text cache (`Pieces::cached`, R3): the largest
/// of one client window of shard copy slices (`copy_slice_bytes × region.slots`), one IPC slab
/// region (`region.total_bytes()`), and double-buffered large-class slabs
/// (`large_class_bytes × PREFETCH_BUFFERS`), while staying strictly bounded by
/// [`Pieces::cache_budget_room`] and reclaimed to 0 on idle.
fn piece_cache_ceiling(state: &ShardState) -> u64 {
  let region = u64::try_from(state.config.region.total_bytes()).unwrap_or(u64::MAX);
  let window = state
    .config
    .copy_slice_bytes()
    .saturating_mul(u64::from(state.config.region.slots.max(1)));
  let double_slab = state
    .config
    .large_class_bytes
    .saturating_mul(PREFETCH_BUFFERS);
  window.max(region).max(double_slab)
}

/// Derived byte ceiling for the bounded LRU base-text cache (`Pieces::cached`, R3): capped by both
/// reusable shard budget room ([`Pieces::cache_budget_room`], after charging held image frees via
/// `content_holder::charge_held`) and [`piece_cache_ceiling`] less live `inflight_bytes`,
/// collapsing to 0 under a pressure hold with zero `budget.admittable()` room.
fn piece_cache_cap(state: &mut ShardState) -> u64 {
  crate::content_holder::charge_held(state);
  let budget = &state.store.budget;
  if budget.hold() > 0 && budget.admittable() == 0 {
    return 0;
  }
  let available_region =
    piece_cache_ceiling(state).saturating_sub(state.vcs_stores.svn_pieces.inflight_bytes);
  state
    .vcs_stores
    .svn_pieces
    .cache_budget_room(budget)
    .min(available_region)
}

/// Clears [`Pieces::cached`] and credits its full retention charge back to `state.store.budget`
/// when no waiting reader currently holds a pinned piece or an in-flight double-buffered prefetch
/// on this shard.
pub(crate) fn reclaim_if_idle(state: &mut ShardState) {
  if state.vcs_stores.svn_pieces.pinned_is_empty()
    && state.vcs_stores.svn_pieces.inflight_bytes == 0
    && state.vcs_stores.svn_pieces.cached_bytes > 0
  {
    let ShardState {
      store, vcs_stores, ..
    } = state;
    vcs_stores.svn_pieces.evict_to(&mut store.budget, 0);
  }
}

/// Evicts purely unpinned [`Pieces::cached`] entries (never touching [`Pieces::pinned`]) to free
/// at least the shard budget deficit for a `needed_bytes` reservation, returning the bytes
/// credited back to `store.budget`. Called on mapped-budget misses before growing from the shared
/// pool so speculative base-text caching never starves bounded volume admission, clone, restore,
/// or resize reservations.
pub(crate) fn evict_cached_for(
  store: &mut slates_vfs::volume::Store,
  vcs_stores: &mut crate::vcs_store::VcsStores,
  needed_bytes: u64,
) -> u64 {
  let before = vcs_stores.svn_pieces.cached_bytes;
  if before == 0 {
    return 0;
  }
  let deficit = store.budget.deficit(needed_bytes);
  if deficit == 0 {
    return 0;
  }
  let target = before.saturating_sub(deficit);
  vcs_stores.svn_pieces.evict_to(&mut store.budget, target);
  before.saturating_sub(vcs_stores.svn_pieces.cached_bytes)
}

/// Counter: a text piece a waiting drive read through the node's changeset store (C2 stage B part 2). Format: a counter
/// name in the status report.
pub(crate) const PIECE_FETCHED: &str = "vcs_store.svn_texts.piece_fetched";
/// Counter: a piece the node's store could not give (no store, its owner gone, no such text): the waiting drive's
/// connection ends. Format: a counter name.
pub(crate) const PIECE_UNFETCHED: &str = "vcs_store.svn_texts.piece_unfetched";
/// Counter: a waiting drive served directly from the bounded base-text cache without a store
/// round-trip. Format: a counter name in the status report.
pub(crate) const PIECE_CACHE_HITS: &str = "vcs_store.svn_texts.piece_cache_hits";
/// Counter: non-HEAD historical base texts loaded in a single directory batch prefetch. Format: a
/// counter name in the status report.
pub(crate) const BASE_PREFETCHED: &str = "vcs_store.svn_texts.base_prefetched";
/// Counter: double-buffered async prefetch batches harvested into [`Pieces::cached`] after
/// overlapping `StoreOwner` I/O concurrently with current-batch `receive_paced` and TCP writes.
/// Format: a counter name in the status report.
pub(crate) const PREFETCH_OVERLAP_HITS: &str = "vcs_store.svn_texts.prefetch_overlap_hits";
/// Counter: verified Subversion text bytes loaded through [`StoreHandle::plan_texts`] and
/// [`execute_verified_plan`] (`W13.2-D2`). Format: a counter name in the status report.
pub(crate) const PLAN_TEXTS_PARALLEL_BYTES: &str = "vcs.svn.texts.plan_texts_parallel_bytes";

/// Shape: 1-deep double-buffered prefetch holds at most two half-ceiling batches concurrently
/// (one active batch in [`Pieces::cached`] plus one in-flight next batch reserved from
/// `StoreOwner`), so active plus in-flight memory never exceeds [`piece_cache_ceiling`].
pub(crate) const PREFETCH_BUFFERS: u64 = 2;

/// Typed refusal returned by [`read_planned_texts`] (`W13.2-D2`).
#[derive(Debug)]
pub(crate) enum PlannedTextsError {
  /// One or more requested identities were absent from the repository's `T` table
  /// (`TextReadPlan::missing` non-empty; never silently skipped).
  Missing {
    /// Number of absent text identities reported by [`StoreHandle::plan_texts`].
    count: usize,
  },
  /// Extracted text bytes failed whole-text 256-bit plain BLAKE3 authentication against their
  /// requested [`ContentIdentity`] (`never-trade-functionality`).
  CorruptText {
    /// Identity whose extracted bytes failed BLAKE3 verification.
    identity: ContentIdentity,
  },
  /// Total planned or fallback text bytes exceeded the caller's admitted `max_bytes` cap.
  PastCap,
  /// Store owner rejected planning or fallback reading, or was busy/gone.
  Owner(OwnerError),
  /// Store extent verification, scatter bounds validation, or positional `pread` failed.
  Store(StoreError),
}

/// Shape: leading bytes of a 32-byte content identity formatted in diagnostic messages.
const DISPLAY_ID_PREFIX_BYTES: usize = 4;

impl core::fmt::Display for PlannedTextsError {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    match self {
      Self::Missing { count } => write!(f, "plan_texts reported {count} missing text(s)"),
      Self::CorruptText { identity } => write!(
        f,
        "text failed plain BLAKE3 verification: {:02x?}",
        identity.get(..DISPLAY_ID_PREFIX_BYTES).unwrap_or_default()
      ),
      Self::PastCap => write!(f, "planned texts exceeded batch byte cap"),
      Self::Owner(error) => write!(f, "store owner error: {error}"),
      Self::Store(error) => write!(f, "store read error: {error}"),
    }
  }
}

/// Verified texts returned by [`read_planned_texts`] in exact input order alongside non-vacuity
/// parallel read accounting.
pub(crate) struct PlannedTexts {
  /// Verified text bytes in exact input-slice order.
  pub(crate) texts: Vec<Vec<u8>>,
  /// Verified bytes served through [`execute_verified_plan`] (`0` on `OverBudget` or
  /// fallback-only batches).
  #[cfg(test)]
  pub(crate) parallel_bytes: u64,
}

/// One extracted fast-path text awaiting whole-text plain BLAKE3 verification.
struct UnverifiedFastText {
  input_index: usize,
  identity: ContentIdentity,
  bytes: Vec<u8>,
}

/// Byte-balanced bucket of [`UnverifiedFastText`] entries dispatched to one `BulkPool` helper.
///
/// Field declaration order is load-bearing for `Drop`: `entries` frees its heap buffers strictly
/// before `cancel` decrements `in_flight`.
struct VerifyBucketTask {
  entries: Vec<UnverifiedFastText>,
  cancel: HelperCancelGuard,
}

/// One verified fast-path text paired with its caller input-slice index.
type IndexedText = (usize, Vec<u8>);

/// Outcome of verifying one [`VerifyBucketTask`] on a `BulkPool` helper.
enum VerifyBucketOutcome {
  /// All entries matched their expected plain 256-bit BLAKE3 identities.
  Ok(Vec<IndexedText>),
  /// First entry whose extracted bytes disagreed with its requested BLAKE3 identity.
  Corrupt(ContentIdentity),
  /// Coordinator cancelled this batch before verification finished.
  Cancelled,
}

/// Output returned from a `BulkPool` plain BLAKE3 verification helper.
///
/// Field declaration order is load-bearing for `Drop`: `outcome` frees its heap buffers strictly
/// before `_cancel` decrements `in_flight`.
struct VerifyBucketOutput {
  outcome: VerifyBucketOutcome,
  _cancel: HelperCancelGuard,
}

/// Derived single-core plain BLAKE3 offload threshold for [`read_planned_texts`] (R3):
/// `min(DaemonConfig::archive_slice_bytes, PIECE_BYTES)` on a live shard (or `PIECE_BYTES`
/// off-shard), offloading batches larger than one store verification block or half a shard BLAKE3
/// quantum onto `BulkPool` while keeping tiny batches inline with zero dispatch overhead.
fn derived_blake3_offload_threshold() -> Derived<u64> {
  let piece_u64 = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
  let quantum_slice = crate::state::with_state(|state| state.config.archive_slice_bytes())
    .unwrap_or(piece_u64)
    .max(1);
  derived!(
    quantum_slice.min(piece_u64),
    "min(DaemonConfig::archive_slice_bytes, slates_store::store::PIECE_BYTES)",
    [
      "DaemonConfig::archive_slice_bytes",
      "slates_store::store::PIECE_BYTES",
    ]
  )
}

/// Derived off-shard peak RAM cap for [`execute_verified_plan`] when called without an installed
/// `ShardState`: `max_bytes * PREFETCH_BUFFERS` (slabs + scattered per-text outputs) plus per-worker
/// non-tight extent alignment slack (`large::floor * INBOX_SLOTS * max(1, workers)`), R3.
fn derived_off_shard_read_cap(max_bytes: u64) -> Derived<u64> {
  let workers = crate::bulk_pool::worker_count().max(1);
  let extent_slack = u64::try_from(
    slates_mem::large::floor()
      .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
      .saturating_mul(workers),
  )
  .unwrap_or(u64::MAX);
  derived!(
    max_bytes
      .saturating_mul(PREFETCH_BUFFERS)
      .saturating_add(extent_slack),
    "max_bytes * PREFETCH_BUFFERS + slates_mem::large::floor * bulk_pool::INBOX_SLOTS * max(1, workers)",
    [
      "max_bytes",
      "PREFETCH_BUFFERS",
      "slates_mem::large::floor",
      "bulk_pool::INBOX_SLOTS",
      "bulk_pool::worker_count",
    ]
  )
}

/// Selects [`ParallelReadBudget::Shard`] on an active shard thread and
/// [`ParallelReadBudget::Cap`] off-shard so tests without installed `ShardState` still enforce a
/// derived peak memory cap.
fn planned_read_budget(max_bytes: u64) -> ParallelReadBudget {
  if crate::state::has_state() {
    ParallelReadBudget::Shard
  } else {
    ParallelReadBudget::Cap(derived_off_shard_read_cap(max_bytes).get())
  }
}

/// Whether `error` is an OS-level `DiskError::Io` (for example `EMFILE` / `ENFILE` descriptor
/// exhaustion on `dup` or a transient OS read refusal) rather than on-disk corruption
/// (`LogError::Corrupt`, `DiskError::Corrupt`, `DiskError::ShortRead`, or structural log errors).
fn is_transient_disk_io(error: &slates_store::log::LogError) -> bool {
  let slates_store::log::LogError::Disk(disk_error) = error else {
    return false;
  };
  std::error::Error::source(disk_error)
    .and_then(|source| source.downcast_ref::<std::io::Error>())
    .is_some()
}

/// Whether a [`StoreError`] from `plan_texts`, `execute_verified_plan`, or verified-batch scatter
/// reflects transient resource pressure (exhausted descriptors on `dup`, exhausted cancel slots,
/// or slab/plan memory sizing) rather than missing or corrupt data. Falling back to
/// [`StoreHandle::texts`] is sound because the store owner reuses its already open log descriptor
/// and cryptographically verifies every returned text.
fn is_transient_parallel_store_error(error: &StoreError) -> bool {
  match error {
    StoreError::Sizing(_) => true,
    StoreError::Log(log_error) => is_transient_disk_io(log_error),
    _ => false,
  }
}

/// Whether a [`ParallelReadError`] from [`execute_verified_plan`] should fall back cleanly to
/// [`StoreHandle::texts`] instead of failing the batch (never true for corruption, `BadRow`,
/// `OwnerError::Gone`, or missing texts).
fn is_transient_parallel_read_error(error: &ParallelReadError) -> bool {
  match error {
    ParallelReadError::OverBudget { .. } => true,
    ParallelReadError::Store(store_error)
    | ParallelReadError::Owner(OwnerError::Store(store_error)) => {
      is_transient_parallel_store_error(store_error)
    }
    ParallelReadError::Owner(_) => false,
  }
}

/// Maps non-fallback [`ParallelReadError`] variants into typed [`PlannedTextsError`].
fn map_parallel_read_error(error: ParallelReadError) -> PlannedTextsError {
  match error {
    ParallelReadError::Owner(owner) => PlannedTextsError::Owner(owner),
    ParallelReadError::Store(store) => PlannedTextsError::Store(store),
    ParallelReadError::OverBudget { .. } => PlannedTextsError::PastCap,
  }
}

/// One-shot test faults for [`read_planned_texts`] transient-resource vs corruption boundaries.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestPlannedFault {
  /// Inject `Owner(Store(Log(Disk(Io { op: "duplicate", EMFILE }))))` on `plan_texts_on_owner`.
  PlanDuplicateEmfile,
  /// Inject `Store(Log(Disk(Io { op: "duplicate", EMFILE })))` on `execute_verified_plan`.
  ExecuteDuplicateEmfile,
  /// Inject `Store(Sizing("parallel read cancel slots exhausted"))` on `execute_verified_plan`.
  ExecuteCancelSlotsExhausted,
  /// Inject `Store(Log(Disk(Corrupt)))` on `execute_verified_plan` (must NOT fall back).
  ExecuteDiskCorrupt,
  /// Inject `Store(Log(Disk(ShortRead)))` on `execute_verified_plan` (must NOT fall back).
  ExecuteDiskShortRead,
}

#[cfg(test)]
thread_local! {
  /// Thread-local one-shot fault injector for F1 regression tests (cleared immediately on take).
  static TEST_PLANNED_FAULT: core::cell::Cell<Option<TestPlannedFault>> =
    const { core::cell::Cell::new(None) };
}

#[cfg(test)]
fn make_emfile_io_error() -> std::io::Error {
  #[cfg(unix)]
  {
    std::io::Error::from_raw_os_error(libc::EMFILE)
  }
  #[cfg(not(unix))]
  {
    std::io::Error::other("too many open files")
  }
}

#[cfg(test)]
fn take_test_plan_fault() -> Option<PlannedTextsError> {
  TEST_PLANNED_FAULT.with(|cell| {
    if cell.get() != Some(TestPlannedFault::PlanDuplicateEmfile) {
      return None;
    }
    cell.set(None);
    Some(PlannedTextsError::Owner(OwnerError::Store(
      StoreError::Log(slates_store::log::LogError::Disk(
        hyper_block::DiskError::Io {
          op: "duplicate",
          path: std::path::PathBuf::from(slates_store::store::LOG_FILE),
          source: make_emfile_io_error(),
        },
      )),
    )))
  })
}

#[cfg(test)]
fn take_test_execute_fault() -> Option<ParallelReadError> {
  TEST_PLANNED_FAULT.with(|cell| {
    let fault = match cell.get()? {
      TestPlannedFault::PlanDuplicateEmfile => return None,
      TestPlannedFault::ExecuteDuplicateEmfile => ParallelReadError::Store(StoreError::Log(
        slates_store::log::LogError::Disk(hyper_block::DiskError::Io {
          op: "duplicate",
          path: std::path::PathBuf::from(slates_store::store::LOG_FILE),
          source: make_emfile_io_error(),
        }),
      )),
      TestPlannedFault::ExecuteCancelSlotsExhausted => {
        ParallelReadError::Store(StoreError::Sizing("parallel read cancel slots exhausted"))
      }
      TestPlannedFault::ExecuteDiskCorrupt => ParallelReadError::Store(StoreError::Log(
        slates_store::log::LogError::Disk(hyper_block::DiskError::Corrupt {
          path: std::path::PathBuf::from(slates_store::store::LOG_FILE),
          what: "injected disk corrupt",
        }),
      )),
      TestPlannedFault::ExecuteDiskShortRead => ParallelReadError::Store(StoreError::Log(
        slates_store::log::LogError::Disk(hyper_block::DiskError::ShortRead {
          path: std::path::PathBuf::from(slates_store::store::LOG_FILE),
          offset: 0,
          missing: PIECE_BYTES,
        }),
      )),
    };
    cell.set(None);
    Some(fault)
  })
}

/// Plans `identities` on `disk` (`StoreHandle::plan_texts`), retrying on `OwnerError::Busy` iff
/// `retry_busy` is true.
async fn plan_texts_on_owner(
  disk: &StoreHandle,
  from: u128,
  identities: &[ContentIdentity],
  retry_busy: bool,
) -> Result<TextReadPlan, PlannedTextsError> {
  #[cfg(test)]
  if let Some(error) = take_test_plan_fault() {
    return Err(error);
  }
  loop {
    match disk.plan_texts(from, identities.to_vec()).await {
      Ok(plan) => return Ok(plan),
      Err(OwnerError::Busy) if retry_busy => slates_rt::futures::yield_now().await,
      Err(error) => return Err(PlannedTextsError::Owner(error)),
    }
  }
}

/// Executes a serial `StoreHandle::texts` fallback batch (used for [`TextReadPlan::fallback`] or
/// transient non-corruption resource shortages in the parallel read path — never for missing or
/// corrupt data), retrying `OwnerError::Busy` iff `retry_busy` is true.
async fn fetch_serial_texts(
  disk: &StoreHandle,
  from: u128,
  identities: &[ContentIdentity],
  max_bytes: u64,
  retry_busy: bool,
) -> Result<Vec<Vec<u8>>, PlannedTextsError> {
  let made = loop {
    match disk.texts(from, identities.to_vec(), max_bytes).await {
      Ok(made) => break made,
      Err(OwnerError::Busy) if retry_busy => slates_rt::futures::yield_now().await,
      Err(error) => return Err(PlannedTextsError::Owner(error)),
    }
  };
  match made {
    MadeTexts::Made(texts) if texts.len() == identities.len() => Ok(texts),
    MadeTexts::Made(_) => Err(PlannedTextsError::Store(StoreError::BadRow)),
    MadeTexts::Past => Err(PlannedTextsError::PastCap),
    MadeTexts::Missing => Err(PlannedTextsError::Missing { count: 1 }),
  }
}

/// Scatters verified bytes from `batch` (`inline` + `slabs`) directly into per-entry `Vec<u8>`
/// buffers without allocating an intermediate contiguous `FlatChunks` buffer, failing closed on
/// any out-of-bounds, overlapping, or underfilled span.
fn scatter_verified_batch(
  mut batch: VerifiedBatch,
  fast_entries: &[PlannedText],
) -> Result<Vec<UnverifiedFastText>, StoreError> {
  if batch.span_ranges.len() != fast_entries.len() {
    return Err(StoreError::BadRow);
  }
  let count = fast_entries.len();
  let mut buffers: Vec<Vec<u8>> = Vec::new();
  buffers
    .try_reserve_exact(count)
    .map_err(|_| StoreError::Sizing("planned text buffers past memory"))?;
  buffers.resize_with(count, Vec::new);
  let mut filled: Vec<usize> = Vec::new();
  filled
    .try_reserve_exact(count)
    .map_err(|_| StoreError::Sizing("planned text fill counts past memory"))?;
  filled.resize(count, 0);

  let span_ranges = core::mem::take(&mut batch.span_ranges);
  for span in core::mem::take(&mut batch.inline) {
    adopt_inline_span(&mut buffers, &mut filled, &span_ranges, fast_entries, span)?;
  }
  for slab in core::mem::take(&mut batch.slabs) {
    scatter_slab_copies(&mut buffers, &mut filled, &span_ranges, fast_entries, &slab)?;
  }
  drop(batch);
  assemble_unverified_entries(fast_entries, buffers, filled)
}

/// Moves or copies one staged [`slates_store::verify::InlineSpan`] into its target buffer.
fn adopt_inline_span(
  buffers: &mut [Vec<u8>],
  filled: &mut [usize],
  span_ranges: &[core::ops::Range<u32>],
  fast_entries: &[PlannedText],
  span: slates_store::verify::InlineSpan,
) -> Result<(), StoreError> {
  let (span_start, span_len) = span_bounds(span_ranges, fast_entries, span.span_index)?;
  let rel_start = span
    .flat_offset
    .checked_sub(span_start)
    .ok_or(StoreError::BadRow)?;
  let rel_end = rel_start
    .checked_add(span.bytes.len())
    .ok_or(StoreError::BadRow)?;
  if rel_end > span_len {
    return Err(StoreError::BadRow);
  }
  let slot = buffers.get_mut(span.span_index).ok_or(StoreError::BadRow)?;
  let seen = filled.get_mut(span.span_index).ok_or(StoreError::BadRow)?;
  if rel_start == 0 && span.bytes.len() == span_len && slot.is_empty() && *seen == 0 {
    *slot = span.bytes;
    *seen = span_len;
    return Ok(());
  }
  copy_into_slot(slot, seen, (span_len, rel_start, rel_end), &span.bytes)
}

/// Scatters every [`slates_store::verify::ExtentCopy`] in `slab` into per-text `buffers`.
fn scatter_slab_copies(
  buffers: &mut [Vec<u8>],
  filled: &mut [usize],
  span_ranges: &[core::ops::Range<u32>],
  fast_entries: &[PlannedText],
  slab: &crate::vcs_store::parallel_read::VerifiedSlab,
) -> Result<(), StoreError> {
  for copy in &slab.copies {
    let src_end = copy
      .extent_offset
      .checked_add(copy.len)
      .ok_or(StoreError::BadRow)?;
    let src = slab
      .bytes
      .get(copy.extent_offset..src_end)
      .ok_or(StoreError::BadRow)?;
    let (span_start, span_len) = span_bounds(span_ranges, fast_entries, copy.span_index)?;
    let rel_start = copy
      .flat_offset
      .checked_sub(span_start)
      .ok_or(StoreError::BadRow)?;
    let rel_end = rel_start.checked_add(copy.len).ok_or(StoreError::BadRow)?;
    if rel_end > span_len {
      return Err(StoreError::BadRow);
    }
    let slot = buffers.get_mut(copy.span_index).ok_or(StoreError::BadRow)?;
    let seen = filled.get_mut(copy.span_index).ok_or(StoreError::BadRow)?;
    copy_into_slot(slot, seen, (span_len, rel_start, rel_end), src)?;
  }
  Ok(())
}

/// Validates and returns `(flat_start, expected_len)` for `span_index`.
fn span_bounds(
  span_ranges: &[core::ops::Range<u32>],
  fast_entries: &[PlannedText],
  span_index: usize,
) -> Result<(usize, usize), StoreError> {
  let range = span_ranges.get(span_index).ok_or(StoreError::BadRow)?;
  let entry = fast_entries.get(span_index).ok_or(StoreError::BadRow)?;
  let start = usize::try_from(range.start).map_err(|_| StoreError::BadRow)?;
  let end = usize::try_from(range.end).map_err(|_| StoreError::BadRow)?;
  let expected = usize::try_from(entry.len).map_err(|_| StoreError::BadRow)?;
  if end.checked_sub(start) != Some(expected) {
    return Err(StoreError::BadRow);
  }
  Ok((start, expected))
}

/// Copies `src` into `slot[rel_start..rel_end]`, avoiding pre-zero-fill when `src` fills the whole
/// span in one shot and checking total copied bytes against `span_len`.
fn copy_into_slot(
  slot: &mut Vec<u8>,
  seen: &mut usize,
  (span_len, rel_start, rel_end): (usize, usize, usize),
  src: &[u8],
) -> Result<(), StoreError> {
  if rel_start == 0 && src.len() == span_len && slot.is_empty() && *seen == 0 {
    slot
      .try_reserve_exact(span_len)
      .map_err(|_| StoreError::Sizing("planned text buffer past memory"))?;
    slot.extend_from_slice(src);
    *seen = span_len;
    return Ok(());
  }
  if slot.is_empty() {
    slot
      .try_reserve_exact(span_len)
      .map_err(|_| StoreError::Sizing("planned text buffer past memory"))?;
    slot.resize(span_len, 0);
  }
  let dst = slot.get_mut(rel_start..rel_end).ok_or(StoreError::BadRow)?;
  dst.copy_from_slice(src);
  let next_seen = seen.checked_add(src.len()).ok_or(StoreError::BadRow)?;
  if next_seen > span_len {
    return Err(StoreError::BadRow);
  }
  *seen = next_seen;
  Ok(())
}

/// Confirms every scattered fast-path buffer matches its exact planned length and packages it for
/// BLAKE3 identity verification.
fn assemble_unverified_entries(
  fast_entries: &[PlannedText],
  buffers: Vec<Vec<u8>>,
  filled: Vec<usize>,
) -> Result<Vec<UnverifiedFastText>, StoreError> {
  let mut out = Vec::new();
  out
    .try_reserve_exact(fast_entries.len())
    .map_err(|_| StoreError::Sizing("planned text entries past memory"))?;
  for ((entry, bytes), seen) in fast_entries.iter().zip(buffers).zip(filled) {
    let expected = usize::try_from(entry.len).map_err(|_| StoreError::BadRow)?;
    if bytes.len() != expected || seen != expected {
      return Err(StoreError::BadRow);
    }
    out.push(UnverifiedFastText {
      input_index: entry.input_index,
      identity: entry.identity,
      bytes,
    });
  }
  Ok(out)
}

/// Computes plain 256-bit BLAKE3 over `bytes` in [`PIECE_BYTES`] chunks, checking `is_cancelled`
/// before every chunk so helpers abort promptly on `ClientGone`. Returns `None` if cancelled, or
/// `Some(matches)` with whether the digest matched `expected`.
fn verify_bytes_cancellable(
  bytes: &[u8],
  expected: &ContentIdentity,
  mut is_cancelled: impl FnMut() -> bool,
) -> Option<bool> {
  if bytes.len() <= PIECE_BYTES {
    return (!is_cancelled()).then(|| *blake3::hash(bytes).as_bytes() == *expected);
  }
  let mut hasher = blake3::Hasher::new();
  for chunk in bytes.chunks(PIECE_BYTES) {
    if is_cancelled() {
      return None;
    }
    hasher.update(chunk);
  }
  Some(*hasher.finalize().as_bytes() == *expected)
}

/// Worker function executed on `BulkPool` helpers to verify one byte-balanced bucket of extracted
/// texts against their requested plain 256-bit BLAKE3 identities.
fn run_verify_bucket_task(task: VerifyBucketTask) -> VerifyBucketOutput {
  let VerifyBucketTask { entries, cancel } = task;
  let mut verified = Vec::with_capacity(entries.len());
  for entry in entries {
    match verify_bytes_cancellable(&entry.bytes, &entry.identity, || cancel.is_cancelled()) {
      Some(true) => verified.push((entry.input_index, entry.bytes)),
      Some(false) => {
        return VerifyBucketOutput {
          outcome: VerifyBucketOutcome::Corrupt(entry.identity),
          _cancel: cancel,
        };
      }
      None => {
        return VerifyBucketOutput {
          outcome: VerifyBucketOutcome::Cancelled,
          _cancel: cancel,
        };
      }
    }
  }
  VerifyBucketOutput {
    outcome: VerifyBucketOutcome::Ok(verified),
    _cancel: cancel,
  }
}

/// Partitions `entries` into at most `target_buckets` contiguous byte-balanced buckets for parallel
/// BLAKE3 verification.
fn partition_verify_buckets(
  entries: Vec<UnverifiedFastText>,
  target_buckets: usize,
  total_bytes: u64,
) -> Vec<Vec<UnverifiedFastText>> {
  let count = entries.len();
  if count == 0 {
    return Vec::new();
  }
  let cap = count.min(target_buckets.max(1));
  let mut remaining_bytes = total_bytes;
  let mut remaining_items = count;
  let mut buckets = Vec::with_capacity(cap);
  let mut current = Vec::new();
  let mut current_bytes = 0u64;
  let mut buckets_left = cap;
  for entry in entries {
    let weight = u64::try_from(entry.bytes.len()).unwrap_or(u64::MAX).max(1);
    let target = if buckets_left <= 1 {
      u64::MAX
    } else {
      let denom = u64::try_from(buckets_left).unwrap_or(1).max(1);
      remaining_bytes.div_ceil(denom)
    };
    current.push(entry);
    current_bytes = current_bytes.saturating_add(weight);
    remaining_bytes = remaining_bytes.saturating_sub(weight);
    remaining_items = remaining_items.saturating_sub(1);
    let must_close = buckets_left > 1 && remaining_items == buckets_left.saturating_sub(1);
    if buckets_left > 1 && (current_bytes >= target || must_close) {
      buckets.push(core::mem::take(&mut current));
      current_bytes = 0;
      buckets_left = buckets_left.saturating_sub(1);
    }
  }
  if !current.is_empty() {
    buckets.push(current);
  }
  buckets
}

/// Verifies every entry in `entries` inline on the calling thread, yielding cooperatively on a
/// shard task when `others_waiting()` or `STEP_QUANTUM_CEILING_NS` is reached (R8, R9).
async fn verify_fast_texts_inline(
  entries: Vec<UnverifiedFastText>,
) -> Result<Vec<IndexedText>, PlannedTextsError> {
  let on_task = slates_rt::futures::current_task().is_some();
  let mut step_start = slates_rt::futures::now_ns();
  let mut verified = Vec::with_capacity(entries.len());
  for entry in entries {
    if !verify_one_entry_inline(&entry, on_task, &mut step_start).await {
      return Err(PlannedTextsError::CorruptText {
        identity: entry.identity,
      });
    }
    verified.push((entry.input_index, entry.bytes));
  }
  Ok(verified)
}

/// Verifies one [`UnverifiedFastText`] inline in [`PIECE_BYTES`] slices with cooperative shard
/// pacing.
async fn verify_one_entry_inline(
  entry: &UnverifiedFastText,
  on_task: bool,
  step_start: &mut u64,
) -> bool {
  if entry.bytes.len() <= PIECE_BYTES {
    let ok = *blake3::hash(&entry.bytes).as_bytes() == entry.identity;
    if on_task {
      maybe_yield_verify_step(step_start).await;
    }
    return ok;
  }
  let mut hasher = blake3::Hasher::new();
  for chunk in entry.bytes.chunks(PIECE_BYTES) {
    hasher.update(chunk);
    if on_task {
      maybe_yield_verify_step(step_start).await;
    }
  }
  *hasher.finalize().as_bytes() == entry.identity
}

/// Cooperatively yields on a shard task during inline BLAKE3 verification when a sibling task
/// waits or `STEP_QUANTUM_CEILING_NS` elapses (R9).
async fn maybe_yield_verify_step(step_start: &mut u64) {
  let elapsed = slates_rt::futures::now_ns().saturating_sub(*step_start);
  if slates_rt::futures::others_waiting() || elapsed >= crate::config::STEP_QUANTUM_CEILING_NS {
    slates_rt::futures::yield_now().await;
    *step_start = slates_rt::futures::now_ns();
  }
}

/// Verifies every extracted fast-path text's 256-bit plain BLAKE3 identity against its requested
/// [`ContentIdentity`], offloading across `BulkPool` when `fast_total` exceeds
/// [`derived_blake3_offload_threshold`] and helpers are live (with `ShardBudgetGuard` +
/// `BatchCancelHandle` cancel safety), or running cooperatively inline below threshold / on
/// 0-worker hosts / under tight shard budget (R8, R9).
async fn verify_fast_texts(
  entries: Vec<UnverifiedFastText>,
  fast_total: u64,
  budget: ParallelReadBudget,
) -> Result<Vec<IndexedText>, PlannedTextsError> {
  if entries.is_empty() {
    return Ok(Vec::new());
  }
  let workers = crate::bulk_pool::batch_worker_slots();
  let threshold = derived_blake3_offload_threshold().get();
  if workers == 0 || fast_total <= threshold {
    return verify_fast_texts_inline(entries).await;
  }
  let Ok(guard) = ShardBudgetGuard::acquire(budget, fast_total) else {
    return verify_fast_texts_inline(entries).await;
  };
  let entry_count = entries.len();
  let buckets = partition_verify_buckets(entries, workers, fast_total);
  let Ok((cancel_handle, mut cancel_guards)) = BatchCancelHandle::claim(buckets.len()) else {
    drop(guard);
    let flat_entries = buckets.into_iter().flatten().collect();
    return verify_fast_texts_inline(flat_entries).await;
  };
  let in_flight = InFlightBatchGuard::new(guard, cancel_handle);
  let mut tasks = Vec::with_capacity(buckets.len());
  for bucket in buckets {
    let cancel = cancel_guards
      .pop()
      .ok_or(PlannedTextsError::Store(StoreError::BadRow))?;
    tasks.push(VerifyBucketTask {
      entries: bucket,
      cancel,
    });
  }
  let results = crate::bulk_pool::run_batch(tasks, run_verify_bucket_task).await;
  collect_verified_buckets(results, entry_count, in_flight)
}

/// Collects parallel BLAKE3 verification outputs, dropping every [`HelperCancelGuard`] strictly
/// before disarming `in_flight` so `ShardBudget` releases cleanly on both success and corruption.
fn collect_verified_buckets(
  results: Vec<VerifyBucketOutput>,
  entry_count: usize,
  in_flight: InFlightBatchGuard,
) -> Result<Vec<IndexedText>, PlannedTextsError> {
  let mut verified = Vec::with_capacity(entry_count);
  let mut first_error: Option<PlannedTextsError> = None;
  for output in results {
    let VerifyBucketOutput { outcome, _cancel } = output;
    if first_error.is_none() {
      match outcome {
        VerifyBucketOutcome::Ok(bucket) => verified.extend(bucket),
        VerifyBucketOutcome::Corrupt(identity) => {
          first_error = Some(PlannedTextsError::CorruptText { identity });
        }
        VerifyBucketOutcome::Cancelled => {
          first_error = Some(PlannedTextsError::Store(StoreError::BadRow));
        }
      }
    }
    drop(_cancel);
  }
  let _budget_guard = in_flight.disarm().map_err(map_parallel_read_error)?;
  if let Some(error) = first_error {
    return Err(error);
  }
  Ok(verified)
}

/// Executes [`TextReadPlan::fast`] via [`execute_verified_plan`] and verifies every extracted text
/// against its requested plain BLAKE3 identity. Returns `Ok(None)` strictly on transient
/// non-corruption resource shortages ([`ParallelReadError::OverBudget`], `StoreError::Sizing`, or
/// OS `DiskError::Io` such as `EMFILE` on `dup`) so the caller falls back cleanly to `disk.texts`
/// without hiding missing or corrupt data.
async fn execute_fast_entries(
  plan: slates_store::verify::VerifiedReadPlan,
  fast_entries: Vec<PlannedText>,
  fast_total: u64,
  budget: ParallelReadBudget,
) -> Result<Option<Vec<IndexedText>>, PlannedTextsError> {
  let extra_flat = plan.total_bytes;
  #[cfg(test)]
  let exec_result = match take_test_execute_fault() {
    Some(error) => Err(error),
    None => execute_verified_plan(plan, ParallelReadOptions::default(), budget, extra_flat).await,
  };
  #[cfg(not(test))]
  let exec_result =
    execute_verified_plan(plan, ParallelReadOptions::default(), budget, extra_flat).await;
  let batch = match exec_result {
    Ok(batch) => batch,
    Err(error) if is_transient_parallel_read_error(&error) => return Ok(None),
    Err(error) => return Err(map_parallel_read_error(error)),
  };
  let unverified = match scatter_verified_batch(batch, &fast_entries) {
    Ok(entries) => entries,
    Err(error) if is_transient_parallel_store_error(&error) => return Ok(None),
    Err(error) => return Err(PlannedTextsError::Store(error)),
  };
  verify_fast_texts(unverified, fast_total, budget)
    .await
    .map(Some)
}

/// Inserts verified `fast_verified` texts and serial `fallback` texts into exact input-index order.
fn assemble_ordered_texts(
  total_len: usize,
  fast_verified: Vec<IndexedText>,
  fallback: &[FallbackText],
  fallback_texts: Vec<Vec<u8>>,
) -> Result<Vec<Vec<u8>>, PlannedTextsError> {
  let mut slots: Vec<Option<Vec<u8>>> = Vec::new();
  slots
    .try_reserve_exact(total_len)
    .map_err(|_| PlannedTextsError::Store(StoreError::Sizing("planned texts past memory")))?;
  slots.resize_with(total_len, || None);
  for (idx, bytes) in fast_verified {
    let slot = slots
      .get_mut(idx)
      .ok_or(PlannedTextsError::Store(StoreError::BadRow))?;
    *slot = Some(bytes);
  }
  for (entry, bytes) in fallback.iter().zip(fallback_texts) {
    let slot = slots
      .get_mut(entry.input_index)
      .ok_or(PlannedTextsError::Store(StoreError::BadRow))?;
    *slot = Some(bytes);
  }
  let mut ordered = Vec::new();
  ordered
    .try_reserve_exact(total_len)
    .map_err(|_| PlannedTextsError::Store(StoreError::Sizing("ordered texts past memory")))?;
  for slot in slots {
    ordered.push(slot.ok_or(PlannedTextsError::Store(StoreError::BadRow))?);
  }
  Ok(ordered)
}

/// Serial `StoreHandle::texts` fallback returning `parallel_bytes == 0` under test builds.
async fn read_serial_fallback(
  disk: &StoreHandle,
  from: u128,
  identities: &[ContentIdentity],
  max_bytes: u64,
  retry_busy: bool,
) -> Result<PlannedTexts, PlannedTextsError> {
  let texts = fetch_serial_texts(disk, from, identities, max_bytes, retry_busy).await?;
  Ok(PlannedTexts {
    texts,
    #[cfg(test)]
    parallel_bytes: 0,
  })
}

/// Executes the fast-path portion of a [`TextReadPlan`] when non-empty.
async fn run_fast_plan(
  fast: slates_store::verify::VerifiedReadPlan,
  fast_entries: Vec<PlannedText>,
  fast_total: u64,
  max_bytes: u64,
) -> Result<Option<Vec<IndexedText>>, PlannedTextsError> {
  if fast_entries.is_empty() {
    return Ok(Some(Vec::new()));
  }
  execute_fast_entries(
    fast,
    fast_entries,
    fast_total,
    planned_read_budget(max_bytes),
  )
  .await
}

/// Reads any deltified / non-`Raw` entries listed in [`TextReadPlan::fallback`] via `disk.texts`.
async fn fetch_plan_fallback(
  disk: &StoreHandle,
  from: u128,
  fallback: &[FallbackText],
  fallback_cap: u64,
  retry_busy: bool,
) -> Result<Vec<Vec<u8>>, PlannedTextsError> {
  if fallback.is_empty() {
    return Ok(Vec::new());
  }
  let fallback_ids: Vec<ContentIdentity> = fallback.iter().map(|entry| entry.identity).collect();
  fetch_serial_texts(disk, from, &fallback_ids, fallback_cap, retry_busy).await
}

/// Unified `A-987` parallel Subversion batch text reader (`W13.2-D2`):
/// 1. Calls [`StoreHandle::plan_texts`] once on `StoreOwner` (`< 0.25 ms`, zero payload I/O).
/// 2. Refuses any non-empty [`TextReadPlan::missing`] with [`PlannedTextsError::Missing`] (never
///    silently skipping absent texts).
/// 3. Executes [`TextReadPlan::fast`] across `BulkPool` via [`execute_verified_plan`] under
///    `ShardBudgetGuard` + `BatchCancelHandle` cancel safety and authenticates EVERY extracted text
///    against its requested 256-bit plain BLAKE3 identity (offloaded across `BulkPool` above
///    [`derived_blake3_offload_threshold`], paced inline below; corrupt -> typed refusal).
/// 4. Falls back cleanly to [`StoreHandle::texts`] (which reuses the store owner's open descriptor
///    and still cryptographically verifies every text) ONLY for [`TextReadPlan::fallback`]
///    (deltified / non-`Raw`) or transient non-corruption resource shortages (`OverBudget`,
///    `StoreError::Sizing`, or OS `DiskError::Io` such as `EMFILE` on `dup`), never swallowing
///    corrupt extents, bad rows, or missing entries. Records [`PLAN_TEXTS_PARALLEL_BYTES`] on
///    parallel completion.
pub(crate) async fn read_planned_texts(
  disk: &StoreHandle,
  from: u128,
  identities: &[ContentIdentity],
  max_bytes: u64,
  retry_busy: bool,
) -> Result<PlannedTexts, PlannedTextsError> {
  if identities.is_empty() {
    return Ok(PlannedTexts {
      texts: Vec::new(),
      #[cfg(test)]
      parallel_bytes: 0,
    });
  }
  let plan = match plan_texts_on_owner(disk, from, identities, retry_busy).await {
    Ok(plan) => plan,
    Err(PlannedTextsError::Owner(OwnerError::Store(ref error)))
      if is_transient_parallel_store_error(error) =>
    {
      return read_serial_fallback(disk, from, identities, max_bytes, retry_busy).await;
    }
    Err(error) => return Err(error),
  };
  if !plan.missing.is_empty() {
    return Err(PlannedTextsError::Missing {
      count: plan.missing.len(),
    });
  }
  let fast_total = u64::try_from(plan.fast.total_bytes).map_err(|_| PlannedTextsError::PastCap)?;
  if fast_total > max_bytes {
    return Err(PlannedTextsError::PastCap);
  }
  let fast_verified =
    match run_fast_plan(plan.fast, plan.fast_entries, fast_total, max_bytes).await? {
      Some(verified) => verified,
      None => return read_serial_fallback(disk, from, identities, max_bytes, retry_busy).await,
    };
  let fallback_texts = fetch_plan_fallback(
    disk,
    from,
    &plan.fallback,
    max_bytes.saturating_sub(fast_total),
    retry_busy,
  )
  .await?;
  let texts = assemble_ordered_texts(
    identities.len(),
    fast_verified,
    &plan.fallback,
    fallback_texts,
  )?;
  if fast_total > 0 {
    let _ = crate::state::with_state(|state| state.count(PLAN_TEXTS_PARALLEL_BYTES, fast_total));
  }
  Ok(PlannedTexts {
    texts,
    #[cfg(test)]
    parallel_bytes: fast_total,
  })
}

/// Reads the text piece `wanted` of repository `repository` through the node's changeset store (or
/// promotes it from the bounded base-text cache) and pins it for the waiting reader; whether it did.
/// Fetches up to `WINDOW_LIMIT` (102,400 B) in one round-trip so a full svndiff window never needs
/// two serial store reads. A busy owner is asked again after a yield. Counted.
pub(crate) async fn fetch_piece(
  repository: slates_db::catalog::RepositoryId,
  wanted: slates_svn::reads::Wanted,
) -> bool {
  let cached = crate::state::with_state(|state| {
    let ShardState {
      store, vcs_stores, ..
    } = state;
    if vcs_stores
      .svn_pieces
      .promote_cached(&mut store.budget, wanted.text, wanted.offset)
    {
      state.count(PIECE_CACHE_HITS, 1);
      return Some(true);
    }
    None
  });
  if let Some(Some(true)) = cached {
    return true;
  }
  let Some(Some(disk)) = crate::state::with_state(|state| state.vcs_disk.clone()) else {
    return false;
  };
  let from = u128::from_be_bytes(repository.bytes);
  let slice_len = slates_svn::svndiff::WINDOW_LIMIT;
  let piece = loop {
    match disk
      .text_slice(from, wanted.text, (wanted.offset, slice_len))
      .await
    {
      Ok(Some(piece)) if !piece.is_empty() => break Some(piece),
      Err(slates_store::owner::OwnerError::Busy) => slates_rt::futures::yield_now().await,
      _ => break None,
    }
  };
  crate::state::with_state(|state| {
    let Some(piece) = piece else {
      state.count(PIECE_UNFETCHED, 1);
      return false;
    };
    state
      .vcs_stores
      .svn_pieces
      .pin((wanted.text, wanted.offset), piece);
    state.count(PIECE_FETCHED, 1);
    true
  })
  .unwrap_or(false)
}

/// Boxed shard-local future for a 1-deep in-flight [`read_planned_texts`] prefetch batch.
type PrefetchFuture =
  core::pin::Pin<Box<dyn core::future::Future<Output = Result<PlannedTexts, PlannedTextsError>>>>;

/// Cancellation-safe budget reservation for one in-flight or ready double-buffered prefetch batch
/// or active parallel wire batch (`loaded` + `wire_slabs`). Dropping before explicit release
/// credits every reserved byte back to `ShardBudget` and decrements [`Pieces::inflight_bytes`],
/// guaranteeing zero leaked cache or admission room.
pub(crate) struct PrefetchLease {
  /// Bytes currently charged to `ShardBudget` and `Pieces::inflight_bytes`.
  reserved: u64,
}

impl PrefetchLease {
  /// Empty lease holding zero reserved bytes.
  pub(crate) fn empty() -> Self {
    Self { reserved: 0 }
  }

  /// Transfers all reserved bytes from `other` into `self` with zero accounting gap.
  pub(crate) fn absorb(&mut self, mut other: Self) {
    let bytes = core::mem::take(&mut other.reserved);
    self.reserved = self.reserved.saturating_add(bytes);
  }

  /// Reserves an additional `bytes` in `state.store.budget` and adds them to `self`.
  pub(crate) fn reserve_more_in(&mut self, state: &mut ShardState, bytes: u64) -> bool {
    if bytes == 0 {
      return true;
    }
    crate::content_holder::charge_held(state);
    let ShardState {
      store, vcs_stores, ..
    } = state;
    if !vcs_stores
      .svn_pieces
      .reserve_active_batch(&mut store.budget, bytes)
    {
      return false;
    }
    self.reserved = self.reserved.saturating_add(bytes);
    true
  }

  /// Credits all reserved bytes back to `state.store.budget` and [`Pieces::inflight_bytes`].
  fn release(&mut self, state: &mut ShardState) {
    let bytes = core::mem::take(&mut self.reserved);
    if bytes > 0 {
      let ShardState {
        store, vcs_stores, ..
      } = state;
      vcs_stores
        .svn_pieces
        .release_inflight(&mut store.budget, bytes);
    }
  }

  /// Credits any excess reserved bytes above `actual` back to `state.store.budget`.
  pub(crate) fn shrink_to(&mut self, state: &mut ShardState, actual: u64) {
    if actual < self.reserved {
      let excess = self.reserved.saturating_sub(actual);
      self.reserved = actual;
      let ShardState {
        store, vcs_stores, ..
      } = state;
      vcs_stores
        .svn_pieces
        .release_inflight(&mut store.budget, excess);
    }
  }
}

impl Drop for PrefetchLease {
  fn drop(&mut self) {
    if self.reserved > 0 {
      let _ = crate::state::with_state(|state| self.release(state));
    }
  }
}

/// Lifecycle state of one 1-deep double-buffered async [`read_planned_texts`] prefetch.
enum PrefetchState {
  /// Request is currently executing via [`read_planned_texts`] concurrently with current-batch
  /// streaming.
  InFlight {
    /// Text identities requested in exact DFS traversal order.
    identities: Vec<ContentIdentity>,
    /// In-flight [`read_planned_texts`] future polled during TCP writes and on cache miss.
    future: PrefetchFuture,
  },
  /// Request completed during current-batch streaming; ready for zero-wait installation.
  Ready {
    /// Completed non-empty `(identity, bytes)` entries in DFS traversal order.
    entries: Vec<(ContentIdentity, Vec<u8>)>,
  },
  /// Consumed or aborted cleanly.
  Empty,
}

/// 1-deep double-buffered async prefetch handle owned by one active `svn://` report stream.
/// Strictly bounded to one half of [`piece_cache_cap`] at launch (`batch_cap`) and 100%
/// cancellation-safe on drop via [`PrefetchLease`].
pub(crate) struct SvnPrefetch {
  /// Repository the batch belongs to.
  repository: RepositoryId,
  /// Launch-time single-half byte cap (`half_batch_cap`) used when packing this batch.
  batch_cap: u64,
  /// In-flight future or ready payload.
  state: PrefetchState,
  /// RAII `ShardBudget` reservation guard.
  lease: PrefetchLease,
}

impl SvnPrefetch {
  /// Plans, reserves budget for, and launches a 1-deep async [`read_planned_texts`] prefetch for
  /// `upcoming`, polling the future once on the shard task context so the plan request is
  /// immediately enqueued to `StoreOwner`. Returns `None` if nothing non-resident fits within the
  /// half-ceiling budget or the request fails immediately.
  pub(crate) async fn launch(
    repository: RepositoryId,
    upcoming: Vec<ContentIdentity>,
  ) -> Option<Self> {
    Self::launch_held(repository, None, upcoming).await
  }

  /// [`Self::launch`] reading record lengths through `held` when present (so concurrent repository
  /// frees or rebuilds never bypass an active [`crate::vcs_store::svn_view::SvnHold`]).
  pub(crate) async fn launch_held(
    repository: RepositoryId,
    held: Option<&crate::vcs_store::svn_view::SvnHold>,
    upcoming: Vec<ContentIdentity>,
  ) -> Option<Self> {
    if upcoming.is_empty() {
      return None;
    }
    let planned =
      crate::state::with_state(|state| plan_next_prefetch(state, repository, held, upcoming))
        .flatten()?;
    let from = u128::from_be_bytes(repository.bytes);
    let ids_for_req = planned.identities.clone();
    let future: PrefetchFuture = Box::pin(async move {
      read_planned_texts(&planned.disk, from, &ids_for_req, planned.total, false).await
    });
    let mut slot = Self {
      repository,
      batch_cap: planned.batch_cap,
      state: PrefetchState::InFlight {
        identities: planned.identities,
        future,
      },
      lease: PrefetchLease {
        reserved: planned.total,
      },
    };
    let alive = core::future::poll_fn(|cx| core::task::Poll::Ready(slot.poll_progress(cx))).await;
    alive.then_some(slot)
  }

  /// Whether `identity` in `repository` is individually larger than this slot's launch-time
  /// `batch_cap` (and therefore intentionally skipped by `collect_next_candidates` so this
  /// in-flight batch for following files should be kept rather than discarded). Resolves record
  /// lengths exclusively through `lend_held_in` (when `held` is `Some`) or `lend_in` (enforcing
  /// `served` + `!importing`), and returns `false` when `repository` differs or `state.store.budget`
  /// is under a pressure hold with zero `admittable()` room.
  pub(crate) fn is_oversized(
    &self,
    repository: RepositoryId,
    held: Option<&crate::vcs_store::svn_view::SvnHold>,
    identity: &ContentIdentity,
  ) -> bool {
    crate::state::with_state(|state| self.is_oversized_in(state, repository, held, identity))
      .unwrap_or(false)
  }

  /// Shard-state evaluation of [`Self::is_oversized`].
  fn is_oversized_in(
    &self,
    state: &mut ShardState,
    repository: RepositoryId,
    held: Option<&crate::vcs_store::svn_view::SvnHold>,
    identity: &ContentIdentity,
  ) -> bool {
    if self.repository != repository || self.batch_cap == 0 {
      return false;
    }
    crate::content_holder::charge_held(state);
    let budget = &state.store.budget;
    if budget.hold() > 0 && budget.admittable() == 0 {
      return false;
    }
    let step = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
      lent.repository.texts.records.stored_len(identity)
    };
    let stored_len = lend_held_or_live(state, repository, held, step).flatten();
    stored_len.is_some_and(|len| len > self.batch_cap)
  }

  /// Advances an in-flight prefetch non-blockingly using the owning shard task context `cx`,
  /// harvesting completed texts into `Ready` so the `StoreOwner` reply channel returns to the pool
  /// immediately during TCP write backpressure. Returns `false` if the slot ended empty/errored.
  pub(crate) fn poll_progress(&mut self, cx: &mut core::task::Context<'_>) -> bool {
    let outcome = match &mut self.state {
      PrefetchState::InFlight { future, .. } => match future.as_mut().poll(cx) {
        core::task::Poll::Pending => return true,
        core::task::Poll::Ready(outcome) => outcome,
      },
      PrefetchState::Ready { .. } => return true,
      PrefetchState::Empty => return false,
    };
    let PrefetchState::InFlight { identities, .. } =
      core::mem::replace(&mut self.state, PrefetchState::Empty)
    else {
      return false;
    };
    self.adopt_outcome(identities, outcome)
  }

  /// Whether this slot targets `repository` and includes `identity` in its batch.
  pub(crate) fn contains(&self, repository: RepositoryId, identity: &ContentIdentity) -> bool {
    if self.repository != repository {
      return false;
    }
    match &self.state {
      PrefetchState::InFlight { identities, .. } => identities.contains(identity),
      PrefetchState::Ready { entries } => entries.iter().any(|(id, _)| id == identity),
      PrefetchState::Empty => false,
    }
  }

  /// Whether this slot targets `repository` and overlaps at least one identity in `needed`.
  pub(crate) fn contains_any(
    &self,
    repository: RepositoryId,
    needed: &[(ContentIdentity, u64)],
  ) -> bool {
    if self.repository != repository {
      return false;
    }
    needed.iter().any(|(id, _)| self.contains(repository, id))
  }

  /// Awaits any remaining tail of an in-flight batch (or consumes an already-`Ready` batch with
  /// zero wait), moves entries matching `needed` directly into `loaded` without copying, keeps
  /// those matched bytes charged on the returned [`PrefetchLease`] (shrinking away leftover bytes
  /// before installing them into [`Pieces::cached`]), and increments [`PREFETCH_OVERLAP_HITS`].
  pub(crate) async fn take_for_batch(
    mut self,
    needed: &[(ContentIdentity, u64)],
    loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
  ) -> (bool, PrefetchLease) {
    let entries = match core::mem::replace(&mut self.state, PrefetchState::Empty) {
      PrefetchState::Ready { entries } => entries,
      PrefetchState::InFlight { identities, future } => {
        let Ok(planned) = future.await else {
          return (false, PrefetchLease::empty());
        };
        collect_non_empty(identities, planned.texts)
      }
      PrefetchState::Empty => return (false, PrefetchLease::empty()),
    };
    let mut matched = 0u64;
    let mut matched_bytes = 0u64;
    let mut leftover = Vec::new();
    for (id, bytes) in entries {
      let expected = needed
        .iter()
        .find(|(want_id, _)| *want_id == id)
        .map(|(_, size)| *size);
      if expected.is_some_and(|size| u64::try_from(bytes.len()).ok() == Some(size)) {
        matched_bytes =
          matched_bytes.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        loaded.insert(id, bytes);
        matched = matched.saturating_add(1);
      } else {
        leftover.push((id, bytes));
      }
    }
    let mut held_lease = core::mem::replace(&mut self.lease, PrefetchLease::empty());
    let hit = crate::state::with_state(|state| {
      held_lease.shrink_to(state, matched_bytes);
      let cached = if leftover.is_empty() {
        0
      } else {
        install_prefetched(state, leftover)
      };
      if matched > 0 {
        state.count(BASE_PREFETCHED, matched);
        if cached == 0 {
          state.count(PIECE_FETCHED, 1);
        }
      }
      if matched > 0 || cached > 0 {
        state.count(PREFETCH_OVERLAP_HITS, 1);
      }
      matched > 0 || cached > 0
    })
    .unwrap_or(false);
    (hit, held_lease)
  }

  /// Awaits any remaining tail of an in-flight batch (or consumes an already-`Ready` batch with
  /// zero wait), releases its [`PrefetchLease`], installs the texts into [`Pieces::cached`], and
  /// increments [`PREFETCH_OVERLAP_HITS`].
  pub(crate) async fn finish_into_cache(mut self) -> bool {
    let entries = match core::mem::replace(&mut self.state, PrefetchState::Empty) {
      PrefetchState::Ready { entries } => entries,
      PrefetchState::InFlight { identities, future } => {
        let Ok(planned) = future.await else {
          return false;
        };
        collect_non_empty(identities, planned.texts)
      }
      PrefetchState::Empty => return false,
    };
    crate::state::with_state(|state| {
      self.lease.release(state);
      let added = install_prefetched(state, entries);
      if added > 0 {
        state.count(PREFETCH_OVERLAP_HITS, 1);
      }
      added > 0
    })
    .unwrap_or(false)
  }

  /// Adopts a completed [`read_planned_texts`] outcome into `Ready` (shrinking `lease` to exact
  /// received bytes) or releases `lease` and empties the slot on refusal/empty result.
  fn adopt_outcome(
    &mut self,
    identities: Vec<ContentIdentity>,
    outcome: Result<PlannedTexts, PlannedTextsError>,
  ) -> bool {
    let Ok(planned) = outcome else {
      let _ = crate::state::with_state(|state| self.lease.release(state));
      return false;
    };
    let entries = collect_non_empty(identities, planned.texts);
    if entries.is_empty() {
      let _ = crate::state::with_state(|state| self.lease.release(state));
      return false;
    }
    let actual: u64 = entries.iter().fold(0u64, |acc, (_, bytes)| {
      acc.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
    });
    let _ = crate::state::with_state(|state| self.lease.shrink_to(state, actual));
    self.state = PrefetchState::Ready { entries };
    true
  }
}

/// Pairs `identities` with non-empty payload buffers returned by [`read_planned_texts`].
fn collect_non_empty(
  identities: Vec<ContentIdentity>,
  texts: Vec<Vec<u8>>,
) -> Vec<(ContentIdentity, Vec<u8>)> {
  identities
    .into_iter()
    .zip(texts)
    .filter(|(_, bytes)| !bytes.is_empty())
    .collect()
}

/// Installs `entries` into [`Pieces::cached`] in reverse order so the earliest upcoming texts
/// receive the newest LRU ticks, returning how many entries were retained.
fn install_prefetched(state: &mut ShardState, entries: Vec<(ContentIdentity, Vec<u8>)>) -> u64 {
  crate::content_holder::charge_held(state);
  let ceiling = piece_cache_ceiling(state);
  let mut added = 0u64;
  for (identity, bytes) in entries.into_iter().rev() {
    if bytes.is_empty() {
      continue;
    }
    let ShardState {
      store, vcs_stores, ..
    } = state;
    if vcs_stores
      .svn_pieces
      .insert_cached(&mut store.budget, (identity, 0), bytes, ceiling)
    {
      added = added.saturating_add(1);
    }
  }
  if added > 0 {
    state.count(PIECE_FETCHED, 1);
    state.count(BASE_PREFETCHED, added);
  }
  added
}

/// Derived single-half prefetch byte budget (`min(ceiling, budget_room + inflight) /
/// PREFETCH_BUFFERS`, bounded by live remaining `piece_cache_cap`) so active batch `K` and
/// double-buffered next batch `K + 1` each receive a full half-ceiling when budget permits while
/// collapsing to `0` under pressure holds (`admittable == 0`).
fn half_batch_cap(state: &mut ShardState) -> u64 {
  let remaining = piece_cache_cap(state);
  if remaining == 0 {
    return 0;
  }
  let budget_total = state
    .vcs_stores
    .svn_pieces
    .cache_budget_room(&state.store.budget)
    .saturating_add(state.vcs_stores.svn_pieces.inflight_bytes);
  let half = piece_cache_ceiling(state)
    .min(budget_total)
    .checked_div(PREFETCH_BUFFERS)
    .unwrap_or(0);
  half.min(remaining)
}

/// Derived `(max_items, max_bytes)` limits for one half of the 1-deep double-buffered prefetch
/// pipeline on `state` (R3): item count is capped at
/// [`slates_svn::report::drive::UPCOMING_SCAN_CEILING`] so active batch `K` never exceeds half of
/// `upcoming_texts_filtered`'s `UPCOMING_SCAN_CEILING × TEXTS_PER_FILE` scan window, guaranteeing
/// a full lookahead batch `K + 1` on both 4 KiB- and 16 KiB-page hosts.
pub(crate) fn prefetch_half_limits_in(state: &mut ShardState) -> (usize, u64) {
  let slots = state.config.region.slots.max(1);
  let max_bytes = half_batch_cap(state);
  let page = state.config.region.page.max(1);
  let pages = max_bytes.checked_div(page).unwrap_or(0);
  let max_items = usize::try_from(pages)
    .unwrap_or(usize::MAX)
    .max(usize::try_from(slots).unwrap_or(usize::MAX))
    .min(slates_svn::report::drive::UPCOMING_SCAN_CEILING);
  (max_items, max_bytes)
}

/// Checks RAM residency of `identity` directly on an already-lent [`HeadTexts`] view (inside
/// `lend_held_in` or `lend_in`, never bypassing an active [`crate::vcs_store::svn_view::SvnHold`]).
pub(crate) fn is_resident_in_view(texts: &HeadTexts<'_>, identity: &ContentIdentity) -> bool {
  texts
    .green
    .is_some_and(|g| held_bytes(g, identity).is_some())
    || texts
      .store
      .is_some_and(|c| c.holds_whole(&slates_vcs::ContentId(*identity)))
    || texts.pieces.is_some_and(|p| p.holds_start(identity))
}

/// Typed refusal returned by [`load_batch_texts`], distinguishing transient `ShardBudget`
/// admission pressure (degrade cleanly to bounded piecewise streaming) from missing/corrupt
/// backing stores (`E160004`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadBatchError {
  /// Transient `ShardBudget` exhaustion or pressure hold: caller must stream boundedly without
  /// claiming repository corruption (`E160004`).
  Budget,
  /// Backing repository generation or changeset store could not supply a required text (`E160004`).
  StoreMissing,
}

/// Batch-prefetches `wanted` together with upcoming sibling non-HEAD texts via
/// [`read_planned_texts`] when `wanted` is at offset 0 and not already resident, reading record
/// lengths through `held` (when present) or `lend_in` (enforcing `served` + `!importing`) and
/// populating [`Pieces::cached`] within one half of the derived cache ceiling. Because prefetching
/// is speculative, returns immediately on `OwnerError::Busy` or any store refusal without retrying.
pub(crate) async fn prefetch_batch(
  repository: slates_db::catalog::RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  wanted: slates_svn::reads::Wanted,
  upcoming: Vec<ContentIdentity>,
) {
  if wanted.offset != 0 || upcoming.is_empty() {
    return;
  }
  let plan =
    crate::state::with_state(|state| plan_prefetch(state, repository, held, wanted, upcoming))
      .flatten();
  let Some((disk, identities, batch_cap)) = plan else {
    return;
  };
  let from = u128::from_be_bytes(repository.bytes);
  let Ok(planned) = read_planned_texts(&disk, from, &identities, batch_cap, false).await else {
    return;
  };
  let entries = collect_non_empty(identities, planned.texts);
  let _ = crate::state::with_state(|state| install_prefetched(state, entries));
}

/// Loads every non-empty target text in `needed` for a parallel `ra_svn` wire batch: reserves
/// `ShardBudget` room BEFORE copying RAM-resident texts through `held` (when present, preserving
/// `SvnHold` generation isolation), harvests any overlapping 1-deep [`SvnPrefetch`] zero-copy
/// (dropping a diverged slot immediately to release its budget reservation), and fetches remaining
/// non-resident texts from `StoreOwner` within live `half_batch_cap`.
///
/// # Errors
/// [`LoadBatchError::Budget`] on transient `ShardBudget` pressure or exhaustion (never false
/// `E160004`); [`LoadBatchError::StoreMissing`] if the held/live store or changeset disk cannot
/// supply a required text.
pub(crate) async fn load_batch_texts(
  repository: RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  needed: &[(ContentIdentity, u64)],
  prefetch: &mut Option<SvnPrefetch>,
) -> Result<(BTreeMap<ContentIdentity, Vec<u8>>, PrefetchLease), LoadBatchError> {
  let unique = dedup_batch_requests(needed);
  if unique.is_empty() {
    return Ok((BTreeMap::new(), PrefetchLease::empty()));
  }
  let (mut loaded, mut missing, mut lease) =
    crate::state::with_state(|state| collect_resident_batch_in(state, repository, held, &unique))
      .ok_or(LoadBatchError::StoreMissing)??;
  harvest_or_drop_prefetch(repository, &mut missing, &mut loaded, &mut lease, prefetch).await;
  if missing.is_empty() {
    return Ok((loaded, lease));
  }
  fetch_missing_batch_texts(repository, missing, &mut loaded, &mut lease).await?;
  Ok((loaded, lease))
}

/// Harvests an overlapping 1-deep [`SvnPrefetch`] slot into `loaded` + `lease`, or drops a
/// diverged slot immediately so its `ShardBudget` reservation is freed before fetching `missing`.
async fn harvest_or_drop_prefetch(
  repository: RepositoryId,
  missing: &mut Vec<(ContentIdentity, u64)>,
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
  lease: &mut PrefetchLease,
  prefetch: &mut Option<SvnPrefetch>,
) {
  if missing.is_empty() {
    return;
  }
  let overlaps = prefetch
    .as_ref()
    .is_some_and(|slot| slot.contains_any(repository, missing));
  if !overlaps {
    *prefetch = None;
    return;
  }
  if let Some(slot) = prefetch.take() {
    let (_, taken_lease) = slot.take_for_batch(missing, loaded).await;
    lease.absorb(taken_lease);
    missing.retain(|(id, _)| !loaded.contains_key(id));
  }
}

/// Deduplicates non-empty `(identity, size)` text requests while preserving first-seen order.
fn dedup_batch_requests(needed: &[(ContentIdentity, u64)]) -> Vec<(ContentIdentity, u64)> {
  let mut seen = BTreeSet::new();
  let mut out = Vec::new();
  for &(identity, size) in needed {
    if size > 0 && seen.insert(identity) {
      out.push((identity, size));
    }
  }
  out
}

/// Result of scanning resident shard memory for a wire batch: `(loaded_texts, missing_requests,
/// budget_lease)`.
type ResidentBatch = (
  BTreeMap<ContentIdentity, Vec<u8>>,
  Vec<(ContentIdentity, u64)>,
  PrefetchLease,
);

/// Reads already-resident texts for `unique` synchronously through `held` (when present) or live
/// `lend_in`, reserving `ShardBudget` room BEFORE copying any resident text bytes and shrinking
/// `lease` to exact copied bytes if reservation evicted cached pieces.
fn collect_resident_batch_in(
  state: &mut ShardState,
  repository: RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  unique: &[(ContentIdentity, u64)],
) -> Result<ResidentBatch, LoadBatchError> {
  let estimate = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
    let texts = lent.repository.texts;
    unique.iter().fold(0u64, |acc, &(identity, size)| {
      if is_resident_exact_in_view(texts, &identity, size) {
        acc.saturating_add(size)
      } else {
        acc
      }
    })
  };
  let estimated_resident =
    lend_held_or_live(state, repository, held, estimate).ok_or(LoadBatchError::StoreMissing)?;
  let mut lease = PrefetchLease::empty();
  if !lease.reserve_more_in(state, estimated_resident) {
    return Err(LoadBatchError::Budget);
  }
  let scan = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
    let texts = lent.repository.texts;
    let mut loaded = BTreeMap::new();
    let mut missing = Vec::new();
    let mut cache_hits = 0u64;
    let mut resident_bytes = 0u64;
    for &(identity, size) in unique {
      match read_resident_from_view(texts, &identity, size) {
        Some((bytes, from_pieces)) => {
          resident_bytes =
            resident_bytes.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
          loaded.insert(identity, bytes);
          if from_pieces {
            cache_hits = cache_hits.saturating_add(1);
          }
        }
        None => missing.push((identity, size)),
      }
    }
    (loaded, missing, cache_hits, resident_bytes)
  };
  let (loaded, missing, cache_hits, resident_bytes) =
    lend_held_or_live(state, repository, held, scan).ok_or(LoadBatchError::StoreMissing)?;
  lease.shrink_to(state, resident_bytes);
  if cache_hits > 0 {
    state.count(PIECE_CACHE_HITS, cache_hits);
  }
  Ok((loaded, missing, lease))
}

/// Lends `SvnView` through `held` when present or live `lend_in` (enforcing `served` +
/// `!importing`).
pub(crate) fn lend_held_or_live<T>(
  state: &mut ShardState,
  repository: RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  step: impl FnOnce(&crate::vcs_http::svn::Lent<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  match held {
    Some(hold) => crate::vcs_store::svn_view::lend_held_in(state, hold, step),
    None => crate::vcs_store::svn_view::lend_in(state, repository, step),
  }
}

/// Zero-copy check of whether `identity` of exact byte length `size` is resident in `texts`.
fn is_resident_exact_in_view(texts: &HeadTexts<'_>, identity: &ContentIdentity, size: u64) -> bool {
  if texts
    .green
    .and_then(|g| held_bytes(g, identity))
    .is_some_and(|bytes| u64::try_from(bytes.len()).ok() == Some(size))
  {
    return true;
  }
  if texts
    .store
    .is_some_and(|store| store.holds_whole(&slates_vcs::ContentId(*identity)))
  {
    return true;
  }
  if texts
    .pieces
    .and_then(|pieces| pieces.at(identity, 0))
    .is_some_and(|bytes| u64::try_from(bytes.len()).ok() == Some(size))
  {
    return true;
  }
  texts.records.stored_len(identity).is_none()
    && texts
      .records
      .text(identity)
      .is_some_and(|bytes| u64::try_from(bytes.len()).ok() == Some(size))
}

/// Reads one complete text of exact length `size` if already resident in an already-lent
/// [`HeadTexts`] view, returning `(bytes, from_pieces_cache)`.
fn read_resident_from_view(
  texts: &HeadTexts<'_>,
  identity: &ContentIdentity,
  size: u64,
) -> Option<(Vec<u8>, bool)> {
  if let Some(bytes) = texts.green.and_then(|g| held_bytes(g, identity))
    && u64::try_from(bytes.len()).ok() == Some(size)
  {
    return Some((bytes.to_vec(), false));
  }
  if let Some(store) = texts.store {
    let cid = slates_vcs::ContentId(*identity);
    if store.holds_whole(&cid)
      && let Some(bytes) = store.object_bytes(&store.root_of(&cid), size)
    {
      return Some((bytes, false));
    }
  }
  if let Some(bytes) = texts.pieces.and_then(|pieces| pieces.at(identity, 0))
    && u64::try_from(bytes.len()).ok() == Some(size)
  {
    return Some((bytes.to_vec(), true));
  }
  if texts.records.stored_len(identity).is_none()
    && let Some(bytes) = texts.records.text(identity)
    && u64::try_from(bytes.len()).ok() == Some(size)
  {
    return Some((bytes.into_owned(), false));
  }
  None
}

/// Fetches non-resident `missing` texts from `StoreOwner` in bounded batch chunks within the live
/// `half_batch_cap` (never bypassing pressure holds) and charges fetched bytes onto `lease`.
async fn fetch_missing_batch_texts(
  repository: RepositoryId,
  missing: Vec<(ContentIdentity, u64)>,
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
  lease: &mut PrefetchLease,
) -> Result<(), LoadBatchError> {
  let missing_bytes: u64 = missing
    .iter()
    .fold(0u64, |acc, &(_, size)| acc.saturating_add(size));
  let (disk, batch_cap) = crate::state::with_state(|state| {
    let Some(disk) = state.vcs_disk.clone() else {
      return Err(LoadBatchError::StoreMissing);
    };
    let batch_cap = half_batch_cap(state);
    if batch_cap == 0 || !lease.reserve_more_in(state, missing_bytes) {
      return Err(LoadBatchError::Budget);
    }
    Ok((disk, batch_cap))
  })
  .ok_or(LoadBatchError::StoreMissing)??;
  let from = u128::from_be_bytes(repository.bytes);
  for (chunk, total) in partition_fetch_chunks(missing, batch_cap) {
    fetch_one_chunk(&disk, from, &chunk, (total, batch_cap), loaded).await?;
  }
  Ok(())
}

/// Groups `(identity, size)` entries into bounded chunks whose total stays within `batch_cap`
/// (placing any single oversized entry in its own chunk).
fn partition_fetch_chunks(
  missing: Vec<(ContentIdentity, u64)>,
  batch_cap: u64,
) -> Vec<(Vec<(ContentIdentity, u64)>, u64)> {
  let mut chunks = Vec::new();
  let mut current = Vec::new();
  let mut total = 0u64;
  for (identity, size) in missing {
    if !current.is_empty() && total.saturating_add(size) > batch_cap {
      chunks.push((core::mem::take(&mut current), total));
      total = 0;
    }
    current.push((identity, size));
    total = total.saturating_add(size);
    if total > batch_cap {
      chunks.push((core::mem::take(&mut current), total));
      total = 0;
    }
  }
  if !current.is_empty() {
    chunks.push((current, total));
  }
  chunks
}

/// Classifies a terminal [`PlannedTextsError`] (after [`read_planned_texts`] already attempted
/// serial `disk.texts` fallback for transient parallel-read shortages) into [`LoadBatchError`]:
/// residual sizing/memory exhaustion degrades cleanly to piecewise streaming (`Budget`) rather
/// than claiming repository corruption (`StoreMissing` / `E160004`).
fn classify_planned_chunk_error(error: &PlannedTextsError) -> LoadBatchError {
  match error {
    PlannedTextsError::Store(StoreError::Sizing(_))
    | PlannedTextsError::Owner(OwnerError::Store(StoreError::Sizing(_))) => LoadBatchError::Budget,
    PlannedTextsError::Missing { .. }
    | PlannedTextsError::CorruptText { .. }
    | PlannedTextsError::PastCap
    | PlannedTextsError::Owner(_)
    | PlannedTextsError::Store(_) => LoadBatchError::StoreMissing,
  }
}

/// Executes one bounded [`read_planned_texts`] parallel batch chunk (or single-file piece read
/// when individually larger than `batch_cap`) and guarantees every item in `chunk` is verified and
/// present in `loaded`. Counts [`PIECE_UNFETCHED`] only on non-budget store refusals.
async fn fetch_one_chunk(
  disk: &slates_store::owner::StoreHandle,
  from: u128,
  chunk: &[(ContentIdentity, u64)],
  (total, batch_cap): (u64, u64),
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> Result<(), LoadBatchError> {
  let result = if total <= batch_cap {
    fetch_batch_chunk(disk, from, chunk, total, loaded).await
  } else {
    fetch_oversized_chunk(disk, from, chunk, loaded).await
  };
  if result == Err(LoadBatchError::StoreMissing) {
    let _ = crate::state::with_state(|state| state.count(PIECE_UNFETCHED, 1));
  }
  result
}

/// Executes a bounded [`read_planned_texts`] chunk (`total <= batch_cap`) and records verified
/// texts into `loaded`.
async fn fetch_batch_chunk(
  disk: &slates_store::owner::StoreHandle,
  from: u128,
  chunk: &[(ContentIdentity, u64)],
  total: u64,
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> Result<(), LoadBatchError> {
  let ids: Vec<ContentIdentity> = chunk.iter().map(|(id, _)| *id).collect();
  let planned = match read_planned_texts(disk, from, &ids, total, true).await {
    Ok(planned) => planned,
    Err(error) => {
      let mapped = classify_planned_chunk_error(&error);
      if mapped == LoadBatchError::StoreMissing {
        slates_machine::log_line!(
          "slates-server: svn_texts planned batch read refused repository={from:032x}: {error}"
        );
      }
      return Err(mapped);
    }
  };
  if record_batch_texts(chunk, planned.texts, loaded) {
    Ok(())
  } else {
    Err(LoadBatchError::StoreMissing)
  }
}

/// Reads an individually oversized (`total > batch_cap`) chunk entry-by-entry via
/// [`fetch_single_whole`].
async fn fetch_oversized_chunk(
  disk: &slates_store::owner::StoreHandle,
  from: u128,
  chunk: &[(ContentIdentity, u64)],
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> Result<(), LoadBatchError> {
  for &(identity, size) in chunk {
    if loaded.contains_key(&identity) {
      continue;
    }
    let Some(bytes) = fetch_single_whole(disk, from, identity, size).await else {
      return Err(LoadBatchError::StoreMissing);
    };
    loaded.insert(identity, bytes);
  }
  Ok(())
}

/// Inserts exact-length verified texts returned by [`read_planned_texts`] into `loaded`, updates
/// counters, and returns `false` if any entry's length disagreed with `chunk`.
fn record_batch_texts(
  chunk: &[(ContentIdentity, u64)],
  texts: Vec<Vec<u8>>,
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> bool {
  if texts.len() != chunk.len() {
    return false;
  }
  let mut added = 0u64;
  for (&(identity, size), bytes) in chunk.iter().zip(texts) {
    if u64::try_from(bytes.len()).ok() != Some(size) {
      return false;
    }
    loaded.insert(identity, bytes);
    added = added.saturating_add(1);
  }
  if added > 0 {
    let is_batch = chunk.len() > 1;
    let _ = crate::state::with_state(|state| {
      state.count(PIECE_FETCHED, 1);
      if is_batch {
        state.count(BASE_PREFETCHED, added);
      }
    });
  }
  true
}

/// Reads a single complete text of `size` bytes from `StoreOwner` piece by piece.
async fn fetch_single_whole(
  disk: &slates_store::owner::StoreHandle,
  from: u128,
  identity: ContentIdentity,
  size: u64,
) -> Option<Vec<u8>> {
  let capacity = usize::try_from(size).ok()?;
  let mut out = Vec::new();
  if out.try_reserve_exact(capacity).is_err() {
    return None;
  }
  let mut offset = 0u64;
  let mut pieces = 0u64;
  while offset < size {
    let piece = match disk.text(from, identity, offset).await {
      Ok(Some(piece)) if !piece.is_empty() => piece,
      Err(slates_store::owner::OwnerError::Busy) => {
        slates_rt::futures::yield_now().await;
        continue;
      }
      _ => return None,
    };
    let take = usize::try_from(size.saturating_sub(offset))
      .unwrap_or(piece.len())
      .min(piece.len());
    out.extend_from_slice(piece.get(..take).unwrap_or_default());
    offset = offset.saturating_add(u64::try_from(take).unwrap_or(u64::MAX));
    pieces = pieces.saturating_add(1);
  }
  if pieces > 0 {
    let _ = crate::state::with_state(|state| state.count(PIECE_FETCHED, pieces));
  }
  (out.len() == capacity).then_some(out)
}

/// Plans a bounded initial batch prefetch on the owner shard within [`half_batch_cap`], resolving
/// records exclusively through `lend_held_in` (when `held` is `Some`) or `lend_in` (enforcing
/// `served` + `!importing`) and filtering out texts already resident in RAM.
fn plan_prefetch(
  state: &mut ShardState,
  repository: slates_db::catalog::RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  wanted: slates_svn::reads::Wanted,
  upcoming: Vec<ContentIdentity>,
) -> Option<(slates_store::owner::StoreHandle, Vec<ContentIdentity>, u64)> {
  if state.vcs_stores.svn_pieces.holds_start(&wanted.text) {
    return None;
  }
  let disk = state.vcs_disk.clone()?;
  let batch_cap = half_batch_cap(state);
  if batch_cap == 0 {
    return None;
  }
  let plan = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
    let texts = lent.repository.texts;
    let wanted_len = texts.records.stored_len(&wanted.text)?;
    if wanted_len == 0 || wanted_len > batch_cap {
      return None;
    }
    let mut seen = BTreeSet::new();
    seen.insert(wanted.text);
    let mut identities = vec![wanted.text];
    let mut total = wanted_len;
    for candidate in upcoming {
      if !seen.insert(candidate) {
        continue;
      }
      match check_prefetch_candidate_view(texts, &candidate, &mut total, batch_cap) {
        CandidateFit::Add => identities.push(candidate),
        CandidateFit::Skip => {}
        CandidateFit::Stop => break,
      }
    }
    (identities.len() > 1).then_some(identities)
  };
  let identities = lend_held_or_live(state, repository, held, plan).flatten()?;
  Some((disk, identities, batch_cap))
}

/// Planned and budget-reserved 1-deep double-buffered prefetch batch returned by
/// [`plan_next_prefetch`].
struct PlannedPrefetch {
  /// Changeset store handle for the async `texts` fetch.
  disk: slates_store::owner::StoreHandle,
  /// Non-resident text identities in exact DFS traversal order.
  identities: Vec<ContentIdentity>,
  /// Total bytes reserved in `ShardBudget` and [`Pieces::inflight_bytes`].
  total: u64,
  /// Launch-time [`half_batch_cap`] recorded on [`SvnPrefetch`] for oversized-file checks.
  batch_cap: u64,
}

/// Plans and reserves `ShardBudget` room for a 1-deep double-buffered next batch from `upcoming`
/// within [`half_batch_cap`], reading record metadata through `held` when present.
fn plan_next_prefetch(
  state: &mut ShardState,
  repository: RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  upcoming: Vec<ContentIdentity>,
) -> Option<PlannedPrefetch> {
  let disk = state.vcs_disk.clone()?;
  let ceiling = piece_cache_ceiling(state);
  let batch_cap = half_batch_cap(state);
  if batch_cap == 0 {
    return None;
  }
  let (identities, total) = collect_next_candidates(state, repository, held, upcoming, batch_cap)?;
  let ShardState {
    store, vcs_stores, ..
  } = state;
  if !vcs_stores
    .svn_pieces
    .reserve_inflight(&mut store.budget, total, ceiling)
  {
    return None;
  }
  Some(PlannedPrefetch {
    disk,
    identities,
    total,
    batch_cap,
  })
}

/// Filters `upcoming` to a contiguous prefix of unique, stored, non-resident texts fitting within
/// `batch_cap` (stopping rather than leapfrogging past a file that belongs at index 0 of the next
/// batch), reading through `held` when present.
fn collect_next_candidates(
  state: &mut ShardState,
  repository: RepositoryId,
  held: Option<&crate::vcs_store::svn_view::SvnHold>,
  upcoming: Vec<ContentIdentity>,
  batch_cap: u64,
) -> Option<(Vec<ContentIdentity>, u64)> {
  let collect = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
    let texts = lent.repository.texts;
    let mut seen = BTreeSet::new();
    let mut identities = Vec::new();
    let mut total = 0u64;
    for candidate in upcoming {
      if !seen.insert(candidate) {
        continue;
      }
      match check_prefetch_candidate_view(texts, &candidate, &mut total, batch_cap) {
        CandidateFit::Add => identities.push(candidate),
        CandidateFit::Skip => {}
        CandidateFit::Stop => break,
      }
    }
    (!identities.is_empty() && total > 0).then_some((identities, total))
  };
  lend_held_or_live(state, repository, held, collect).flatten()
}

/// Judges whether `candidate` joins the current contiguous prefetch batch using an already-lent
/// [`HeadTexts`] view.
fn check_prefetch_candidate_view(
  texts: &HeadTexts<'_>,
  candidate: &ContentIdentity,
  total: &mut u64,
  batch_cap: u64,
) -> CandidateFit {
  let Some(len) = texts.records.stored_len(candidate) else {
    return CandidateFit::Skip;
  };
  if len == 0 || is_resident_in_view(texts, candidate) {
    return CandidateFit::Skip;
  }
  if total.saturating_add(len) > batch_cap {
    return if len <= batch_cap || *total > 0 {
      CandidateFit::Stop
    } else {
      CandidateFit::Skip
    };
  }
  *total = total.saturating_add(len);
  CandidateFit::Add
}

/// Disposition of one candidate text when packing a contiguous DFS prefetch batch.
enum CandidateFit {
  /// Candidate is non-resident and fits; added to the batch.
  Add,
  /// Candidate is empty, resident, or individually larger than `batch_cap` while batch is empty.
  Skip,
  /// Candidate fits in a fresh batch (`len <= batch_cap`) but overflows the current batch: stop
  /// here so the next batch starts cleanly at this candidate with zero holes.
  Stop,
}

/// Reads text `identity` of `len` bytes of repository `repository` whole through the node's changeset store into the
/// content store, a piece at a time, made whole there with one hold (C2 stage B part 2 (b)): for a reader that needs a
/// stored text whole in one step (a commit's green increment). Whether it did, its bytes its identity's; counted as a
/// piece fetched each. A busy owner is asked again after a yield.
pub(crate) async fn bring_whole(
  repository: slates_db::catalog::RepositoryId,
  identity: ContentIdentity,
  len: u64,
) -> bool {
  let Some(Some(disk)) = crate::state::with_state(|state| state.vcs_disk.clone()) else {
    return false;
  };
  let from = u128::from_be_bytes(repository.bytes);
  // Begun with its length at its first piece, the text's window buffer is reserved once (goal 93, svn finding (2)).
  let mut writing: Option<slates_vcs::Writing> = None;
  let mut offset = 0u64;
  while offset < len {
    let piece = match disk.text(from, identity, offset).await {
      Ok(Some(piece)) if !piece.is_empty() => piece,
      Err(slates_store::owner::OwnerError::Busy) => {
        slates_rt::futures::yield_now().await;
        continue;
      }
      _ => break,
    };
    let put = crate::state::with_state(|state| put_brought(state, (&mut writing, len), &piece));
    if put != Some(true) {
      break;
    }
    offset = offset.saturating_add(u64::try_from(piece.len()).unwrap_or(u64::MAX));
  }
  crate::state::with_state(|state| finish_brought(state, writing, (offset, len), identity))
    .unwrap_or(false)
}

/// [`bring_whole`] in a recovery, where the shard's state is its caller's (`verbs::rebuild_recovered`) rather than
/// installed for its tasks: the same pieces, the same put.
pub(crate) async fn bring_whole_in(
  state: &mut ShardState,
  repository: slates_db::catalog::RepositoryId,
  identity: ContentIdentity,
  len: u64,
) -> bool {
  let Some(disk) = state.vcs_disk.clone() else {
    return false;
  };
  let from = u128::from_be_bytes(repository.bytes);
  let mut writing: Option<slates_vcs::Writing> = None;
  let mut offset = 0u64;
  while offset < len {
    let piece = match disk.text(from, identity, offset).await {
      Ok(Some(piece)) if !piece.is_empty() => piece,
      Err(slates_store::owner::OwnerError::Busy) => {
        slates_rt::futures::yield_now().await;
        continue;
      }
      _ => break,
    };
    if !put_brought(state, (&mut writing, len), &piece) {
      break;
    }
    offset = offset.saturating_add(u64::try_from(piece.len()).unwrap_or(u64::MAX));
  }
  finish_brought(state, writing, (offset, len), identity)
}

/// One piece of a text being brought whole into the content store ([`bring_whole`]): counted, kept a window at a time
/// within the room it is lent, the text's object begun with its length at its first piece. Whether it was kept.
fn put_brought(
  state: &mut ShardState,
  (writing, len): (&mut Option<slates_vcs::Writing>, u64),
  piece: &[u8],
) -> bool {
  let brought = u64::try_from(piece.len()).unwrap_or(u64::MAX);
  state.count(PIECE_FETCHED, 1);
  state.count(BYTES_BROUGHT, brought);
  crate::vcs_store::within_budget(state, brought, |stores| {
    stores.content_mut().is_some_and(|content| {
      let writing = writing.get_or_insert_with(|| content.begin_object_of_length(len));
      content.put_window(writing, piece).is_ok()
    })
  })
}

/// The end of a text brought whole ([`bring_whole`]): its object finished with one hold where every byte came and its
/// bytes are its identity's, else given up, counted. Whether it is held.
fn finish_brought(
  state: &mut ShardState,
  writing: Option<slates_vcs::Writing>,
  (offset, len): (u64, u64),
  identity: ContentIdentity,
) -> bool {
  let made = crate::vcs_store::within_budget(state, 0, |stores| {
    let Some(content) = stores.content_mut() else {
      return false;
    };
    let mut writing = writing.unwrap_or_else(|| content.begin_object_of_length(len));
    if offset != len {
      content.abandon_object(writing);
      return false;
    }
    match content.finish_object(&mut writing) {
      Ok(made) if made == slates_vcs::ContentId(identity) => true,
      Ok(made) => {
        let _ = content.release(&made);
        false
      }
      // A refused finish leaves what was kept held by the writer, for its caller to abandon (`finish_object`'s
      // errors): dropped, its windows stayed charged and readable (codex-review, 2026-11-22: 262,144 bytes of one
      // refused text).
      Err(_) => {
        content.abandon_object(writing);
        false
      }
    }
  });
  if !made {
    state.count(PIECE_UNFETCHED, 1);
    // The pieces put before it failed brought the text's let-go windows back (a put of a window the store keeps let go
    // brings it back): the text is landed, so they go again, as a whole bring-back's give-back lets them go (w-hg's
    // sweep, site 3: an abandoned bring-back's windows stayed resident).
    crate::vcs_store::name_holds::let_go_landed_texts(state, &[identity]);
  }
  made
}

/// Counter: a text a Subversion green's recovery brought back from the node's changeset store before its replay
/// ([`bring_back_named`]): a text its checkpoint (A-869) or a chain entry names that the restored content store does
/// not hold whole. That is the head's texts once a checkpoint names them, and any entry's texts past the checkpoint,
/// which a stop before a deferred checkpoint commits (`merge_service`'s `checkpoint_in_turns`) leaves in the chain.
/// Format: a counter name in the status report.
pub(crate) const NAMED_BROUGHT_BACK: &str = "vcs_store.svn_texts.named_brought_back";

/// A-760's recovery pre-pass (main 01a20182's rulings of 2026-11-22 ~11:35 and ~11:50, (i)): the texts that green
/// `green`'s checkpoint (A-869) and the entries of its chain name (A-760) and the content store does not hold whole,
/// brought back whole from the node's changeset store before the green's replay, a text a recovery unit, so the restore
/// and the replay find every name and their `ContentMissing` stays a true fence. What it brought, each holding one count
/// of the content store, for the caller to give back once the green is replayed. Nothing but for a Subversion
/// repository's member.
///
/// **Bound.** The chain holds the entries past the green's checkpoint alone, and an import's batch checkpoints its green
/// as it lands, so what the entries bring is at most one batch's texts, bounded by the batch's admission
/// (`svn_commit::staging`). The checkpoint names the head's texts it no longer carries (A-869): what was its bytes, in
/// the checkpoint's own object before, is brought into the content store instead, each a text a recovery unit within
/// the room each is lent, and given back once the green is replayed.
///
/// **Why it can be found.** An entry naming a text commits only once the changeset holding that text is durable on the
/// node's store: `staging::Staging::land` awaits `landing::land_changeset` before `ImportBatch::commit` appends the
/// entry, and a client's commit lands its changeset before its entry likewise (`svn_commit::landed_with`). The texts are
/// the changeset's `Payload` there.
pub(crate) async fn bring_back_named(
  state: &mut ShardState,
  green: slates_db::catalog::VolumeId,
  slices: &mut crate::recovery_slices::RecoverySlices,
) -> Vec<ContentIdentity> {
  let Some((repository, wanted)) = to_bring(state, green) else {
    return Vec::new();
  };
  let mut brought = Vec::with_capacity(wanted.len());
  for (identity, len) in wanted {
    if bring_whole_in(state, repository, identity, len).await {
      state.count(NAMED_BROUGHT_BACK, 1);
      brought.push(identity);
    }
    slices
      .unit_done("a named Subversion text brought back")
      .await;
  }
  brought
}

/// What a replay of green `green` needs brought back first ([`bring_back_named`], [`bring_back_named_live`]): its
/// Subversion repository and the named texts its checkpoint and chain name that the content store does not hold whole
/// ([`named_lacking`]), the content store made where it is not yet. Made as a first repository makes it: at a recovery,
/// the image's windows and holds it takes in were set before the replays (`verbs::restore_held_image`, which runs
/// before the records are rebuilt). None with nothing to bring, for a green of no Subversion repository, or with no
/// store to bring into.
fn to_bring(
  state: &mut ShardState,
  green: slates_db::catalog::VolumeId,
) -> Option<(
  slates_db::catalog::RepositoryId,
  Vec<(ContentIdentity, u64)>,
)> {
  let repository = subversion_of(state, green)?;
  let wanted = named_lacking(state, green);
  if wanted.is_empty() {
    return None;
  }
  let window = state.store.content.chunk_bytes();
  state.vcs_stores.content_made(window).ok()?;
  Some((repository, wanted))
}

/// [`bring_back_named`] on a live shard: a takeover's re-adoption, which replays a green's own checkpoint and chain
/// onto the engine it is handed (`green_adopt::readopt_with`). The same plan ([`to_bring`]), each text brought whole
/// through the node's changeset store with the shard's state taken a piece at a time ([`bring_whole`]), so it runs as a
/// task of the owner shard between its other work. What it brought, each holding one count of the content store, for
/// the caller to give back once the green is installed or fenced.
pub(crate) async fn bring_back_named_live(
  green: slates_db::catalog::VolumeId,
) -> Vec<ContentIdentity> {
  let Some(Some((repository, wanted))) = crate::state::with_state(|state| to_bring(state, green))
  else {
    return Vec::new();
  };
  let mut brought = Vec::with_capacity(wanted.len());
  for (identity, len) in wanted {
    if bring_whole(repository, identity, len).await {
      let _ = crate::state::with_state(|state| state.count(NAMED_BROUGHT_BACK, 1));
      brought.push(identity);
    }
  }
  brought
}

/// The repository whose changeset `T` table holds the named texts of `green`, if it belongs to
/// a tool that stores named whole-file texts there (Subversion or Mercurial, A-760).
fn subversion_of(
  state: &ShardState,
  green: slates_db::catalog::VolumeId,
) -> Option<slates_db::catalog::RepositoryId> {
  let repositories = state.db.partition().repositories();
  let member = repositories.member(green)?;
  let record = repositories.repository(member.repository)?;
  matches!(
    record.tool,
    slates_db::catalog::VcsTool::Subversion | slates_db::catalog::VcsTool::Mercurial
  )
  .then_some(member.repository)
}

/// The texts green `green`'s checkpoint (A-869) and chain entries name that the content store does not hold whole
/// (lacks, or holds with a window let go), each once, with its length.
pub(crate) fn named_lacking(
  state: &ShardState,
  green: slates_db::catalog::VolumeId,
) -> Vec<(ContentIdentity, u64)> {
  named_texts(state, green)
    .into_iter()
    .filter(|named| named.read && !named.whole)
    .map(|named| (named.identity, named.len))
    .collect()
}

/// Lets go, after its replay, each landed text green `green`'s checkpoint and chain name that its recovery found held
/// whole (`found_whole`, read before the replay; its windows restored resident with the shard's image): what the
/// recovery did not bring back, so its give-back never lets it go (TSan diag 45557094379: the successor held the text
/// whole at its start, fetched nothing, let nothing go, and kept it in RAM for good). Each is landed, its changeset
/// durable on the node's store before any entry named it, so its first reader brings it back (main's ruling (B)).
pub(crate) fn let_go_found_whole(state: &mut ShardState, found_whole: &[ContentIdentity]) {
  if !found_whole.is_empty() {
    state.count(
      NAMED_FOUND_WHOLE,
      u64::try_from(found_whole.len()).unwrap_or(u64::MAX),
    );
    crate::vcs_store::name_holds::let_go_landed_texts(state, found_whole);
  }
}

/// The landed texts green `green`'s checkpoint and chain name that the content store holds whole now, for its recovery
/// to let go once it has replayed ([`let_go_found_whole`]); none for a green of no Subversion repository. The content
/// store is made first where it is not yet, as [`to_bring`] makes it, over the image's windows the recovery restored
/// before its replays: else a text the image restored whole reads as no text at all, and is never let go (TSan diags 5
/// and 7: a recovery with nothing to bring back made no store, and the text was whole once the shard made one).
pub(crate) fn named_found_whole(
  state: &mut ShardState,
  green: slates_db::catalog::VolumeId,
) -> Vec<ContentIdentity> {
  if subversion_of(state, green).is_none() {
    return Vec::new();
  }
  let window = state.store.content.chunk_bytes();
  if state.vcs_stores.content_made(window).is_err() {
    return Vec::new();
  }
  named_texts(state, green)
    .into_iter()
    .filter(|named| named.whole)
    .map(|named| named.identity)
    .collect()
}

/// Counter: a named landed text a recovery found held whole and let go after its replay ([`let_go_found_whole`]).
/// Format: a counter name in the daemon's status report.
pub(crate) const NAMED_FOUND_WHOLE: &str = "vcs_store.svn_texts.named_found_whole";

/// A text green `green`'s checkpoint or chain names ([`named_texts`]).
struct Named {
  /// Its identity.
  identity: ContentIdentity,
  /// Its length.
  len: u64,
  /// Whether the content store holds it whole.
  whole: bool,
  /// Whether the replay reads it: the checkpoint's, and a chain entry's run its apply does not name whole (A-887,
  /// `Increment::replay_reads`). One no replay reads is never brought back, but is let go where it is found whole (TSan
  /// diags 5 and 7: a new file's text, named whole by its entry, restored whole and never let go).
  read: bool,
}

/// The texts green `green`'s checkpoint (A-869) and chain entries name, each once ([`Named`]).
fn named_texts(state: &ShardState, green: slates_db::catalog::VolumeId) -> Vec<Named> {
  let mut wanted: Vec<Named> = Vec::new();
  let mut seen: std::collections::BTreeMap<ContentIdentity, usize> =
    std::collections::BTreeMap::new();
  // Held whole, or brought: a restored store keeps the name of a text whose window was let go, and the restore and the
  // replay read every byte (codex-review's restart of 2026-11-22: r1 fenced `ContentMissing` for one six-byte window).
  let mut want = |identity: slates_merge::named::Identity, read: bool| {
    if let Some(at) = seen.get(&identity.hash) {
      if let Some(named) = wanted.get_mut(*at) {
        named.read |= read;
      }
      return;
    }
    let whole = state
      .vcs_stores
      .content()
      .is_some_and(|content| content.holds_whole(&slates_vcs::ContentId(identity.hash)));
    seen.insert(identity.hash, wanted.len());
    wanted.push(Named {
      identity: identity.hash,
      len: identity.len,
      whole,
      read,
    });
  };
  let partition = state.db.partition();
  if let Some((_, named)) = partition.green_checkpoint(green)
    && let Some(bytes) = crate::merge_service::checkpoint_bytes(state, green, &named)
    && let Ok(checkpoint) = slates_merge::checkpoint::Checkpoint::decode(&bytes)
  {
    for file in &checkpoint.named {
      want(file.identity, true);
    }
  }
  for bytes in partition.green_chain(green).iter() {
    if slates_merge::push::DeferredPush::is_record(bytes) {
      continue;
    }
    let Ok((inputs, carried)) = slates_merge::chain_entry::placement(bytes) else {
      continue;
    };
    let increment = match carried {
      Some(carried) => Cow::Borrowed(carried),
      None => match crate::merge_service::increment_of(state, green, &inputs) {
        Some(increment) => increment,
        None => continue,
      },
    };
    let Ok(entry) = slates_merge::chain_entry::decode(bytes, &increment) else {
      continue;
    };
    // A run the replay's apply names whole is never read for it (A-887, `Increment::replay_reads`): nothing to bring,
    // but named all the same.
    let reads = entry.increment.replay_reads(&entry.applied);
    for (at, run) in entry.increment.named.runs.iter().enumerate() {
      want(run.identity, reads.get(at).copied().unwrap_or(true));
    }
  }
  wanted
}

/// Counter: the bytes a reader that needs a text whole brought through the node's changeset store ([`bring_whole`]: a
/// commit's increment, a copy's restore, a hook view, an import's delta base). Format: a counter name in the status
/// report.
pub(crate) const BYTES_BROUGHT: &str = "vcs_store.svn_texts.bytes_brought";

/// Lets go the reader's hold on the piece `wanted` it fetched ([`fetch_piece`]), demoting the last
/// hold into the bounded, budget-charged LRU base-text cache under live admission headroom.
pub(crate) fn let_go(state: &mut ShardState, wanted: slates_svn::reads::Wanted) {
  let key = (wanted.text, wanted.offset);
  let removed = {
    let pieces = &mut state.vcs_stores.svn_pieces;
    let remove = if let Some(held) = pieces.pinned.get_mut(&key) {
      held.1 = held.1.saturating_sub(1);
      held.1 == 0
    } else {
      false
    };
    if remove {
      pieces.pinned.remove(&key).map(|(bytes, _)| bytes)
    } else {
      None
    }
  };
  if let Some(bytes) = removed {
    crate::content_holder::charge_held(state);
    let ceiling = piece_cache_ceiling(state);
    let ShardState {
      store, vcs_stores, ..
    } = state;
    let _ = vcs_stores
      .svn_pieces
      .insert_cached(&mut store.budget, key, bytes, ceiling);
  }
}

/// The Subversion sources' texts (module docs, "Reading"): the green's held table first, then the records.
pub(crate) struct HeadTexts<'a> {
  /// The repository's green, when it is held here.
  pub(crate) green: Option<&'a Green>,
  /// The shard's content store, its chunks lent (`crate::vcs_store::lent_state`): where a text a commit stored lives
  /// (§4.17.1 "A push's intake"; the records keep it as a reference).
  pub(crate) store: Option<&'a slates_vcs::ContentStore>,
  /// The repository's records.
  pub(crate) records: &'a SvnRecords,
  /// The pieces waiting drives fetched through the node's store, where a reader that can wait reads a stored text the
  /// content store does not hold ([`fetch_piece`]); none for a reader that cannot wait.
  pub(crate) pieces: Option<&'a Pieces>,
}

/// The bytes of the text `green` holds under `identity` (A-716's table), where it holds its bytes: a text it holds by
/// its content-plane object alone (A-760 (b) 4b) is read where the records keep it stored, the content store, by the
/// same identity, as any text the green does not hold is.
fn held_bytes<'g>(
  green: &'g slates_merge::engine::Green,
  identity: &ContentIdentity,
) -> Option<&'g [u8]> {
  green
    .held(identity)
    .and_then(|content| content.bytes().ok())
}

impl HeadTexts<'_> {
  /// The length of text `identity` where it is read from the content store: a text the records keep stored, or one the
  /// green holds by its object's name alone (A-760 (b) 4c: a text a batch staged and has not landed yet, which the
  /// records do not name stored, is read from the content store all the same).
  fn stored_len(&self, identity: &ContentIdentity) -> Option<u64> {
    self
      .records
      .stored_len(identity)
      .or_else(|| match self.green?.held(identity)? {
        slates_merge::engine::Content::Named(object) => Some(object.len),
        slates_merge::engine::Content::Bytes(_) => None,
      })
  }
}

impl TextSource for HeadTexts<'_> {
  /// The head's text from the green; any other from where the records keep it (module docs, "Reading").
  fn text(&self, identity: &ContentIdentity) -> Option<Cow<'_, [u8]>> {
    if let Some(bytes) = self.green.and_then(|green| held_bytes(green, identity)) {
      return Some(Cow::Borrowed(bytes));
    }
    match self.stored_len(identity) {
      Some(len) => {
        let store = self.store?;
        let id = slates_vcs::ContentId(*identity);
        store.object_bytes(&store.root_of(&id), len).map(Cow::Owned)
      }
      None => self.records.text(identity),
    }
  }

  /// The text from `offset`, a piece at a time (a fetch's read, main's order after w-bugs' runs 10/11): from the green,
  /// borrowed to the text's end; else the content store's window holding `offset`; else the records' own bytes from it.
  /// Nothing is made whole.
  fn text_at(&self, identity: &ContentIdentity, offset: u64) -> Option<Cow<'_, [u8]>> {
    if let Some(bytes) = self.green.and_then(|green| held_bytes(green, identity)) {
      return bytes
        .get(usize::try_from(offset).ok()?..)
        .map(Cow::Borrowed);
    }
    match self.stored_len(identity) {
      Some(len) => {
        if offset >= len {
          return (offset == len).then_some(Cow::Borrowed(&[]));
        }
        let held = self
          .store
          .and_then(|store| store.run_at(&slates_vcs::ContentId(*identity), len, offset));
        // A stored text the content store does not hold is read through the node's store (C2 stage B part 2).
        held.or_else(|| self.pieces?.at(identity, offset).map(Cow::Borrowed))
      }
      None => self.records.text_at(identity, offset).map(Cow::Owned),
    }
  }

  /// A stored text's piece neither the green, the content store nor the fetched pieces hold, for a reader that can
  /// wait: it is read through the node's changeset store (C2 stage B part 2; [`fetch_piece`]).
  fn fetchable(&self, identity: &ContentIdentity, offset: u64) -> bool {
    self.pieces.is_some()
      && self
        .records
        .stored_len(identity)
        .is_some_and(|len| offset < len)
      && self.text_at(identity, offset).is_none()
  }

  /// [`TextSource::text_at`] for a reader keeping `cache` across its steps: the green's and the content store's runs
  /// lent in place as `text_at` lends them; a text the records hold, lent in place from them.
  fn text_in<'a>(
    &'a self,
    identity: &ContentIdentity,
    offset: u64,
    cache: &'a mut slates_svn::reads::WindowCache,
  ) -> Option<Cow<'a, [u8]>> {
    let kept_by_records = self.stored_len(identity).is_none()
      && self
        .green
        .and_then(|green| held_bytes(green, identity))
        .is_none();
    if kept_by_records {
      return self.records.text_in(identity, offset, cache);
    }
    self.text_at(identity, offset)
  }

  /// A step of the same order: the green's held text a window's room copied, the content store's a window of the
  /// store read (`ContentStore::window_at`, from the window the bytes read so far reach), the records' own bytes a
  /// window's room copied.
  fn read_step(&self, identity: &ContentIdentity, reading: &mut TextReading) -> Option<bool> {
    if let Some(bytes) = self.green.and_then(|green| held_bytes(green, identity)) {
      return Some(reading.copy_step(bytes));
    }
    let Some(len) = self.stored_len(identity) else {
      return TextSource::read_step(self.records, identity, reading);
    };
    let read = reading.read();
    if read >= len {
      return Some(true);
    }
    let wanted = usize::try_from(len.saturating_sub(read)).ok()?;
    // A stored text is read from the content store; one it does not hold, through the node's store (C2 stage B part 2):
    // the piece a waiting reader fetched.
    if let Some(store) = self.store {
      let root = store.root_of(&slates_vcs::ContentId(*identity));
      let window = u64::try_from(store.window()).ok()?;
      if let Some(piece) = store.window_at(&root, len, read.checked_div(window)?) {
        let skip = usize::try_from(read.checked_rem(window)?).ok()?;
        let rest = piece.get(skip..)?;
        return Some(reading.append(rest.get(..wanted).unwrap_or(rest), len));
      }
    }
    let rest = self.pieces?.at(identity, read)?;
    Some(reading.append(rest.get(..wanted).unwrap_or(rest), len))
  }
}

/// What a Subversion repository's sessions read (§4.17.4; main's ruling (B)): its records, with their texts read through
/// [`HeadTexts`].
pub(crate) type SvnView<'a> = slates_svn::migration::WithTexts<'a, HeadTexts<'a>>;

/// A file's text identity and its path in the green, as a walk finds it.
pub(crate) type FileText = (ContentIdentity, String);

/// The files at and beneath `path` in `revision`, each with its text, appended to `out` in byte order; a file with no
/// text (empty) is left out. A path the index cannot read adds nothing. [`FilesWalk::tree`] run to its end.
fn files_at(index: &Index, path: &str, revision: u64, out: &mut Vec<FileText>) {
  FilesWalk::tree(path, revision).run(index, out);
}

/// A walk of the files a path holds in a revision, a node a unit (A-920 9a: a copied or deleted tree's 9,000 files
/// walked in one unit of a staging step, 21-31 ms, debug): [`files_at`]'s, and a single file's, resumable between units.
/// A directory's children are read a child a unit through the index's cursor ([`Index::listing_after`]), never listed
/// whole in one (A-920: a directory of 9,000 files listed, sorted and its paths made in one unit, 1.8 ms debug).
#[derive(Debug)]
pub(crate) struct FilesWalk {
  /// The revision it reads.
  revision: u64,
  /// What is left to visit, the next last: paths, and directories being listed from their last child.
  stack: Vec<Visit>,
  /// Whether a directory's children are walked: a tree's walk, not a single file's.
  tree: bool,
}

impl FilesWalk {
  /// The walk of the files at and beneath `path` in `revision`, in byte order ([`files_at`]).
  pub(crate) fn tree(path: &str, revision: u64) -> FilesWalk {
    FilesWalk {
      revision,
      stack: vec![Visit::Path(path.to_owned())],
      tree: true,
    }
  }

  /// The walk of the file at `path` in `revision` alone: a directory there adds nothing.
  pub(crate) fn file(path: &str, revision: u64) -> FilesWalk {
    FilesWalk {
      revision,
      stack: vec![Visit::Path(path.to_owned())],
      tree: false,
    }
  }

  /// One unit of the walk: a path visited (a file's text appended to `out`, none for an empty file or a path the
  /// index cannot read; a directory's listing put next), or a directory's next child read and put next, the directory
  /// after it, so its children are visited in byte order, each one's tree before the next. Whether the walk has ended.
  pub(crate) fn step(&mut self, index: &Index, out: &mut Vec<FileText>) -> bool {
    match self.stack.pop() {
      Some(Visit::Path(at)) => {
        if let Ok(Some(node)) = index.node(&at, self.revision) {
          match node.kind() {
            NodeKind::File => {
              if let Some(text) = node.text() {
                out.push((text.identity, green_path(&at).to_owned()));
              }
            }
            NodeKind::Directory if self.tree => self.stack.push(Visit::Listing(at, None)),
            NodeKind::Directory => {}
          }
        }
      }
      Some(Visit::Listing(dir, after)) => self.next_child(index, dir, after),
      None => {}
    }
    self.stack.is_empty()
  }

  /// The walk run to its end.
  fn run(mut self, index: &Index, out: &mut Vec<FileText>) {
    while !self.step(index, out) {}
  }

  /// The child of the directory `dir` after `after` (its first without one) put next on the walk, the directory's
  /// listing after it beneath: nothing once none is left.
  fn next_child(&mut self, index: &Index, dir: String, after: Option<String>) {
    let Ok(Some((listed, _))) = index.listing_after(&dir, self.revision, after.as_deref(), 1)
    else {
      return;
    };
    let Some((name, _)) = listed.into_iter().next() else {
      return;
    };
    let path = if dir == "/" {
      format!("/{name}")
    } else {
      format!("{dir}/{name}")
    };
    self.stack.push(Visit::Listing(dir, Some(name)));
    self.stack.push(Visit::Path(path));
  }
}

/// What a [`FilesWalk`] has left to visit.
#[derive(Debug)]
enum Visit {
  /// A path.
  Path(String),
  /// A directory's children, from the one after this name (its first without one).
  Listing(String, Option<String>),
}

/// A Subversion path's place in the green: without its leading `/`.
fn green_path(path: &str) -> &str {
  path.strip_prefix('/').unwrap_or(path)
}

/// The texts the paths `changes` changes held at `youngest`, before the revision applies: a modified file's, and every
/// file's at or beneath a deleted or replaced path.
pub(crate) fn released_before(
  records: &SvnRecords,
  changes: &[ChangedPath],
  youngest: u64,
) -> Vec<FileText> {
  let mut released = Vec::new();
  for change in changes {
    released_by(records, change, youngest, &mut released);
  }
  once_a_path(released)
}

/// [`released_before`]'s one row, `change`: the texts it lets go at `youngest`, added to `released` (A-920 piece 5, a
/// row a unit of a staging step).
pub(crate) fn released_by(
  records: &SvnRecords,
  change: &ChangedPath,
  youngest: u64,
  released: &mut Vec<FileText>,
) {
  if let Some(walk) = released_walk(change, youngest) {
    walk.run(records.index(), released);
  }
}

/// [`released_by`]'s walk of `change` at `youngest`, a node a unit (A-920 9a): every file at or beneath a deleted or
/// replaced path, a modified file alone, none for an addition.
pub(crate) fn released_walk(change: &ChangedPath, youngest: u64) -> Option<FilesWalk> {
  match change.action {
    Action::Delete | Action::Replace => Some(FilesWalk::tree(&change.path, youngest)),
    Action::Modify => Some(FilesWalk::file(&change.path, youngest)),
    Action::Add => None,
  }
}

/// The texts the paths `changes` changes hold at `revision`, once it applied: a modified file's, and every file's at or
/// beneath an added or replaced path (a copied directory's files with it).
pub(crate) fn held_after(
  records: &SvnRecords,
  changes: &[ChangedPath],
  revision: u64,
) -> Vec<FileText> {
  let mut held = Vec::new();
  for change in changes {
    held_by(records, change, revision, &mut held);
  }
  once_a_path(held)
}

/// [`held_after`]'s one row, `change`: the texts it holds at `revision`, added to `held` (A-920 piece 5, a row a unit of
/// a staging step).
pub(crate) fn held_by(
  records: &SvnRecords,
  change: &ChangedPath,
  revision: u64,
  held: &mut Vec<FileText>,
) {
  if let Some(walk) = held_walk(change, revision) {
    walk.run(records.index(), held);
  }
}

/// [`held_by`]'s walk of `change` at `revision`, a node a unit (A-920 9a): every file at or beneath an added or
/// replaced path, a modified file alone, none for a deletion.
pub(crate) fn held_walk(change: &ChangedPath, revision: u64) -> Option<FilesWalk> {
  match change.action {
    Action::Add | Action::Replace => Some(FilesWalk::tree(&change.path, revision)),
    Action::Modify => Some(FilesWalk::file(&change.path, revision)),
    Action::Delete => None,
  }
}

/// `files` with each path once, in byte order: a path two rows reach (a file changed beneath a directory the same
/// revision copied) holds its text once.
fn once_a_path(files: Vec<FileText>) -> Vec<FileText> {
  let by_path: std::collections::BTreeMap<String, ContentIdentity> = files
    .into_iter()
    .map(|(identity, path)| (path, identity))
    .collect();
  by_path
    .into_iter()
    .map(|(path, identity)| (identity, path))
    .collect()
}

/// Sets the green's held room from what the shard could admit now (module docs, "Room").
fn set_room(state: &mut ShardState, green: DbVolumeId) {
  let room = usize::try_from(state.store.admittable() / ENTRY_BYTES).unwrap_or(usize::MAX);
  if let Some(mut engine) = state.greens.get_mut(&green) {
    let held = engine.held_count();
    engine.set_held_room(held.saturating_add(room));
  }
}

/// A landed revision followed in the green's held table: each of `released` let go, then each of `held` held by its
/// path, the head's file's own block. A refusal is counted, and that text read from the records.
pub(crate) fn follow(
  state: &mut ShardState,
  green: DbVolumeId,
  released: &[FileText],
  held: &[FileText],
) {
  let mut at = 0;
  follow_some(state, green, (released, held), (&mut at, u64::MAX));
}

/// [`follow`] a slice at a time (goal 93: an import's landing followed 9,000 paths in one step): from `at`, a place
/// among `released` then `held`, until the shard's clock passes `deadline_ns`, at least one; `at` moved past those
/// followed. Whether every one is followed. The held room is set at the first.
pub(crate) fn follow_some(
  state: &mut ShardState,
  green: DbVolumeId,
  (released, held): (&[FileText], &[FileText]),
  (at, deadline_ns): (&mut usize, u64),
) -> bool {
  if *at == 0 {
    set_room(state, green);
  }
  let total = released.len().saturating_add(held.len());
  let (mut refused, mut holds) = (0u64, 0u64);
  if let Some(mut engine) = state.greens.get_mut(&green) {
    while *at < total {
      let place = *at;
      *at = place.saturating_add(1);
      match place.checked_sub(released.len()) {
        None => {
          if let Some((identity, _)) = released.get(place)
            && engine.release_held(identity).is_err()
          {
            refused = refused.saturating_add(1);
          }
        }
        Some(place) => {
          if let Some((identity, path)) = held.get(place) {
            match engine.hold_path(*identity, path) {
              Ok(()) => holds = holds.saturating_add(1),
              Err(_) => refused = refused.saturating_add(1),
            }
          }
        }
      }
      if slates_rt::futures::now_ns() >= deadline_ns {
        break;
      }
    }
  } else {
    *at = total;
  }
  state.count(HELD, holds);
  state.count(REFUSED, refused);
  *at >= total
}

/// Holds every file of repository `id`'s head in its green, in byte order, where the green holds none (module docs: a
/// green a recovery made again). A green that holds texts already keeps its table.
pub(crate) fn rehold_head(state: &mut ShardState, id: RepositoryId, green: DbVolumeId) {
  let fresh = state
    .greens
    .get(&green)
    .is_some_and(|engine| engine.held_count() == 0);
  if !fresh {
    return;
  }
  let Some(records) = state.vcs_stores.subversion_records(id) else {
    return;
  };
  let mut head = Vec::new();
  files_at(records.index(), "/", records.youngest(), &mut head);
  follow(state, green, &[], &head);
}

#[cfg(test)]
mod tests {
  use super::*;
  use slates_svn::migration::Room;

  /// A-865. Withhold admission between reading a landed text and finishing its object. Finishing
  /// refuses, and the first completed window must no longer consume room or answer a read.
  #[test]
  fn a_refused_subversion_text_bring_returns_its_completed_windows() {
    let daemon = crate::daemon::audit_daemon_configured(|_| {});
    let (finished, before, after, still_readable, window) =
      crate::daemon::observe_first(&daemon, |state| {
        let window = state.store.content.chunk_bytes();
        state.vcs_stores.content_made(window).unwrap();
        let before = state.vcs_stores.content().unwrap().used();
        let mut text = vec![b'x'; window];
        let leaf = slates_vcs::ContentId::of(&text);
        text.push(b'y');
        let len = text.len() as u64;
        let mut writing = None;
        assert!(put_brought(state, (&mut writing, len), &text));
        let hold = state.store.budget.hold();
        let room = state.store.admittable();
        state.store.budget.set_hold(hold.saturating_add(room));
        let finished = finish_brought(state, writing, (len, len), *blake3::hash(&text).as_bytes());
        state.store.budget.set_hold(hold);
        let (after, still_readable) = crate::vcs_store::within_budget(state, 0, |stores| {
          let content = stores.content().unwrap();
          (content.used(), content.bytes_of(&leaf).is_some())
        });
        (finished, before, after, still_readable, window)
      });
    daemon.stop();
    assert!(!finished, "the final byte exceeded admission");
    assert_eq!(
      (after, still_readable),
      (before, false),
      "one refused text with a {window}-byte window"
    );
  }

  /// A-761 with main's item 2 of 2026-11-20 (a text read a bounded step at a time). Do: put a 10,000-byte text into a
  /// content store of 4,096-byte windows; land revision 1 with `/trunk/a.txt` naming that text as stored (the records
  /// keep its length, no bytes); read it through `HeadTexts` a step at a time, and whole. Expect: the text, in three
  /// steps, a store window each; the whole read the same bytes.
  #[test]
  fn a_stored_text_is_read_a_store_window_a_step() {
    let window = 4_096;
    let bytes: Vec<u8> = (0..10_000u32).map(|at| (at % 253) as u8).collect();
    let mut store = slates_vcs::ContentStore::new(1 << 20, window).unwrap();
    let put = store.put_object(&bytes).unwrap();
    let identity = *blake3::hash(&bytes).as_bytes();
    assert_eq!(put.0, identity);
    let uuid = slates_svn::dump::Uuid::parse(b"00000000-0000-4000-8000-00000000a761").unwrap();
    let room = Room {
      entries: 1 << 10,
      bytes: 1 << 20,
    };
    let mut records = SvnRecords::new(uuid, b"2026-11-20T00:00:00.000000Z", room).unwrap();
    let mut revision = crate::repository::svn_commit::tests::first();
    let file = revision
      .record
      .changes
      .iter_mut()
      .find(|row| row.path == "/trunk/a.txt")
      .unwrap();
    let alpha = file.text.unwrap().identity;
    file.text = Some(slates_svn::commit::drive::text_of(&bytes).unwrap());
    revision.contents.remove(&alpha);
    revision
      .stored
      .insert(identity, u64::try_from(bytes.len()).unwrap());
    // The revision's other texts stored too, as a landing stores them (the records keep none, A-842); not read here.
    let _ = records.take_texts(&mut revision);
    let checked = records.check(revision).unwrap();
    records.apply(checked).unwrap();
    let texts = HeadTexts {
      green: None,
      store: Some(&store),
      records: &records,
      pieces: None,
    };
    let mut reading = TextReading::new();
    let mut steps = 0;
    while !texts.read_step(&identity, &mut reading).unwrap() {
      steps += 1;
      assert!(steps < 10, "the reading never ended");
    }
    assert_eq!((steps + 1, reading.bytes()), (3, bytes.as_slice()));
    assert_eq!(texts.text(&identity).as_deref(), Some(bytes.as_slice()));
  }

  /// A-955 (`Pieces::cached` budget charging, LRU eviction, and stale-tick resilience): Do insert,
  /// replace after injecting a stale LRU tick, and trigger LRU eviction under a 1,024-byte region
  /// cap. Expect: `budget.retained()` equals `pieces.cached_bytes` at every step, stale LRU ticks
  /// are skipped without panicking or evicting newer entries, and the oldest real entry is evicted.
  #[test]
  fn pieces_cache_charges_budget_and_handles_stale_lru_ticks() {
    let mut budget = slates_mem::budget::ShardBudget::new(2_048, 0);
    let mut pieces = Pieces::default();
    let id_a = *blake3::hash(b"piece-a").as_bytes();
    let id_b = *blake3::hash(b"piece-b").as_bytes();
    let id_c = *blake3::hash(b"piece-c").as_bytes();

    let inserted_ab = (
      pieces.insert_cached(&mut budget, (id_a, 0), vec![1u8; 400], 1_024),
      pieces.insert_cached(&mut budget, (id_b, 0), vec![2u8; 400], 1_024),
    );
    pieces.lru.insert((0, id_a, 0));
    let replaced_a = pieces.insert_cached(&mut budget, (id_a, 0), vec![3u8; 300], 1_024);
    let after_replace = (pieces.cached_bytes, budget.retained());
    let inserted_c = pieces.insert_cached(&mut budget, (id_c, 0), vec![4u8; 500], 1_024);

    assert_eq!(
      (inserted_ab, replaced_a, inserted_c),
      ((true, true), true, true)
    );
    assert_eq!(after_replace, (700, 700));
    assert_eq!((pieces.cached_bytes, budget.retained()), (800, 800));
    assert_eq!(
      (
        pieces.at(&id_b, 0).is_none(),
        pieces.at(&id_a, 0),
        pieces.at(&id_c, 0)
      ),
      (true, Some(&[3u8; 300][..]), Some(&[4u8; 500][..]))
    );
  }

  /// A-955 (`Pieces::cached` promotion credit & pressure collapse): Do promote one cached piece
  /// into `pinned`, then set `ShardBudget` hold so `admittable() == 0` and attempt another insert.
  /// Expect: promotion credits the promoted piece's retention charge immediately, zero admittable
  /// room refuses the new insert and drains all remaining cached bytes back to `0` retention while
  /// keeping the pinned piece intact.
  #[test]
  fn pieces_cache_promotes_and_drains_under_budget_pressure() {
    let mut budget = slates_mem::budget::ShardBudget::new(2_048, 0);
    let mut pieces = Pieces::default();
    let id_a = *blake3::hash(b"piece-a").as_bytes();
    let id_b = *blake3::hash(b"piece-b").as_bytes();
    let id_c = *blake3::hash(b"piece-c").as_bytes();

    let seeded = (
      pieces.insert_cached(&mut budget, (id_a, 0), vec![3u8; 300], 1_024),
      pieces.insert_cached(&mut budget, (id_c, 0), vec![4u8; 500], 1_024),
    );
    let promoted = pieces.promote_cached(&mut budget, id_a, 0);
    let after_promote = (pieces.len(), pieces.cached_bytes, budget.retained());

    budget.set_hold(budget.admittable());
    let admittable_at_pressure = budget.admittable();
    let inserted_under_pressure =
      pieces.insert_cached(&mut budget, (id_b, 0), vec![5u8; 100], 1_024);

    assert_eq!(
      (
        seeded,
        promoted,
        admittable_at_pressure,
        inserted_under_pressure
      ),
      ((true, true), true, 0, false)
    );
    assert_eq!(after_promote, (1, 500, 500));
    assert_eq!((pieces.cached_bytes, budget.retained()), (0, 0));
    assert_eq!(
      (pieces.at(&id_c, 0).is_none(), pieces.at(&id_a, 0)),
      (true, Some(&[3u8; 300][..]))
    );
  }

  /// W12-E double-buffer budget bound & cancellation hygiene: Do fill active `Pieces::cached` with
  /// one half-ceiling batch (500 B of 1,024 B ceiling), reserve a second half-ceiling in-flight
  /// batch (500 B), verify active entries survive untouched and `cached + inflight <= ceiling`,
  /// verify inserting additional bytes respects `ceiling - inflight`, and drop/release the
  /// in-flight reservation. Expect: zero leaked `inflight_bytes` and exact `budget.retained()`
  /// parity throughout.
  #[test]
  fn pieces_inflight_reservation_bounds_cache_and_releases_cleanly_on_cancel() {
    let mut budget = slates_mem::budget::ShardBudget::new(2_048, 0);
    let mut pieces = Pieces::default();
    let ceiling = 1_024u64;
    let id_a = *blake3::hash(b"batch0-a").as_bytes();
    let id_b = *blake3::hash(b"batch0-b").as_bytes();
    let id_c = *blake3::hash(b"batch1-c").as_bytes();

    let seeded = (
      pieces.insert_cached(&mut budget, (id_a, 0), vec![1u8; 250], ceiling),
      pieces.insert_cached(&mut budget, (id_b, 0), vec![2u8; 250], ceiling),
      pieces.reserve_inflight(&mut budget, 500, ceiling),
    );
    let during = (
      pieces.cached_bytes(),
      pieces.inflight_bytes(),
      budget.retained(),
      pieces.at(&id_a, 0).is_some(),
      pieces.at(&id_b, 0).is_some(),
    );
    let over_cap = pieces.reserve_inflight(&mut budget, 600, ceiling);
    let inserted_c = pieces.insert_cached(&mut budget, (id_c, 0), vec![3u8; 300], ceiling);
    let total_during = pieces.cached_bytes() + pieces.inflight_bytes();
    let retained_during = budget.retained();

    pieces.release_inflight(&mut budget, 500);
    let after_cancel = (
      pieces.inflight_bytes(),
      budget.retained(),
      pieces.cached_bytes(),
    );
    pieces.evict_to(&mut budget, 0);
    let after_evict = (
      pieces.cached_bytes(),
      pieces.inflight_bytes(),
      budget.retained(),
    );

    assert_eq!(seeded, (true, true, true));
    assert_eq!(during, (500, 500, 1_000, true, true));
    assert_eq!((over_cap, inserted_c), (false, true));
    assert!(total_during <= ceiling);
    assert_eq!(retained_during, total_during);
    assert_eq!((after_cancel.0, after_cancel.1), (0, after_cancel.2));
    assert_eq!(after_evict, (0, 0, 0));
  }

  /// W12-E R1 P2 Blocker #4a (`Pieces::reserve_inflight` non-destructive refusal and budget-aware
  /// eviction): Do seed `ShardBudget::new(700, 0)` with 600 B of cached pieces, then (1) attempt an
  /// unfittable 800 B `reserve_inflight` within `region_cap = 1_024`, (2) set a pressure hold
  /// collapsing `admittable()` to 0 and attempt a 500 B `reserve_inflight`, and (3) release the
  /// hold and reserve 500 B when 2 × 300 B cached entries can be evicted to fit it. Expect:
  /// unfittable and pressure-held refusals return `false` WITHOUT evicting cached bytes
  /// (`cached_bytes == 600`), while the fittable 500 B reservation evicts stale cache and succeeds.
  #[test]
  fn pieces_reserve_inflight_preserves_cache_on_refusal_and_evicts_when_fittable() {
    let mut budget = slates_mem::budget::ShardBudget::new(700, 0);
    let mut pieces = Pieces::default();
    let id_a = *blake3::hash(b"r1-reserve-a").as_bytes();
    let id_b = *blake3::hash(b"r1-reserve-b").as_bytes();
    assert!(pieces.insert_cached(&mut budget, (id_a, 0), vec![1u8; 300], 1_024));
    assert!(pieces.insert_cached(&mut budget, (id_b, 0), vec![2u8; 300], 1_024));
    assert_eq!((pieces.cached_bytes(), budget.retained()), (600, 600));

    let refused_over_budget = pieces.reserve_inflight(&mut budget, 800, 1_024);
    assert!(!refused_over_budget, "800 B exceeds 700 B ShardBudget");
    assert_eq!(
      (
        pieces.cached_bytes(),
        pieces.inflight_bytes(),
        budget.retained()
      ),
      (600, 0, 600),
      "refused reserve_inflight must not destructively evict live cached entries"
    );

    budget.set_hold(budget.admittable());
    let refused_under_pressure = pieces.reserve_inflight(&mut budget, 500, 1_024);
    assert!(
      !refused_under_pressure,
      "pressure hold with zero admittable must refuse reserve_inflight"
    );
    assert_eq!(
      (
        pieces.cached_bytes(),
        pieces.inflight_bytes(),
        budget.retained()
      ),
      (600, 0, 600),
      "pressure-held refusal must preserve existing cache without destructive eviction"
    );

    budget.set_hold(0);
    let admitted = pieces.reserve_inflight(&mut budget, 500, 1_024);
    assert!(
      admitted,
      "500 B fits in 700 B ShardBudget once stale cache entries are evicted"
    );
    assert_eq!(
      (
        pieces.cached_bytes(),
        pieces.inflight_bytes(),
        budget.retained()
      ),
      (0, 500, 500)
    );
  }

  /// W12-E R1 P2 Blocker #4b (`Pieces::insert_cached` tight-budget accounting): Do create
  /// `ShardBudget::new(512, 0)` and insert 4 × 128 B cached entries with `region_cap = 1_024`.
  /// Expect: all 4 entries survive (`cached_bytes == 512`, `budget.retained() == 512`) with zero
  /// self-eviction from double-subtracting `cached_bytes`.
  #[test]
  fn pieces_insert_cached_does_not_self_evict_under_tight_budget() {
    let mut budget = slates_mem::budget::ShardBudget::new(512, 0);
    let mut pieces = Pieces::default();
    let ids = [
      *blake3::hash(b"tight-0").as_bytes(),
      *blake3::hash(b"tight-1").as_bytes(),
      *blake3::hash(b"tight-2").as_bytes(),
      *blake3::hash(b"tight-3").as_bytes(),
    ];
    for (idx, id) in ids.iter().enumerate() {
      let byte = u8::try_from(idx + 1).unwrap();
      assert!(
        pieces.insert_cached(&mut budget, (*id, 0), vec![byte; 128], 1_024),
        "entry {idx} must fit in 512 B ShardBudget"
      );
    }
    assert_eq!((pieces.cached_bytes(), budget.retained()), (512, 512));
    for (idx, id) in ids.iter().enumerate() {
      assert!(
        pieces.at(id, 0).is_some(),
        "entry {idx} must survive without self-eviction"
      );
    }
  }

  /// W12-E R1 P3 #1 (`reclaim_if_idle` inflight guard): Do seed cached pieces and an active
  /// `inflight_bytes` reservation on a shard with zero pinned pieces, call `reclaim_if_idle`, then
  /// release `inflight_bytes` and call `reclaim_if_idle` again. Expect: active `inflight_bytes`
  /// shields sibling cached entries from premature reclamation; once `inflight_bytes == 0`,
  /// `reclaim_if_idle` drains `cached_bytes` back to 0.
  #[test]
  fn reclaim_if_idle_preserves_cache_while_inflight_prefetch_is_active() {
    let daemon = crate::daemon::audit_daemon_configured(|_| {});
    let (during_inflight, after_release) = crate::daemon::observe_first(&daemon, |state| {
      let ceiling = piece_cache_ceiling(state);
      let grow = state.store.budget.deficit(ceiling);
      state.store.budget.extend(grow);
      let id = *blake3::hash(b"sibling-cached").as_bytes();
      let ShardState {
        store, vcs_stores, ..
      } = state;
      assert!(vcs_stores.svn_pieces.insert_cached(
        &mut store.budget,
        (id, 0),
        vec![7u8; 256],
        ceiling
      ));
      assert!(
        vcs_stores
          .svn_pieces
          .reserve_inflight(&mut store.budget, 256, ceiling)
      );
      reclaim_if_idle(state);
      let during = (
        state.vcs_stores.svn_pieces.cached_bytes(),
        state.vcs_stores.svn_pieces.inflight_bytes(),
      );
      let ShardState {
        store, vcs_stores, ..
      } = state;
      vcs_stores
        .svn_pieces
        .release_inflight(&mut store.budget, 256);
      reclaim_if_idle(state);
      let after = (
        state.vcs_stores.svn_pieces.cached_bytes(),
        state.vcs_stores.svn_pieces.inflight_bytes(),
      );
      (during, after)
    });
    daemon.stop();
    assert_eq!(
      during_inflight,
      (256, 256),
      "reclaim_if_idle must not wipe cached batch while another connection holds inflight_bytes"
    );
    assert_eq!(after_release, (0, 0));
  }

  /// W12-E R1 P2 #3 & P3 #3 (`prefetch_half_limits_in` 4 KiB-page cap): Do simulate a 4 KiB-page
  /// host with a multi-MiB half-ceiling budget where `max_bytes / page > 512`. Expect:
  /// `prefetch_half_limits_in` caps `max_items` at `UPCOMING_SCAN_CEILING` (256) so Batch K never
  /// starves Batch K + 1 out of `upcoming_texts_filtered`'s 512-entry double scan window.
  #[test]
  fn prefetch_half_limits_caps_max_items_to_upcoming_scan_ceiling_on_4k_pages() {
    let daemon = crate::daemon::audit_daemon_configured(|_| {});
    let (max_items, max_bytes) = crate::daemon::observe_first(&daemon, |state| {
      let saved_page = state.config.region.page;
      let saved_slots = state.config.region.slots;
      state.config.region.page = 4_096;
      state.config.region.slots = saved_slots.max(1).saturating_mul(4);
      let ceiling = piece_cache_ceiling(state);
      let grow = state.store.budget.deficit(ceiling.saturating_mul(2));
      state.store.budget.extend(grow);
      let limits = prefetch_half_limits_in(state);
      state.config.region.page = saved_page;
      state.config.region.slots = saved_slots;
      limits
    });
    daemon.stop();
    assert!(
      max_bytes / 4_096 > u64::try_from(slates_svn::report::drive::UPCOMING_SCAN_CEILING).unwrap(),
      "non-vacuity: 4 KiB pages across half_batch_cap ({max_bytes} B) must exceed UPCOMING_SCAN_CEILING"
    );
    assert_eq!(
      max_items,
      slates_svn::report::drive::UPCOMING_SCAN_CEILING,
      "prefetch_half_limits_in must cap max_items to UPCOMING_SCAN_CEILING on 4 KiB-page hosts"
    );
  }

  /// Helper: builds a minimal `SvnRecords` holding stored text lengths for `(id, len)` entries.
  fn records_with_stored_lengths(entries: &[(ContentIdentity, u64)]) -> SvnRecords {
    let uuid = slates_svn::dump::Uuid::parse(b"00000000-0000-4000-8000-00000000c201").unwrap();
    let room = Room {
      entries: 1 << 10,
      bytes: 1 << 20,
    };
    let mut records = SvnRecords::new(uuid, b"2026-12-08T00:00:00.000000Z", room).unwrap();
    let mut revision = crate::repository::svn_commit::tests::first();
    for &(identity, len) in entries {
      revision.stored.insert(identity, len);
    }
    let _ = records.take_texts(&mut revision);
    let checked = records.check(revision).unwrap();
    records.apply(checked).unwrap();
    records
  }

  /// W12-E R2 P2 Blocker #1a (`piece_cache_cap` / `SvnPrefetch::is_oversized` with active
  /// `inflight_bytes`): Do configure a `4 MiB` `ShardBudget` (`hold == 0`), capture launch-time
  /// `batch_cap` on an active `SvnPrefetch` with `cached = 1_750_000` and `inflight = 1_750_000`,
  /// and check `SvnPrefetch::is_oversized` for (1) a `400 KiB` file, (2) a file strictly larger
  /// than launch `batch_cap`, and (3) that oversized file once an admission pressure hold collapses
  /// `admittable()` to 0. Expect: `false` for `400 KiB`, `true` for `> launch batch_cap`, and
  /// `false` under admission hold, with `half_batch_cap` remaining stable while `inflight` is live.
  #[test]
  fn prefetch_oversized_check_does_not_false_positive_while_inflight_is_active() {
    let daemon = crate::daemon::audit_daemon_configured(|_| {});
    let repo_id = RepositoryId { bytes: [0x21; 16] };
    let id_400k = *blake3::hash(b"r2-file-400k").as_bytes();
    let id_huge = *blake3::hash(b"r2-file-huge").as_bytes();
    let len_400k = 400 * 1_024u64;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        let (saved_budget, saved_slots, launch_cap, half_during, slot) =
          crate::state::with_state(|state| {
            let saved_slots = state.config.region.slots;
            let min_slots = u32::try_from(
              (4 * 1_024 * 1_024u64).div_ceil(state.config.copy_slice_bytes().max(1)),
            )
            .unwrap_or(u32::MAX);
            state.config.region.slots = saved_slots.max(min_slots);
            let saved_budget = core::mem::replace(
              &mut state.store.budget,
              slates_mem::budget::ShardBudget::new(4 * 1_024 * 1_024, 0),
            );
            let ceiling = piece_cache_ceiling(state);
            assert!(
              ceiling >= 4 * 1_024 * 1_024,
              "non-vacuity: ceiling ({ceiling}) must be >= 4 MiB"
            );
            let id_cached = *blake3::hash(b"r2-cached-1750k").as_bytes();
            let ShardState {
              store, vcs_stores, ..
            } = state;
            assert!(vcs_stores.svn_pieces.insert_cached(
              &mut store.budget,
              (id_cached, 0),
              vec![1u8; 1_750_000],
              ceiling,
            ));
            let launch_cap = half_batch_cap(state);
            let len_huge = launch_cap.saturating_add(1);
            let records = records_with_stored_lengths(&[(id_400k, len_400k), (id_huge, len_huge)]);
            state.vcs_stores.entries.insert(
              repo_id,
              super::super::RepositoryStore::Subversion(Box::new(super::super::SvnStore {
                records: Some(records),
                ..super::super::SvnStore::default()
              })),
            );
            let ShardState {
              store, vcs_stores, ..
            } = state;
            assert!(
              vcs_stores
                .svn_pieces
                .reserve_inflight(&mut store.budget, 1_750_000, ceiling)
            );
            let half_during = half_batch_cap(state);
            let slot = SvnPrefetch {
              repository: repo_id,
              batch_cap: launch_cap,
              state: PrefetchState::Ready {
                entries: Vec::new(),
              },
              lease: PrefetchLease {
                reserved: 1_750_000,
              },
            };
            (saved_budget, saved_slots, launch_cap, half_during, slot)
          })
          .unwrap();

        let oversized_400k = slot.is_oversized(repo_id, None, &id_400k);
        let oversized_huge = slot.is_oversized(repo_id, None, &id_huge);
        let _ = crate::state::with_state(|state| {
          let hold = state.store.budget.admittable().max(1);
          state.store.budget.set_hold(hold);
        });
        let oversized_under_hold = slot.is_oversized(repo_id, None, &id_huge);
        drop(slot);
        let remaining_inflight = crate::state::with_state(|state| {
          let inflight = state.vcs_stores.svn_pieces.inflight_bytes();
          let ShardState {
            store, vcs_stores, ..
          } = state;
          vcs_stores.svn_pieces.evict_to(&mut store.budget, 0);
          vcs_stores.entries.remove(&repo_id);
          store.budget = saved_budget;
          state.config.region.slots = saved_slots;
          inflight
        })
        .unwrap();
        let _ = tx.send((
          launch_cap,
          half_during,
          oversized_400k,
          oversized_huge,
          oversized_under_hold,
          remaining_inflight,
        ));
      })
      .unwrap();
      slates_rt::futures::detach(task).unwrap();
    });
    let (launch_cap, half_during, oversized_400k, oversized_huge, oversized_under_hold, inflight) =
      rx.recv_timeout(std::time::Duration::from_secs(10))
        .expect("oversized check task completed");
    daemon.stop();
    assert_eq!(launch_cap, 2 * 1_024 * 1_024);
    assert!(
      half_during > len_400k,
      "half_batch_cap with live cached+inflight must reflect cache_budget_room, not raw admittable (got {half_during})"
    );
    assert!(
      !oversized_400k,
      "400 KiB file must not be falsely treated as oversized while inflight_bytes is live"
    );
    assert!(
      oversized_huge,
      "file strictly larger than launch batch_cap ({launch_cap} B) must be classified oversized"
    );
    assert!(
      !oversized_under_hold,
      "admission pressure hold with zero admittable must return false so active prefetch drops"
    );
    assert_eq!(
      inflight, 0,
      "dropping SvnPrefetch must release inflight_bytes"
    );
  }

  /// W12-E R2 P2 Blocker #1b (`piece_cache_cap` Zeno collapse on tight `2 MiB` budget):
  /// Do configure a `2 MiB` `ShardBudget` (`hold == 0`) and iteratively install `half_batch_cap`
  /// batches via `install_prefetched` across 10 batches. Expect: `half_batch_cap` stays stable
  /// (`>= 512 KiB`) across all 10 batches rather than collapsing geometrically toward 0.
  #[test]
  fn piece_cache_cap_does_not_zeno_collapse_across_iterative_prefetches_on_tight_budget() {
    let daemon = crate::daemon::audit_daemon_configured(|_| {});
    let caps = crate::daemon::observe_first(&daemon, |state| {
      let saved_slots = state.config.region.slots;
      let min_slots =
        u32::try_from((4 * 1_024 * 1_024u64).div_ceil(state.config.copy_slice_bytes().max(1)))
          .unwrap_or(u32::MAX);
      state.config.region.slots = saved_slots.max(min_slots);
      let saved_budget = core::mem::replace(
        &mut state.store.budget,
        slates_mem::budget::ShardBudget::new(2 * 1_024 * 1_024, 0),
      );
      assert!(
        state.store.budget.capacity() <= piece_cache_ceiling(state),
        "non-vacuity: tight 2 MiB budget must be <= piece_cache_ceiling"
      );
      let mut observed = Vec::new();
      for batch_idx in 0u32..10 {
        let cap = half_batch_cap(state);
        observed.push(cap);
        let id = *blake3::hash(&batch_idx.to_le_bytes()).as_bytes();
        let size = usize::try_from(cap).unwrap();
        if size > 0 {
          let added = install_prefetched(state, vec![(id, vec![0x5Au8; size])]);
          assert_eq!(added, 1, "batch {batch_idx} of {size} B must install");
        }
      }
      let ShardState {
        store, vcs_stores, ..
      } = state;
      vcs_stores.svn_pieces.evict_to(&mut store.budget, 0);
      store.budget = saved_budget;
      state.config.region.slots = saved_slots;
      observed
    });
    daemon.stop();
    let floor = 512 * 1_024u64;
    for (idx, &cap) in caps.iter().enumerate() {
      assert!(
        cap >= floor,
        "batch {idx} half_batch_cap collapsed to {cap} B (< {floor} B); caps={caps:?}"
      );
    }
  }

  /// R2 P1-3 red-first test (`SvnPrefetch::is_oversized` and `plan_prefetch` must route through
  /// `lend_held_in` / `lend_in`, never raw `subversion_records`): Do (a) mark a served repository
  /// as actively importing via `svn_import::begin` and verify both `is_oversized` and
  /// `plan_prefetch` refuse (`false` / `None`) when `held == None`; and (b) acquire an `SvnHold`,
  /// free the live repository store via `vcs_store::free`, and verify both `is_oversized` and
  /// `plan_prefetch` still succeed via the held generation.
  #[test]
  fn r2_p1_3_is_oversized_and_plan_prefetch_honor_svnhold_and_refuse_importing() {
    let store = crate::test_store::TestStore::start("r2-p1-3");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x33; 16] };
    let id_small_a = *blake3::hash(b"r2-p1-3-small-a").as_bytes();
    let id_small_b = *blake3::hash(b"r2-p1-3-small-b").as_bytes();
    let id_huge = *blake3::hash(b"r2-p1-3-huge").as_bytes();
    let len_small = 1_024u64;

    let (
      disk_some,
      raw_cap,
      live_oversized,
      live_planned,
      imp_oversized,
      imp_planned,
      held_oversized,
      held_planned,
      after_free_cap,
    ) = crate::daemon::observe_first(&daemon, move |state| {
      let saved_slots = state.config.region.slots;
      let min_slots =
        u32::try_from((4 * 1_024 * 1_024u64).div_ceil(state.config.copy_slice_bytes().max(1)))
          .unwrap_or(u32::MAX);
      state.config.region.slots = saved_slots.max(min_slots);
      let saved_budget = core::mem::replace(
        &mut state.store.budget,
        slates_mem::budget::ShardBudget::new(4 * 1_024 * 1_024, 0),
      );
      let disk_some = state.vcs_disk.is_some();
      let raw_cap = half_batch_cap(state);
      let batch_cap = raw_cap.max(4096);
      let len_huge = batch_cap.saturating_add(4096);
      let records = records_with_stored_lengths(&[
        (id_small_a, len_small),
        (id_small_b, len_small),
        (id_huge, len_huge),
      ]);
      state.vcs_stores.entries.insert(
        repo_id,
        super::super::RepositoryStore::Subversion(Box::new(super::super::SvnStore {
          records: Some(records),
          ..super::super::SvnStore::default()
        })),
      );
      let slot = SvnPrefetch {
        repository: repo_id,
        batch_cap,
        state: PrefetchState::Ready {
          entries: Vec::new(),
        },
        lease: PrefetchLease::empty(),
      };
      let live_oversized = slot.is_oversized_in(state, repo_id, None, &id_huge);
      let live_planned = plan_prefetch(
        state,
        repo_id,
        None,
        slates_svn::reads::Wanted {
          text: id_small_a,
          offset: 0,
        },
        vec![id_small_b],
      )
      .is_some();

      // Case (a): start a real in-progress SVN import on `repo_id` via `SimHost`; with
      // `held == None`, both `is_oversized_in` and `plan_prefetch` must route through `lend_in`
      // and refuse while `importing(repo_id)` is true.
      let (host, root) =
        super::super::svn_import::tests::host_holding(b"SVN-fs-dump-format-version: 2\n\n");
      let principal = slates_db::catalog::Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1,
      };
      super::super::svn_import::begin(
        state,
        (&principal, repo_id),
        (Box::new(host), root, super::super::svn_import::tests::DUMP),
      )
      .expect("begin import");
      assert!(
        state.vcs_stores.importing(repo_id),
        "non-vacuity: repo must be marked importing"
      );
      let imp_oversized = slot.is_oversized_in(state, repo_id, None, &id_huge);
      let imp_planned = plan_prefetch(
        state,
        repo_id,
        None,
        slates_svn::reads::Wanted {
          text: id_small_a,
          offset: 0,
        },
        vec![id_small_b],
      )
      .is_some();
      state.vcs_stores.svn_imports.remove(&repo_id);

      // Case (b): acquire an `SvnHold`, then free the live repository store via
      // `vcs_store::free`; with `Some(&hold)`, both `is_oversized_in` and `plan_prefetch` must
      // read from the held generation via `lend_held_in` even after the live store is gone.
      let hold = super::super::svn_view::hold_in(state, repo_id).expect("hold served repo");
      crate::vcs_store::free(state, repo_id);
      assert!(
        state.vcs_stores.subversion_records(repo_id).is_none(),
        "non-vacuity: live store must be freed while hold stays active"
      );
      let after_free_cap = half_batch_cap(state);
      let held_oversized = slot.is_oversized_in(state, repo_id, Some(&hold), &id_huge);
      let held_planned = plan_prefetch(
        state,
        repo_id,
        Some(&hold),
        slates_svn::reads::Wanted {
          text: id_small_a,
          offset: 0,
        },
        vec![id_small_b],
      )
      .is_some();
      hold.give_back(state);
      state.store.budget = saved_budget;
      state.config.region.slots = saved_slots;
      (
        disk_some,
        raw_cap,
        live_oversized,
        live_planned,
        imp_oversized,
        imp_planned,
        held_oversized,
        held_planned,
        after_free_cap,
      )
    });
    daemon.stop();
    drop(store);
    assert!(
      disk_some && live_oversized && live_planned,
      "non-vacuity: served repo must allow oversized+plan_prefetch before import (disk={disk_some}, raw_cap={raw_cap}, live_oversized={live_oversized}, live_planned={live_planned}, after_free_cap={after_free_cap})"
    );
    assert!(
      !imp_oversized,
      "is_oversized_in must refuse importing repository (lend_in enforces !importing)"
    );
    assert!(
      !imp_planned,
      "plan_prefetch must refuse importing repository (lend_in enforces !importing)"
    );
    assert!(
      held_oversized,
      "is_oversized_in must honor active SvnHold generation after live store is freed"
    );
    assert!(
      held_planned,
      "plan_prefetch must honor active SvnHold generation after live store is freed (after_free_cap={after_free_cap})"
    );
  }

  /// Builds a deterministic test payload byte vector of `len` bytes seeded by `tag`.
  fn make_text_bytes(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
      .map(|at| u8::try_from((at.wrapping_mul(31).wrapping_add(usize::from(tag))) % 251).unwrap())
      .collect()
  }

  /// Encodes one `slates_store::texts::apply_into` hunk replacing `[start..end)` with `replacement`.
  fn encode_delta_hunk(start: u32, end: u32, replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + replacement.len());
    out.extend_from_slice(&start.to_be_bytes());
    out.extend_from_slice(&end.to_be_bytes());
    out.extend_from_slice(&u32::try_from(replacement.len()).unwrap().to_be_bytes());
    out.extend_from_slice(replacement);
    out
  }

  /// Fixture for [`svn_texts_plan_texts_parallel_oracle_missing_refusal_and_corrupt_blake3_refusal`].
  struct PlannedTextsFixture {
    raw_ids: Vec<ContentIdentity>,
    raw_bodies: Vec<Vec<u8>>,
    raw_total: u64,
    delta_id: ContentIdentity,
    delta_body: Vec<u8>,
    forged_small_id: ContentIdentity,
    forged_large_id: ContentIdentity,
    corrupt_target_offset: u64,
  }

  /// Lands sequence 1 (4 multi-piece raw texts + 1 deltified fallback text) and returns
  /// `(raw_ids, raw_bodies, raw_total, delta_id, delta_body, corrupt_target_offset)`.
  async fn land_valid_seq1(
    handle: &StoreHandle,
    repo_id: RepositoryId,
  ) -> (
    Vec<ContentIdentity>,
    Vec<Vec<u8>>,
    u64,
    ContentIdentity,
    Vec<u8>,
    u64,
  ) {
    use slates_store::log::SectionKind;
    use slates_store::texts::{Form, Place, TextEntry};

    let raw_bodies = vec![
      make_text_bytes(1, PIECE_BYTES + 1_337),
      make_text_bytes(2, PIECE_BYTES / 2 + 511),
      make_text_bytes(3, PIECE_BYTES + 4_099),
      make_text_bytes(4, 2_048),
    ];
    let raw_ids: Vec<ContentIdentity> = raw_bodies
      .iter()
      .map(|b| *blake3::hash(b).as_bytes())
      .collect();
    let raw_total: u64 = raw_bodies
      .iter()
      .map(|b| u64::try_from(b.len()).unwrap())
      .sum();

    let patch = b"DELTA-ORACLE-PATCH";
    let mut delta_body = raw_bodies[0].clone();
    delta_body.splice(0..8, patch.iter().copied());
    let delta_id = *blake3::hash(&delta_body).as_bytes();
    let delta_edit = encode_delta_hunk(0, 8, patch);

    let mut payload1 = Vec::new();
    let mut raw_places = Vec::new();
    for body in &raw_bodies {
      let off = u64::try_from(payload1.len()).unwrap();
      payload1.extend_from_slice(body);
      raw_places.push((off, u64::try_from(body.len()).unwrap()));
    }
    let delta_off = u64::try_from(payload1.len()).unwrap();
    payload1.extend_from_slice(&delta_edit);
    let payload1_id = *blake3::hash(&payload1).as_bytes();

    let mut entries1: Vec<TextEntry> = raw_ids
      .iter()
      .zip(raw_places.iter())
      .enumerate()
      .map(|(idx, (&id, &(offset, len)))| TextEntry {
        path: format!("/trunk/f{idx}.bin").into_bytes(),
        tool_id: Vec::new(),
        text: id,
        len,
        base: None,
        place: Place {
          payload: payload1_id,
          offset,
          len,
        },
        form: Form::Raw,
      })
      .collect();
    entries1.push(TextEntry {
      path: b"/trunk/delta.bin".to_vec(),
      tool_id: Vec::new(),
      text: delta_id,
      len: u64::try_from(delta_body.len()).unwrap(),
      base: Some(raw_ids[0]),
      place: Place {
        payload: payload1_id,
        offset: delta_off,
        len: u64::try_from(delta_edit.len()).unwrap(),
      },
      form: Form::Raw,
    });
    let texts1 = slates_store::texts::encode(&entries1);
    handle
      .land(
        crate::repository::svn_commit::landing::header(repo_id, 1, handle.grant()),
        vec![
          (SectionKind::Payload, payload1),
          (SectionKind::Texts, texts1),
        ],
      )
      .await
      .expect("land seq 1");

    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    let cs_rows = handle.changesets(repo_u128, 1, 1).await.unwrap();
    let sections = handle.sections(cs_rows[0]).await.unwrap();
    let corrupt_target_offset = sections[0].section.offset + raw_places[2].0 + 17;
    (
      raw_ids,
      raw_bodies,
      raw_total,
      delta_id,
      delta_body,
      corrupt_target_offset,
    )
  }

  /// Lands sequence 2 containing 2 valid-B-row texts with forged plain BLAKE3 identities
  /// (one small `<= threshold` for inline BLAKE3, one large `> threshold` for BulkPool BLAKE3).
  async fn land_forged_seq2(
    handle: &StoreHandle,
    repo_id: RepositoryId,
  ) -> (ContentIdentity, ContentIdentity) {
    use slates_store::log::SectionKind;
    use slates_store::texts::{Form, Place, TextEntry};

    let forged_small_body = make_text_bytes(77, 1_024);
    let forged_large_body = make_text_bytes(88, PIECE_BYTES + 4_096);
    let forged_small_id = *blake3::hash(b"wrong-small-digest").as_bytes();
    let forged_large_id = *blake3::hash(b"wrong-large-digest").as_bytes();
    let mut payload2 = Vec::new();
    payload2.extend_from_slice(&forged_small_body);
    let large_off = u64::try_from(payload2.len()).unwrap();
    payload2.extend_from_slice(&forged_large_body);
    let payload2_id = *blake3::hash(&payload2).as_bytes();
    let texts2 = slates_store::texts::encode(&[
      TextEntry {
        path: b"/trunk/forged_small.bin".to_vec(),
        tool_id: Vec::new(),
        text: forged_small_id,
        len: u64::try_from(forged_small_body.len()).unwrap(),
        base: None,
        place: Place {
          payload: payload2_id,
          offset: 0,
          len: u64::try_from(forged_small_body.len()).unwrap(),
        },
        form: Form::Raw,
      },
      TextEntry {
        path: b"/trunk/forged_large.bin".to_vec(),
        tool_id: Vec::new(),
        text: forged_large_id,
        len: u64::try_from(forged_large_body.len()).unwrap(),
        base: None,
        place: Place {
          payload: payload2_id,
          offset: large_off,
          len: u64::try_from(forged_large_body.len()).unwrap(),
        },
        form: Form::Raw,
      },
    ]);
    handle
      .land(
        crate::repository::svn_commit::landing::header(repo_id, 2, handle.grant()),
        vec![
          (SectionKind::Payload, payload2),
          (SectionKind::Texts, texts2),
        ],
      )
      .await
      .expect("land seq 2");
    (forged_small_id, forged_large_id)
  }

  /// Lands both sequences of [`PlannedTextsFixture`].
  async fn land_planned_texts_fixture(
    handle: &StoreHandle,
    repo_id: RepositoryId,
  ) -> PlannedTextsFixture {
    let (raw_ids, raw_bodies, raw_total, delta_id, delta_body, corrupt_target_offset) =
      land_valid_seq1(handle, repo_id).await;
    let (forged_small_id, forged_large_id) = land_forged_seq2(handle, repo_id).await;
    PlannedTextsFixture {
      raw_ids,
      raw_bodies,
      raw_total,
      delta_id,
      delta_body,
      forged_small_id,
      forged_large_id,
      corrupt_target_offset,
    }
  }

  /// Leg 1 helper: verifies mixed parallel fast + deltified fallback oracle and counter.
  async fn assert_mixed_batch_oracle(
    disk: &StoreHandle,
    repo_u128: u128,
    fx: &PlannedTextsFixture,
    cap: u64,
  ) {
    let mixed_ids = vec![
      fx.raw_ids[0],
      fx.delta_id,
      fx.raw_ids[1],
      fx.raw_ids[2],
      fx.raw_ids[3],
    ];
    let mixed = read_planned_texts(disk, repo_u128, &mixed_ids, cap, true)
      .await
      .expect("mixed fast + fallback batch");
    let expected = vec![
      fx.raw_bodies[0].clone(),
      fx.delta_body.clone(),
      fx.raw_bodies[1].clone(),
      fx.raw_bodies[2].clone(),
      fx.raw_bodies[3].clone(),
    ];
    assert_eq!(mixed.texts, expected);
    assert_eq!(mixed.parallel_bytes, fx.raw_total);
    let counter = crate::state::with_state(|s| {
      s.refusals
        .get(PLAN_TEXTS_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    })
    .unwrap();
    assert!(
      counter >= fx.raw_total,
      "non-vacuity: {PLAN_TEXTS_PARALLEL_BYTES} must advance by at least {} (got {counter})",
      fx.raw_total
    );
  }

  /// Leg 2 helper: verifies non-empty `TextReadPlan::missing` returns typed `Missing { count: 1 }`.
  async fn assert_missing_text_refusal(
    disk: &StoreHandle,
    repo_u128: u128,
    present_id: ContentIdentity,
    cap: u64,
  ) {
    let unknown = *blake3::hash(b"absent-from-t-table").as_bytes();
    let missing_err = read_planned_texts(disk, repo_u128, &[present_id, unknown], cap, true)
      .await
      .err();
    assert!(
      matches!(missing_err, Some(PlannedTextsError::Missing { count: 1 })),
      "missing text must return typed Missing {{ count: 1 }}, got {missing_err:?}"
    );
  }

  /// Leg 3 helper: verifies a forged plain BLAKE3 batch refuses with typed `CorruptText` naming
  /// `expected_id`.
  async fn assert_corrupt_text_refusal(
    disk: &StoreHandle,
    repo_u128: u128,
    ids: &[ContentIdentity],
    expected_id: ContentIdentity,
    cap: u64,
    label: &str,
  ) {
    let corrupt_err = read_planned_texts(disk, repo_u128, ids, cap, true)
      .await
      .err();
    assert!(
      matches!(
        corrupt_err,
        Some(PlannedTextsError::CorruptText { identity }) if identity == expected_id
      ),
      "{label}, got {corrupt_err:?}"
    );
  }

  /// Legs 2 & 3 helper: verifies typed `Missing` refusal and inline + BulkPool `CorruptText`
  /// BLAKE3 refusals.
  async fn assert_missing_and_corrupt_blake3_refusals(
    disk: &StoreHandle,
    repo_u128: u128,
    fx: &PlannedTextsFixture,
    cap: u64,
  ) {
    assert_missing_text_refusal(disk, repo_u128, fx.raw_ids[0], cap).await;
    assert_corrupt_text_refusal(
      disk,
      repo_u128,
      &[fx.forged_small_id],
      fx.forged_small_id,
      cap,
      "inline BLAKE3 must refuse forged small text",
    )
    .await;
    assert_corrupt_text_refusal(
      disk,
      repo_u128,
      &[fx.raw_ids[0], fx.forged_large_id],
      fx.forged_large_id,
      cap,
      "BulkPool BLAKE3 must refuse forged large text",
    )
    .await;
  }

  /// Leg 4 helper: verifies `OverBudget` falls back cleanly to `disk.texts` with `parallel_bytes == 0`.
  async fn assert_over_budget_fallback(
    disk: &StoreHandle,
    repo_u128: u128,
    fx: &PlannedTextsFixture,
    cap: u64,
  ) {
    let prev_hold = crate::state::with_state(|s| {
      let prev = s.store.budget.hold();
      let room = s.store.admittable();
      s.store.budget.set_hold(prev.saturating_add(room));
      assert_eq!(s.store.admittable(), 0);
      prev
    })
    .unwrap();
    let res = read_planned_texts(disk, repo_u128, &[fx.raw_ids[0], fx.raw_ids[3]], cap, true)
      .await
      .expect("OverBudget must fall back cleanly to disk.texts");
    let _ = crate::state::with_state(|s| s.store.budget.set_hold(prev_hold));
    assert_eq!(
      res.texts,
      vec![fx.raw_bodies[0].clone(), fx.raw_bodies[3].clone()]
    );
    assert_eq!(res.parallel_bytes, 0);
  }

  /// Flips one bit at `offset` in `LOG_FILE` while `store`'s owner is stopped.
  fn flip_log_bit(dir: &std::path::Path, offset: u64) {
    let log_file = hyper_block::file::DeviceFile::adopt(
      crate::test_store::root(dir)
        .open_file(slates_store::store::LOG_FILE)
        .unwrap(),
      &dir.join(slates_store::store::LOG_FILE),
      hyper_block::file::CachingRequest::Buffered,
      hyper_block::buf::Alignment::BYTE,
    )
    .unwrap();
    let mut byte = [0u8; 1];
    log_file.read_exact_at(&mut byte, offset).unwrap();
    byte[0] ^= 0x01;
    log_file.write_all_at(&byte, offset).unwrap();
    log_file.sync_data().unwrap();
  }

  /// W13.2-D2 (`svn_texts` `plan_texts` + `execute_verified_plan` + `BulkPool` BLAKE3 oracle):
  /// Do: land multi-piece raw texts + 1 deltified fallback text + 2 forged-identity texts (inline
  /// & BulkPool sizes) onto a real `TestStore`, then on a live daemon shard verify:
  /// (1) mixed fast + deltified batch matches independent byte oracle and increments
  ///     `vcs.svn.texts.plan_texts_parallel_bytes`;
  /// (2) non-empty `TextReadPlan::missing` returns typed `PlannedTextsError::Missing`;
  /// (3) valid-B-row texts with mismatched plain BLAKE3 refuse typed `CorruptText` on BOTH inline
  ///     (`<= threshold`) and parallel `BulkPool` (`> threshold`) paths;
  /// (4) transient `ShardBudget` `OverBudget` falls back cleanly to `disk.texts` with
  ///     `parallel_bytes == 0`;
  /// (5) a 1-bit on-disk log corruption refuses typed `PlannedTextsError::Store(Log(Corrupt))`
  ///     without falling back.
  #[test]
  fn svn_texts_plan_texts_parallel_oracle_missing_refusal_and_corrupt_blake3_refusal() {
    let mut store = crate::test_store::TestStore::start("svn-plan-texts-oracle");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x5A; 16] };
    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    let patience = std::time::Duration::from_secs(15);

    let (corrupt_offset, corrupt_id, corrupt_len) = crate::test_store::run_at(
      &daemon,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let fx = land_planned_texts_fixture(&disk, repo_id).await;
        let cap = fx.raw_total + u64::try_from(fx.delta_body.len()).unwrap() + 65_536;
        assert_mixed_batch_oracle(&disk, repo_u128, &fx, cap).await;
        assert_missing_and_corrupt_blake3_refusals(&disk, repo_u128, &fx, cap).await;
        assert_over_budget_fallback(&disk, repo_u128, &fx, cap).await;
        (
          fx.corrupt_target_offset,
          fx.raw_ids[2],
          u64::try_from(fx.raw_bodies[2].len()).unwrap(),
        )
      },
      patience,
    );
    daemon.stop();

    store.stop_owner();
    flip_log_bit(store.dir(), corrupt_offset);
    store.restart_owner();
    let restarted_handle = store.handle();
    let daemon2 = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(restarted_handle);
    });
    let disk_corrupt = crate::test_store::run_at(
      &daemon2,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        read_planned_texts(&disk, repo_u128, &[corrupt_id], corrupt_len + 4096, true)
          .await
          .err()
      },
      patience,
    );
    daemon2.stop();
    assert!(
      matches!(
        disk_corrupt,
        Some(PlannedTextsError::Store(StoreError::Log(
          slates_store::log::LogError::Corrupt(_)
        )))
      ),
      "corrupt on-disk block must return typed Store(Log(Corrupt)), got {disk_corrupt:?}"
    );
  }

  /// Expected identities, payloads, chunk descriptors, and byte budgets for
  /// [`assert_one_transient_fault_falls_back`].
  struct TransientFaultOracle<'a> {
    ids: &'a [ContentIdentity],
    expected: &'a [Vec<u8>],
    chunk: &'a [(ContentIdentity, u64)],
    total: u64,
    cap: u64,
  }

  /// Verifies one transient non-corruption fault falls back cleanly to `disk.texts` across both
  /// `read_planned_texts` (`parallel_bytes == 0`) and `fetch_one_chunk` (`Ok(())`).
  async fn assert_one_transient_fault_falls_back(
    disk: &StoreHandle,
    repo_u128: u128,
    oracle: &TransientFaultOracle<'_>,
    fault: TestPlannedFault,
  ) {
    TEST_PLANNED_FAULT.with(|cell| cell.set(Some(fault)));
    let res = read_planned_texts(disk, repo_u128, oracle.ids, oracle.cap, true)
      .await
      .unwrap_or_else(|err| panic!("transient fault {fault:?} must fall back, got {err:?}"));
    assert_eq!(res.texts, oracle.expected);
    assert_eq!(res.parallel_bytes, 0);

    TEST_PLANNED_FAULT.with(|cell| cell.set(Some(fault)));
    let mut loaded = BTreeMap::new();
    assert_eq!(
      fetch_one_chunk(
        disk,
        repo_u128,
        oracle.chunk,
        (oracle.total, oracle.cap),
        &mut loaded
      )
      .await,
      Ok(()),
      "fetch_one_chunk must recover from transient fault {fault:?} without false E160004"
    );
    assert_eq!(loaded.get(&oracle.ids[0]), Some(&oracle.expected[0]));
    assert_eq!(loaded.get(&oracle.ids[1]), Some(&oracle.expected[1]));
  }

  /// Verifies one non-IO disk fault (`DiskError::Corrupt` / `DiskError::ShortRead`) refuses
  /// strictly without falling back to `disk.texts`.
  async fn assert_one_strict_disk_fault_refuses(
    disk: &StoreHandle,
    repo_u128: u128,
    ids: &[ContentIdentity],
    cap: u64,
    strict_fault: TestPlannedFault,
  ) {
    TEST_PLANNED_FAULT.with(|cell| cell.set(Some(strict_fault)));
    let err = read_planned_texts(disk, repo_u128, ids, cap, true)
      .await
      .err();
    assert!(
      matches!(
        err,
        Some(PlannedTextsError::Store(StoreError::Log(
          slates_store::log::LogError::Disk(_)
        )))
      ),
      "non-IO disk fault {strict_fault:?} must refuse strictly without fallback, got {err:?}"
    );
  }

  /// Helper for F1 regression test: verifies each transient non-corruption fault falls back
  /// cleanly to `disk.texts`, while non-IO disk faults and forged BLAKE3 refuse strictly.
  async fn assert_f1_transient_fallbacks_and_strict_refusals(
    disk: &StoreHandle,
    repo_u128: u128,
    fx: &PlannedTextsFixture,
    cap: u64,
  ) {
    let ids = [fx.raw_ids[0], fx.raw_ids[3]];
    let expected = vec![fx.raw_bodies[0].clone(), fx.raw_bodies[3].clone()];
    let chunk: Vec<(ContentIdentity, u64)> = ids
      .iter()
      .zip(expected.iter())
      .map(|(&id, body)| (id, u64::try_from(body.len()).unwrap()))
      .collect();
    let total: u64 = chunk.iter().map(|&(_, size)| size).sum();

    let oracle = TransientFaultOracle {
      ids: &ids,
      expected: &expected,
      chunk: &chunk,
      total,
      cap,
    };

    for fault in [
      TestPlannedFault::PlanDuplicateEmfile,
      TestPlannedFault::ExecuteDuplicateEmfile,
      TestPlannedFault::ExecuteCancelSlotsExhausted,
    ] {
      assert_one_transient_fault_falls_back(disk, repo_u128, &oracle, fault).await;
    }
    for strict_fault in [
      TestPlannedFault::ExecuteDiskCorrupt,
      TestPlannedFault::ExecuteDiskShortRead,
    ] {
      assert_one_strict_disk_fault_refuses(disk, repo_u128, &ids, cap, strict_fault).await;
    }

    let forged_chunk = [(
      fx.forged_large_id,
      u64::try_from(PIECE_BYTES + 4_096).unwrap(),
    )];
    let mut forged_loaded = BTreeMap::new();
    assert_eq!(
      fetch_one_chunk(
        disk,
        repo_u128,
        &forged_chunk,
        (forged_chunk[0].1, cap),
        &mut forged_loaded
      )
      .await,
      Err(LoadBatchError::StoreMissing),
      "forged plain BLAKE3 must still be refused by fetch_one_chunk"
    );
  }

  /// W13.2-D2 R1 P2 F1 regression test: Do inject transient descriptor (`EMFILE` on `duplicate` in
  /// `plan_texts` and `execute_verified_plan`) and cancel-slot (`StoreError::Sizing`) shortages on
  /// a healthy `TestStore`, plus non-IO disk faults (`DiskError::Corrupt`, `DiskError::ShortRead`),
  /// forged BLAKE3, and a real 1-bit `LOG_FILE` corruption after owner restart. Expect: transient
  /// shortages fall back cleanly to `disk.texts` (`parallel_bytes == 0`, exact bytes, zero false
  /// `E160004`), while `DiskError::Corrupt`, `DiskError::ShortRead`, forged BLAKE3, and 1-bit
  /// `LOG_FILE` corruption still refuse strictly with typed errors.
  #[test]
  fn f1_transient_descriptor_and_sizing_shortages_fallback_without_hiding_corruption() {
    let mut store = crate::test_store::TestStore::start("svn-f1-transient-fallback");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(handle);
    });
    let repo_id = RepositoryId { bytes: [0x5B; 16] };
    let repo_u128 = u128::from_be_bytes(repo_id.bytes);
    let patience = std::time::Duration::from_secs(15);

    let (corrupt_offset, corrupt_id, corrupt_len) = crate::test_store::run_at(
      &daemon,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let fx = land_planned_texts_fixture(&disk, repo_id).await;
        let cap = fx.raw_total + u64::try_from(fx.delta_body.len()).unwrap() + 65_536;
        assert_f1_transient_fallbacks_and_strict_refusals(&disk, repo_u128, &fx, cap).await;
        (
          fx.corrupt_target_offset,
          fx.raw_ids[2],
          u64::try_from(fx.raw_bodies[2].len()).unwrap(),
        )
      },
      patience,
    );
    daemon.stop();

    store.stop_owner();
    flip_log_bit(store.dir(), corrupt_offset);
    store.restart_owner();
    let restarted = store.handle();
    let daemon2 = crate::daemon::audit_daemon_configured(move |config| {
      config.vcs_disk = Some(restarted);
    });
    let (planned_err, chunk_res) = crate::test_store::run_at(
      &daemon2,
      0,
      move || async move {
        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let planned_err =
          read_planned_texts(&disk, repo_u128, &[corrupt_id], corrupt_len + 4096, true)
            .await
            .err();
        let mut loaded = BTreeMap::new();
        let chunk_res = fetch_one_chunk(
          &disk,
          repo_u128,
          &[(corrupt_id, corrupt_len)],
          (corrupt_len, corrupt_len + 4096),
          &mut loaded,
        )
        .await;
        (planned_err, chunk_res)
      },
      patience,
    );
    daemon2.stop();
    assert!(
      matches!(
        planned_err,
        Some(PlannedTextsError::Store(StoreError::Log(
          slates_store::log::LogError::Corrupt(_)
        )))
      ),
      "1-bit LOG_FILE corruption must still refuse typed Store(Log(Corrupt)), got {planned_err:?}"
    );
    assert_eq!(
      chunk_res,
      Err(LoadBatchError::StoreMissing),
      "1-bit LOG_FILE corruption must still refuse in fetch_one_chunk"
    );
  }
}
