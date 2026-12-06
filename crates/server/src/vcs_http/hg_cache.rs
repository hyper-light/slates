//! Read-Anywhere generation-validated pre-rendered wire cache and owner-shard bulk payload cache
//! for Mercurial HTTP read commands (§4.17.3 "Pull and clone", R2, R3, R4).
//!
//! **Small wire replies (`heads`, `capabilities`, `branchmap`, `listkeys`, `known`, read-only
//! `batch`).** Stored per shard in a thread-local [`RefCell`] bounded by a derived memory cap
//! (zero locks, zero `Arc`/`Rc`, zero `unsafe`). When a repository's owner shard renders a cacheable
//! read reply on a miss, it stores the entry locally and fans a bounded copy to sibling shards over
//! `slates_rt::registry::send_control` at most once per `(key, epoch)`. Accepting shards validate
//! each hit in ~2 ns via one cache-line-padded `AtomicU64::load(Ordering::Acquire)` against
//! [`REPO_EPOCHS`] — staying in shared MESI state across all cores on reads — and STILL run the
//! full `vcs_policy::reaches` ACL check on the cached `RepositoryRecord` after live credential
//! authentication (`ToolSites::authenticate_before_lookup`) before serving directly without
//! `Answer::Move`.
//!
//! **Bulk payloads (`stream_out`, `stream2`, full-clone `bundle2`).** Stored once on the
//! repository's owner shard (never duplicated across shards so RSS stays bounded) and pinned by
//! generational [`BulkLease`] handles while streaming in large unthrottled chunks, avoiding any
//! full-payload copy per reader and keeping in-flight clones consistent across concurrent pushes.
//!
//! **Invalidation.** Every Hg push (`unbundle`, `pushkey`, `batch(pushkey)`), import, made commit,
//! rebuild, recount, live policy update (`SetRepositoryPolicy`), bookmark namespace change,
//! repository destroy, or shard takeover bumps the repository's [`REPO_EPOCHS`] slot with `AcqRel`
//! ordering and immediately retires owner-shard bulk and local small entries so dead payloads drop
//! from RSS right away. Host re-admission (`readmission::install_placement`, which advances
//! `host_epoch` and marks repositories yielded) also rotates [`daemon_namespace`], immediately
//! invalidating all prior shard-local cache entries.

use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::BTreeMap;

use slates_db::catalog::{RepositoryId, RepositoryRecord};

use crate::state::ShardState;

/// Counter: Mercurial small wire-cache hits served from pre-rendered bytes (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_WIRE_CACHE_HITS: &str = "vcs_http.hg_wire_cache_hits";
/// Counter: Mercurial small wire-cache misses rendered from the repository store (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_WIRE_CACHE_MISSES: &str = "vcs_http.hg_wire_cache_misses";
/// Counter: Mercurial bulk clone-cache hits (`stream_out`, `stream2`, full `bundle2`, non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_HITS: &str = "vcs_http.hg_bulk_cache_hits";
/// Counter: Mercurial bulk clone-cache misses streamed from the store (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_MISSES: &str = "vcs_http.hg_bulk_cache_misses";

/// Derived: one cache-line-padded generation slot per shard registry capacity slot
/// (`slates_rt::registry::MAX_SHARDS`), keeping static BSS bounded while isolating unrelated
/// repositories onto separate 128-byte cache lines.
const EPOCH_SLOTS: usize = slates_rt::registry::MAX_SHARDS;

/// Derived: divisor keeping owner-shard bulk clone cache within half of live admittable headroom
/// (`Store::admittable() / BULK_HEADROOM_DIVISOR`) so pushes, volumes, and active fetches retain
/// the other half.
const BULK_HEADROOM_DIVISOR: u64 = 2;

/// Shape: fixed byte overhead estimated per cached small entry beyond its key and body slices
/// (map node pointers, `RepositoryRecord` scalars, and metadata fields).
const SMALL_ENTRY_OVERHEAD_BYTES: usize = 256;

/// One repository generation bucket on its own 128-byte cache line (Apple M-series / x86-64 L2
/// spatial prefetcher isolation; R2 zero locks).
#[repr(align(128))]
struct PaddedEpoch(AtomicU64);

/// Per-shard padded hit/miss telemetry counters avoiding cross-core cache-line bouncing on hot
/// Read-Anywhere cache hits (AGENTS.md §3).
#[repr(align(128))]
struct ShardCounters {
  wire_hits: AtomicU64,
  wire_misses: AtomicU64,
  bulk_hits: AtomicU64,
  bulk_misses: AtomicU64,
}

impl ShardCounters {
  const fn new() -> Self {
    Self {
      wire_hits: AtomicU64::new(0),
      wire_misses: AtomicU64::new(0),
      bulk_hits: AtomicU64::new(0),
      bulk_misses: AtomicU64::new(0),
    }
  }
}

/// Process-lifetime lock-free generation table (never 0; starts at 1).
static REPO_EPOCHS: [PaddedEpoch; EPOCH_SLOTS] =
  [const { PaddedEpoch(AtomicU64::new(1)) }; EPOCH_SLOTS];

/// Per-shard non-vacuity counters indexed by runtime shard slot.
static COUNTERS: [ShardCounters; slates_rt::registry::MAX_SHARDS] =
  [const { ShardCounters::new() }; slates_rt::registry::MAX_SHARDS];

/// Maps `id` to its generation bucket in [`REPO_EPOCHS`].
fn epoch_slot(id: RepositoryId) -> usize {
  let word = u64::from_le_bytes(
    id.bytes
      .first_chunk::<{ core::mem::size_of::<u64>() }>()
      .copied()
      .unwrap_or_default(),
  );
  let slots = u64::try_from(EPOCH_SLOTS).unwrap_or(1);
  usize::try_from(word.checked_rem(slots).unwrap_or(0)).unwrap_or(0)
}

/// Current monotonic generation of repository `id` (`Acquire` load, ~2 ns, zero cache-line writes).
pub(crate) fn current_epoch(id: RepositoryId) -> u64 {
  REPO_EPOCHS
    .get(epoch_slot(id))
    .map_or(1, |slot| slot.0.load(Ordering::Acquire))
}

/// Invalidates all cached wire and bulk entries for repository `id` across every shard by bumping
/// its generation slot (`AcqRel`), immediately retiring owner-shard bulk buffers and purging local
/// small entries so dead payloads drop from RSS right away.
pub(crate) fn invalidate_repo(id: RepositoryId) {
  if let Some(slot) = REPO_EPOCHS.get(epoch_slot(id)) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  HG_SMALL_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.evict_repo(id);
    }
  });
  HG_BULK_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.retire_repo(id);
    }
  });
}

/// Returns the calling shard's slot in [`COUNTERS`] (0 when invoked off a runtime shard in tests).
fn counter_slot() -> usize {
  let shard = crate::state::with_state(|state| state.shard).unwrap_or(0);
  usize::from(shard)
    .checked_rem(slates_rt::registry::MAX_SHARDS)
    .unwrap_or(0)
}

/// Records one small wire-cache hit on this shard.
pub(crate) fn record_wire_hit() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.wire_hits.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_WIRE_CACHE_HITS, 1));
}

/// Records one small wire-cache miss on this shard.
pub(crate) fn record_wire_miss() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.wire_misses.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_WIRE_CACHE_MISSES, 1));
}

/// Records one bulk clone-cache hit on this shard.
pub(crate) fn record_bulk_hit() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.bulk_hits.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_CACHE_HITS, 1));
}

/// Records one bulk clone-cache miss on this shard.
pub(crate) fn record_bulk_miss() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.bulk_misses.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_CACHE_MISSES, 1));
}

/// Total small wire-cache hits summed across all shard slots (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_wire_cache_hits() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.wire_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total small wire-cache misses summed across all shard slots (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_wire_cache_misses() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.wire_misses.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total bulk clone-cache hits summed across all shard slots (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_bulk_cache_hits() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total bulk clone-cache misses summed across all shard slots (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_bulk_cache_misses() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_misses.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Stable namespace hash identifying the active daemon instance and host epoch so sequential or
/// concurrent in-process test daemons sharing repository names never cross-contaminate shard-local
/// caches, and a host re-admission (`readmission::install_placement`, which advances `host_epoch`
/// and populates `yielded_repositories`) immediately invalidates all prior shard-local entries.
pub(crate) fn daemon_namespace(state: &ShardState) -> u64 {
  let mut hasher = blake3::Hasher::new();
  hasher.update(state.config.instance.as_bytes());
  hasher.update(&state.fleet.configuration().host_epoch.0.to_le_bytes());
  let digest = hasher.finalize();
  u64::from_le_bytes(
    digest
      .as_bytes()
      .first_chunk::<{ core::mem::size_of::<u64>() }>()
      .copied()
      .unwrap_or_default(),
  )
}

/// Derived small wire-cache byte cap for this shard: one client region (`RegionGeometry::total_bytes`)
/// per shard in the daemon so metadata caches scale with machine geometry while staying bounded.
pub(crate) fn small_cache_cap_bytes(state: &ShardState) -> usize {
  state
    .config
    .region
    .total_bytes()
    .saturating_mul(state.shards.len().max(1))
}

/// Derived bulk clone-cache byte cap on this owner shard: half of live admittable headroom
/// (`Store::admittable() / BULK_HEADROOM_DIVISOR`).
pub(crate) fn bulk_cache_cap_bytes(state: &ShardState) -> usize {
  let half = state
    .store
    .admittable()
    .checked_div(BULK_HEADROOM_DIVISOR)
    .unwrap_or(0);
  usize::try_from(half).unwrap_or(usize::MAX)
}

/// Cacheable small read-only Mercurial wire commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WireCmd {
  Heads,
  Capabilities,
  Branchmap,
  Listkeys,
  Known,
  Batch,
}

/// Key for one cached small read-only Mercurial HTTP wire reply.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WireKey {
  /// Daemon or test namespace preventing cross-instance collisions.
  pub(crate) namespace: u64,
  /// Trimmed repository name.
  pub(crate) repo_name: String,
  /// Read-only command kind.
  pub(crate) cmd: WireCmd,
  /// Canonical command arguments (empty for argument-free commands).
  pub(crate) args: Vec<u8>,
}

/// Cached small read-only wire response plus repository snapshot for live ACL enforcement.
#[derive(Clone, Debug)]
pub(crate) struct SmallEntry {
  /// Repository id owning this entry (validated against [`REPO_EPOCHS`]).
  pub(crate) repo_id: RepositoryId,
  /// Repository generation epoch captured before rendering.
  pub(crate) epoch: u64,
  /// Repository policy version captured when rendered.
  pub(crate) policy_version: u64,
  /// Repository record snapshot used to enforce `vcs_policy::reaches` on Read-Anywhere hits.
  pub(crate) repository: RepositoryRecord,
  /// Response `Content-Type` header value.
  pub(crate) media_type: &'static [u8],
  /// Pre-rendered wire response body.
  pub(crate) body: Vec<u8>,
  /// Monotonic LRU clock tick.
  last_used: u64,
  /// Accounted memory size in bytes.
  bytes: usize,
}

impl SmallEntry {
  /// Builds an entry with its accounted memory size computed from `key` and payload slices.
  pub(crate) fn new(
    key: &WireKey,
    repo_id: RepositoryId,
    epoch: u64,
    repository: RepositoryRecord,
    media_type: &'static [u8],
    body: Vec<u8>,
  ) -> Self {
    let policy_version = repository.policy.version;
    let bytes = SMALL_ENTRY_OVERHEAD_BYTES
      .saturating_add(key.repo_name.len())
      .saturating_add(key.args.len())
      .saturating_add(body.len());
    Self {
      repo_id,
      epoch,
      policy_version,
      repository,
      media_type,
      body,
      last_used: 0,
      bytes,
    }
  }
}

/// Bounded per-shard LRU cache of pre-rendered small read-only Hg wire responses.
#[derive(Default)]
struct ShardSmallCache {
  entries: BTreeMap<WireKey, SmallEntry>,
  used_bytes: usize,
  tick: u64,
  #[cfg(test)]
  cap_override: Option<usize>,
}

impl ShardSmallCache {
  /// Advances the shard-local LRU tick.
  fn next_tick(&mut self) -> u64 {
    self.tick = self.tick.saturating_add(1);
    self.tick
  }

  /// Removes a key if present and credits its bytes.
  fn remove_key(&mut self, key: &WireKey) {
    if let Some(old) = self.entries.remove(key) {
      self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
    }
  }

  /// Removes every entry belonging to `repo_id`.
  fn evict_repo(&mut self, repo_id: RepositoryId) {
    let doomed: Vec<WireKey> = self
      .entries
      .iter()
      .filter(|(_, entry)| entry.repo_id == repo_id)
      .map(|(key, _)| key.clone())
      .collect();
    for key in doomed {
      self.remove_key(&key);
    }
  }

  /// Evicts generation-stale entries first, then oldest `last_used` entries until `needed` fits.
  fn make_room(&mut self, needed: usize, cap: usize) {
    let stale: Vec<WireKey> = self
      .entries
      .iter()
      .filter(|(_, entry)| current_epoch(entry.repo_id) != entry.epoch)
      .map(|(key, _)| key.clone())
      .collect();
    for key in stale {
      self.remove_key(&key);
    }
    while self.used_bytes.saturating_add(needed) > cap {
      let Some(oldest) = self
        .entries
        .iter()
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(key, _)| key.clone())
      else {
        break;
      };
      self.remove_key(&oldest);
    }
  }

  /// Inserts `entry` under `key` within `cap`, returning whether it was newly inserted for this
  /// `(repo_id, epoch, policy_version)` (used to deduplicate sibling shard fan-out).
  fn insert(&mut self, key: WireKey, mut entry: SmallEntry, cap: usize) -> bool {
    #[cfg(test)]
    let cap = self.cap_override.unwrap_or(cap);
    if entry.bytes > cap || current_epoch(entry.repo_id) != entry.epoch {
      return false;
    }
    let already_fresh = self.entries.get(&key).is_some_and(|existing| {
      existing.repo_id == entry.repo_id
        && existing.epoch == entry.epoch
        && existing.policy_version == entry.policy_version
    });
    self.remove_key(&key);
    self.make_room(entry.bytes, cap);
    if self.used_bytes.saturating_add(entry.bytes) > cap {
      return false;
    }
    entry.last_used = self.next_tick();
    self.used_bytes = self.used_bytes.saturating_add(entry.bytes);
    self.entries.insert(key, entry);
    !already_fresh
  }

  /// Looks up `key`, validating `current_epoch(repo_id) == entry.epoch` (dropping stale entries).
  fn get(&mut self, key: &WireKey) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
    let stale = self
      .entries
      .get(key)
      .is_some_and(|entry| current_epoch(entry.repo_id) != entry.epoch);
    if stale {
      self.remove_key(key);
      return None;
    }
    let tick = self.next_tick();
    let entry = self.entries.get_mut(key)?;
    entry.last_used = tick;
    Some((
      entry.repository.clone(),
      entry.media_type,
      entry.body.clone(),
      entry.policy_version,
    ))
  }
}

/// Kind of bulk Mercurial clone payload cached on the owner shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BulkKind {
  /// Legacy `?cmd=stream_out` revlog stream.
  StreamOut,
  /// `?cmd=getbundle` carrying `stream=1` (`stream2` bundle2 stream clone).
  Stream2,
  /// Full-history `?cmd=getbundle` (`common` empty/null, default full clone).
  FullBundle2,
}

/// Key for one cached owner-shard bulk Mercurial clone payload.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BulkKey {
  /// Daemon or test namespace preventing cross-instance collisions.
  pub(crate) namespace: u64,
  /// Repository id owning this payload.
  pub(crate) repo_id: RepositoryId,
  /// Payload kind.
  pub(crate) kind: BulkKind,
  /// Canonical wire variant (sorted request arguments + negotiated media type / compression).
  pub(crate) variant: Vec<u8>,
}

/// One pinned immutable bulk clone payload on the owner shard.
struct BulkSlot {
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  last_used: u64,
  readers: u64,
  retired: bool,
}

/// Bounded owner-shard cache of immutable bulk clone payloads pinned by [`BulkLease`] handles.
#[derive(Default)]
struct ShardBulkCache {
  slots: BTreeMap<u64, BulkSlot>,
  live_index: BTreeMap<BulkKey, u64>,
  used_bytes: usize,
  next_slot: u64,
  tick: u64,
  #[cfg(test)]
  cap_override: Option<usize>,
}

impl ShardBulkCache {
  fn next_tick(&mut self) -> u64 {
    self.tick = self.tick.saturating_add(1);
    self.tick
  }

  /// Drops `slot_id` when it has zero active readers; otherwise marks it retired so the final
  /// [`BulkLease::drop`] frees it.
  fn retire_slot(&mut self, slot_id: u64) {
    let drop_now = self.slots.get_mut(&slot_id).is_some_and(|slot| {
      slot.retired = true;
      slot.readers == 0
    });
    if drop_now && let Some(slot) = self.slots.remove(&slot_id) {
      self.used_bytes = self.used_bytes.saturating_sub(slot.body.len());
    }
  }

  /// Retires every live entry for `repo_id`, freeing unpinned buffers immediately.
  fn retire_repo(&mut self, repo_id: RepositoryId) {
    let doomed: Vec<(BulkKey, u64)> = self
      .live_index
      .iter()
      .filter(|(key, _)| key.repo_id == repo_id)
      .map(|(key, slot_id)| (key.clone(), *slot_id))
      .collect();
    for (key, slot_id) in doomed {
      self.live_index.remove(&key);
      self.retire_slot(slot_id);
    }
  }

  /// Evicts stale then unpinned LRU slots until `needed` bytes fit within `cap`.
  fn make_room(&mut self, needed: usize, cap: usize) {
    let stale: Vec<(BulkKey, u64)> = self
      .live_index
      .iter()
      .filter(|(_, slot_id)| {
        self
          .slots
          .get(slot_id)
          .is_some_and(|slot| current_epoch(slot.key.repo_id) != slot.epoch)
      })
      .map(|(key, slot_id)| (key.clone(), *slot_id))
      .collect();
    for (key, slot_id) in stale {
      self.live_index.remove(&key);
      self.retire_slot(slot_id);
    }
    while self.used_bytes.saturating_add(needed) > cap {
      let Some((key, slot_id)) = self
        .live_index
        .iter()
        .filter_map(|(key, slot_id)| {
          let slot = self.slots.get(slot_id)?;
          (slot.readers == 0).then_some((slot.last_used, key.clone(), *slot_id))
        })
        .min_by_key(|(last_used, _, _)| *last_used)
        .map(|(_, key, slot_id)| (key, slot_id))
      else {
        break;
      };
      self.live_index.remove(&key);
      self.retire_slot(slot_id);
    }
  }

  /// Inserts a completed bulk payload if still fresh and within `cap`.
  fn insert(
    &mut self,
    key: BulkKey,
    epoch: u64,
    policy_version: u64,
    media_type: &'static [u8],
    body: Vec<u8>,
    cap: usize,
  ) -> bool {
    #[cfg(test)]
    let cap = self.cap_override.unwrap_or(cap);
    if body.len() > cap || current_epoch(key.repo_id) != epoch {
      return false;
    }
    if let Some(old_slot) = self.live_index.remove(&key) {
      self.retire_slot(old_slot);
    }
    self.make_room(body.len(), cap);
    if self.used_bytes.saturating_add(body.len()) > cap {
      return false;
    }
    self.next_slot = self.next_slot.saturating_add(1);
    let slot_id = self.next_slot;
    let last_used = self.next_tick();
    self.used_bytes = self.used_bytes.saturating_add(body.len());
    self.live_index.insert(key.clone(), slot_id);
    self.slots.insert(
      slot_id,
      BulkSlot {
        key,
        epoch,
        policy_version,
        media_type,
        body,
        last_used,
        readers: 0,
        retired: false,
      },
    );
    true
  }

  /// Pins a live matching slot and returns `(slot_id, media_type, body_len)`.
  fn lease(
    &mut self,
    key: &BulkKey,
    epoch: u64,
    policy_version: u64,
  ) -> Option<(u64, &'static [u8], usize)> {
    let slot_id = *self.live_index.get(key)?;
    let valid = self.slots.get(&slot_id).is_some_and(|slot| {
      !slot.retired
        && slot.epoch == epoch
        && slot.policy_version == policy_version
        && current_epoch(slot.key.repo_id) == epoch
    });
    if !valid {
      self.live_index.remove(key);
      self.retire_slot(slot_id);
      return None;
    }
    let tick = self.next_tick();
    let slot = self.slots.get_mut(&slot_id)?;
    slot.last_used = tick;
    slot.readers = slot.readers.saturating_add(1);
    Some((slot_id, slot.media_type, slot.body.len()))
  }

  /// Releases one reader lease on `slot_id`, freeing retired buffers when the last reader ends.
  fn release(&mut self, slot_id: u64) {
    let drop_now = self.slots.get_mut(&slot_id).is_some_and(|slot| {
      slot.readers = slot.readers.saturating_sub(1);
      slot.retired && slot.readers == 0
    });
    if drop_now && let Some(slot) = self.slots.remove(&slot_id) {
      self.used_bytes = self.used_bytes.saturating_sub(slot.body.len());
    }
  }
}

/// RAII lease keeping an owner-shard bulk cache slot alive while streaming chunks to a client
/// (zero full-payload copies, zero `Arc`, zero locks).
pub(crate) struct BulkLease {
  slot_id: u64,
  media_type: &'static [u8],
  total_len: usize,
}

impl BulkLease {
  /// The HTTP `Content-Type` of the leased payload.
  pub(crate) fn media_type(&self) -> &'static [u8] {
    self.media_type
  }

  /// Total byte length of the leased payload.
  pub(crate) fn total_len(&self) -> usize {
    self.total_len
  }

  /// Appends up to `max_bytes` starting at `offset` into `out`, returning the new offset.
  pub(crate) fn copy_chunk(&self, offset: usize, max_bytes: usize, out: &mut Vec<u8>) -> usize {
    HG_BULK_CACHE.with(|cell| {
      let Ok(cache) = cell.try_borrow() else {
        return self.total_len;
      };
      let Some(slot) = cache.slots.get(&self.slot_id) else {
        return self.total_len;
      };
      let end = offset.saturating_add(max_bytes).min(slot.body.len());
      if let Some(slice) = slot.body.get(offset..end) {
        out.extend_from_slice(slice);
      }
      end
    })
  }
}

impl Drop for BulkLease {
  fn drop(&mut self) {
    let slot_id = self.slot_id;
    HG_BULK_CACHE.with(|cell| {
      if let Ok(mut cache) = cell.try_borrow_mut() {
        cache.release(slot_id);
      }
    });
  }
}

thread_local! {
  /// Per-shard bounded LRU cache of small pre-rendered Hg wire responses (Read-Anywhere).
  static HG_SMALL_CACHE: RefCell<ShardSmallCache> = RefCell::new(ShardSmallCache::default());
  /// Owner-shard bounded cache of immutable bulk clone payloads (`stream_out`, `stream2`, `bundle2`).
  static HG_BULK_CACHE: RefCell<ShardBulkCache> = RefCell::new(ShardBulkCache::default());
}

/// Looks up `key` in this shard's small wire cache, returning `(repository, media_type, body,
/// policy_version)` when the entry's generation still matches [`REPO_EPOCHS`].
pub(crate) fn lookup_small(
  key: &WireKey,
) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  HG_SMALL_CACHE.with(|cell| cell.try_borrow_mut().ok()?.get(key))
}

/// Inserts `(key, entry)` into this shard's small wire cache and, when newly published for this
/// epoch and within `max_fanout_bytes`, fans a copy to sibling shards over their bounded control
/// channels so future reads on ANY accepting shard hit locally with zero cross-shard hops.
pub(crate) fn publish_small(
  key: WireKey,
  entry: SmallEntry,
  cap_bytes: usize,
  max_fanout_bytes: usize,
) {
  let fanout_eligible = entry.bytes <= max_fanout_bytes;
  let fanout_payload = fanout_eligible.then(|| (key.clone(), entry.clone()));
  let newly_stored = HG_SMALL_CACHE.with(|cell| {
    cell
      .try_borrow_mut()
      .ok()
      .is_some_and(|mut c| c.insert(key, entry, cap_bytes))
  });
  if !newly_stored {
    return;
  }
  let Some((fan_key, fan_entry)) = fanout_payload else {
    return;
  };
  let siblings: Vec<u16> = crate::state::with_state(|state| {
    state
      .shards
      .iter()
      .copied()
      .filter(|&shard| shard != state.shard)
      .collect()
  })
  .unwrap_or_default();
  for shard in siblings {
    let k = fan_key.clone();
    let e = fan_entry.clone();
    let request = slates_rt::task::SpawnRequest::new(
      Box::pin(async move {
        let local_cap =
          crate::state::with_state(|state| small_cache_cap_bytes(state)).unwrap_or(cap_bytes);
        HG_SMALL_CACHE.with(|cell| {
          if let Ok(mut cache) = cell.try_borrow_mut() {
            let _ = cache.insert(k, e, local_cap);
          }
        });
      }),
      None,
    );
    // Best-effort non-blocking fan-out: if a sibling's control channel is momentarily full,
    // its next read simply falls through to the owner shard without blocking or failing.
    let _ = slates_rt::registry::send_control(
      shard,
      slates_rt::control::Control::Spawn(Box::new(request)),
    );
  }
}

/// Leases a pinned bulk clone payload matching `(key, epoch, policy_version)` on this owner shard.
pub(crate) fn lease_bulk(key: &BulkKey, epoch: u64, policy_version: u64) -> Option<BulkLease> {
  HG_BULK_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    let (slot_id, media_type, total_len) = cache.lease(key, epoch, policy_version)?;
    Some(BulkLease {
      slot_id,
      media_type,
      total_len,
    })
  })
}

/// Inserts a completed bulk clone payload into this owner shard's bounded cache.
pub(crate) fn insert_bulk(
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  cap_bytes: usize,
) -> bool {
  HG_BULK_CACHE.with(|cell| {
    cell
      .try_borrow_mut()
      .ok()
      .is_some_and(|mut c| c.insert(key, epoch, policy_version, media_type, body, cap_bytes))
  })
}

#[cfg(test)]
pub(crate) fn set_small_cap_for_test(cap: Option<usize>) {
  HG_SMALL_CACHE.with(|cell| {
    cell.borrow_mut().cap_override = cap;
  });
}

#[cfg(test)]
pub(crate) fn set_bulk_cap_for_test(cap: Option<usize>) {
  HG_BULK_CACHE.with(|cell| {
    cell.borrow_mut().cap_override = cap;
  });
}

#[cfg(test)]
pub(crate) fn small_used_bytes_for_test() -> usize {
  HG_SMALL_CACHE.with(|cell| cell.borrow().used_bytes)
}

#[cfg(test)]
pub(crate) fn bulk_used_bytes_for_test() -> usize {
  HG_BULK_CACHE.with(|cell| cell.borrow().used_bytes)
}

#[cfg(test)]
pub(crate) fn clear_local_for_test() {
  HG_SMALL_CACHE.with(|cell| {
    let mut c = cell.borrow_mut();
    c.entries.clear();
    c.used_bytes = 0;
  });
  HG_BULK_CACHE.with(|cell| {
    let mut c = cell.borrow_mut();
    c.slots.clear();
    c.live_index.clear();
    c.used_bytes = 0;
  });
}

#[cfg(test)]
mod tests {
  use std::borrow::Cow;
  use std::future::Future;
  use std::io::{Read, Write};
  use std::net::TcpStream;
  use std::sync::atomic::{AtomicU32, Ordering};
  use std::task::{Context, Poll, Waker};
  use std::time::Duration;

  use slates_db::HostId;
  use slates_db::catalog::{
    ObjectFormat, Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
  };
  use slates_hg::Admission;
  use slates_hg::bundle2::{Bundle2, Event, Param, Part};
  use slates_hg::push::Outcome;
  use slates_hg::serve::getbundle::{Logged, Store};
  use slates_hg::serve::{Repository, Rev};
  use slates_http::head::{Head, HeadReader, Progress};
  use slates_http::reply::Status;
  use slates_http_edge::credential::Credential;
  use slates_ipc::protocol::{CredentialMaterial, ReplyBody, RequestBody};
  use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};

  use super::{
    BulkKey, BulkKind, HG_BULK_CACHE_HITS, HG_WIRE_CACHE_HITS, SmallEntry, WireCmd, WireKey,
    bulk_used_bytes_for_test, clear_local_for_test, current_epoch, hg_bulk_cache_hits,
    hg_bulk_cache_misses, hg_wire_cache_hits, hg_wire_cache_misses, insert_bulk, invalidate_repo,
    lease_bulk, lookup_small, publish_small, set_bulk_cap_for_test, set_small_cap_for_test,
    small_used_bytes_for_test,
  };
  use crate::config::VcsHttpConfig;
  use crate::daemon::{Daemon, SegmentSource};
  use crate::repository::hg_push::Pushing;
  use crate::repository::hg_push::tests::{Made, changegroup, history_of};
  use crate::test_patience::serving_at;
  use crate::vcs_http::git::{Authenticator, Located, Proven, Repositories, Unproven};
  use crate::vcs_http::hg::{HgSite, HgStores};
  use crate::vcs_http::{Answer, ClientGone, Exchange, Site};

  fn history_bundle(made: &[Made], revs: &[usize]) -> Vec<u8> {
    let group = changegroup(made, revs);
    let parts = vec![Part {
      kind: b"CHANGEGROUP",
      id: 0,
      mandatory_params: 1,
      params: vec![Param {
        key: b"version",
        value: b"03",
      }],
      depth: 0,
    }];
    let events = vec![Event::Open(0), Event::Chunk(&group.payload), Event::Close];
    let bundle = Bundle2 {
      params: Vec::new(),
      parts,
      events,
    };
    let mut out = Vec::new();
    bundle.encode(&mut out).expect("encode bundle2");
    out
  }

  /// Shape: two shards so the Mercurial repository lives on partition 1 while the listener runs on
  /// shard 0, exercising Read-Anywhere cross-shard fan-out and owner-shard bulk caching.
  const SHARDS: u16 = 2;
  /// Shape: partition owning the test Mercurial repository.
  const REPO_PARTITION: usize = 1;
  /// Shape: owner uid for daemon HTTP cache tests.
  const OWNER: u32 = 4101;
  /// Shape: unauthorized stranger uid for ACL refusal checks on hot caches.
  const STRANGER: u32 = 4102;
  /// Shape: owner bearer token for daemon HTTP cache tests.
  const OWNER_TOKEN: &str = "hg-cache-owner-token";
  /// Shape: stranger bearer token for ACL refusal checks.
  const STRANGER_TOKEN: &str = "hg-cache-stranger-token";
  /// Shape: 40-hex null node for full-history `getbundle` requests.
  const ZERO_HEX: &str = "0000000000000000000000000000000000000000";
  /// Shape: HTTP socket timeout for loopback test exchanges.
  const IO_TIMEOUT: Duration = Duration::from_secs(15);

  fn owner_principal() -> Principal {
    Principal::Uid {
      host: HostId(0),
      uid: OWNER,
    }
  }

  fn start_daemon() -> (crate::test_store::StoredDaemon, u16, String) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let profile = crate::daemon::test_profile();
    let instance = format!(
      "hg-cache-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(SHARDS));
    config.vcs_http = Some(VcsHttpConfig {
      address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
      identity: None,
    });
    let daemon = crate::test_store::StoredDaemon::start(
      "hg-cache",
      &profile,
      config,
      SegmentSource::Create { name: instance },
    )
    .expect("daemon starts");
    daemon.bootstrap(true).expect("daemon bootstraps");
    let port = daemon.vcs_http_port().expect("http edge port");
    let shards: Vec<u16> = daemon.shards().iter().map(|s| s.0).collect();
    serving_at(port, &shards);
    let name = (0u32..)
      .map(|serial| format!("hg-cached-{serial}"))
      .find(|n| usize::from(crate::verbs::owner_of_name(n, usize::from(SHARDS))) == REPO_PARTITION)
      .expect("repo name on partition 1");
    crate::test_store::create_on(
      &daemon,
      REPO_PARTITION,
      &owner_principal(),
      (
        &name,
        slates_ipc::protocol::VcsTool::Mercurial,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "branch:default:0",
      ),
    );
    enroll_token(&daemon, OWNER_TOKEN, OWNER);
    enroll_token(&daemon, STRANGER_TOKEN, STRANGER);
    (daemon, port, name)
  }

  fn enroll_token(daemon: &Daemon, token: &str, uid: u32) {
    let id = crate::credentials::token_id(token.as_bytes());
    let cram_md5_contexts = crate::credentials::cram_md5_contexts(token.as_bytes());
    let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
    let reply = crate::daemon::observe_at(daemon, partition, move |state| {
      let principal = slates_ipc::protocol::Principal::Uid { host: 0, uid };
      let material = CredentialMaterial::HttpToken {
        id,
        cram_md5_contexts,
      };
      let proof =
        crate::credentials::enroll_proof(&state.issuer_secret, &principal, &material, None);
      crate::verbs::dispatch(
        state,
        1,
        &owner_principal(),
        RequestBody::EnrollCredential {
          principal,
          material,
          expires_ns: None,
          proof,
        },
      )
    });
    assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
  }

  fn http_exchange(port: u16, raw_request: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
      .expect("connect loopback http edge");
    stream
      .set_read_timeout(Some(IO_TIMEOUT))
      .expect("read timeout");
    stream
      .set_write_timeout(Some(IO_TIMEOUT))
      .expect("write timeout");
    stream.write_all(raw_request).expect("write request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    parse_http_response(&response)
  }

  fn parse_http_response(raw: &[u8]) -> (u16, String, Vec<u8>) {
    let sep = raw
      .windows(4)
      .position(|w| w == b"\r\n\r\n")
      .expect("HTTP header separator");
    let head = core::str::from_utf8(raw.get(..sep).unwrap_or_default()).expect("UTF-8 headers");
    let body_raw = raw.get(sep.saturating_add(4)..).unwrap_or_default();
    let status = head
      .lines()
      .next()
      .and_then(|line| line.split_whitespace().nth(1))
      .and_then(|code| code.parse::<u16>().ok())
      .expect("HTTP status code");
    let mut content_type = String::new();
    let mut chunked = false;
    for line in head.lines().skip(1) {
      if let Some((name, val)) = line.split_once(':') {
        if name.eq_ignore_ascii_case("content-type") {
          content_type = val.trim().to_owned();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
          && val.to_ascii_lowercase().contains("chunked")
        {
          chunked = true;
        }
      }
    }
    let body = if chunked {
      decode_chunked(body_raw)
    } else {
      body_raw.to_vec()
    };
    (status, content_type, body)
  }

  fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") {
      let size_text = core::str::from_utf8(input.get(..crlf).unwrap_or_default())
        .expect("chunk size")
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
      let size = usize::from_str_radix(size_text, 16).expect("hex chunk size");
      input = input.get(crlf.saturating_add(2)..).unwrap_or_default();
      if size == 0 {
        break;
      }
      out.extend_from_slice(input.get(..size).unwrap_or_default());
      input = input.get(size.saturating_add(2)..).unwrap_or_default();
    }
    out
  }

  fn hg_get(
    port: u16,
    path_and_query: &str,
    token: Option<&str>,
    extra: &[&str],
  ) -> (u16, String, Vec<u8>) {
    let mut req = format!(
      "GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nAccept: application/mercurial-0.1\r\n"
    );
    if let Some(tok) = token {
      req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for line in extra {
      req.push_str(line);
      req.push_str("\r\n");
    }
    req.push_str("\r\n");
    http_exchange(port, req.as_bytes())
  }

  fn hg_unbundle_post(port: u16, repo: &str, bundle: &[u8]) -> (u16, String, Vec<u8>) {
    let head = format!(
      "POST /{repo}?cmd=unbundle HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
       Authorization: Bearer {OWNER_TOKEN}\r\nAccept-Encoding: identity\r\n\
       Content-Type: application/mercurial-0.1\r\nVary: X-HgArg-1,X-HgProto-1\r\n\
       Accept: application/mercurial-0.1\r\nX-HgArg-1: heads=666f726365\r\n\
       X-HgProto-1: 0.1 0.2 comp=zstd,zlib,none,bzip2 partial-pull\r\n\
       Content-Length: {}\r\n\r\n",
      bundle.len()
    );
    let mut raw = head.into_bytes();
    raw.extend_from_slice(bundle);
    let reply = http_exchange(port, &raw);
    let body = String::from_utf8_lossy(&reply.2);
    assert_eq!(reply.0, 200, "unbundle HTTP status: {body}");
    assert!(!body.contains("ERROR:ABORT"), "unbundle aborted: {body}");
    reply
  }

  fn hg_pushkey_post(
    port: u16,
    repo: &str,
    namespace: &str,
    key: &str,
    old: &str,
    new: &str,
  ) -> (u16, String, Vec<u8>) {
    let args = format!("key={key}&namespace={namespace}&new={new}&old={old}");
    let req = format!(
      "POST /{repo}?cmd=pushkey HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
       Authorization: Bearer {OWNER_TOKEN}\r\nAccept: application/mercurial-0.1\r\n\
       X-HgArg-1: {args}\r\nContent-Length: 0\r\n\r\n"
    );
    http_exchange(port, req.as_bytes())
  }

  fn getbundle_full(port: u16, repo: &str, heads_hex: &str) -> (u16, String, Vec<u8>) {
    let args = format!(
      "bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%252C03&cg=1&common={ZERO_HEX}&heads={heads_hex}"
    );
    let extra = [
      format!("X-HgArg-1: {args}"),
      "X-HgProto-1: 0.1 0.2 comp=none,zlib".to_owned(),
    ];
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    hg_get(
      port,
      &format!("/{repo}?cmd=getbundle"),
      Some(OWNER_TOKEN),
      &refs,
    )
  }

  fn getbundle_stream2(port: u16, repo: &str) -> (u16, String, Vec<u8>) {
    let extra = [
      "X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&stream=1",
      "X-HgProto-1: 0.1 0.2 comp=none,zlib",
    ];
    hg_get(
      port,
      &format!("/{repo}?cmd=getbundle"),
      Some(OWNER_TOKEN),
      &extra,
    )
  }

  fn daemon_counter_sum(daemon: &Daemon, name: &'static str) -> u64 {
    (0..usize::from(SHARDS))
      .map(|part| {
        crate::daemon::observe_at(daemon, part, move |state| {
          state.refusals.get(name).copied().unwrap_or(0)
        })
      })
      .fold(0, u64::saturating_add)
  }

  fn assert_twice_identical(
    label: &str,
    first: (u16, String, Vec<u8>),
    second: (u16, String, Vec<u8>),
  ) {
    assert_eq!(first.0, 200, "first {label}");
    assert_eq!(second, first, "cached reply byte-identical for {label}");
  }

  fn check_small_and_bulk_hits(port: u16, name: &str, tip_hex: &str) {
    let small_queries = [
      format!("/{name}?cmd=heads"),
      format!("/{name}?cmd=capabilities"),
      format!("/{name}?cmd=branchmap"),
      format!("/{name}?cmd=listkeys&namespace=bookmarks"),
      format!("/{name}?cmd=batch&cmds=heads+%3Bcapabilities+%3Bbranchmap+"),
    ];
    for query in &small_queries {
      let first = hg_get(port, query, Some(OWNER_TOKEN), &[]);
      let second = hg_get(port, query, Some(OWNER_TOKEN), &[]);
      assert_twice_identical(query, first, second);
    }
    let stream_q = format!("/{name}?cmd=stream_out");
    assert_twice_identical(
      "stream_out",
      hg_get(port, &stream_q, Some(OWNER_TOKEN), &[]),
      hg_get(port, &stream_q, Some(OWNER_TOKEN), &[]),
    );
    assert_twice_identical(
      "stream2",
      getbundle_stream2(port, name),
      getbundle_stream2(port, name),
    );
    assert_twice_identical(
      "bundle2",
      getbundle_full(port, name, tip_hex),
      getbundle_full(port, name, tip_hex),
    );
  }

  /// Leap H3 + S7d2: do warm small read-only wire commands (`heads`, `capabilities`, `branchmap`,
  /// `listkeys`, read-only `batch`) and bulk full-clone commands (`stream_out`, `stream2`, full
  /// `bundle2`) twice against a real two-shard daemon. Expect byte-identical replies on cache hit
  /// and strictly rising non-vacuity counters (`hg_wire_cache_hits` and `hg_bulk_cache_hits`).
  #[test]
  fn small_and_bulk_wire_cache_hits_are_byte_identical_and_move_counters() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("a", "a.txt", b"hello-cache\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let tip_hex = crate::verbs::hex_of(&made.first().expect("commit 0").node);

    let before = (
      hg_wire_cache_hits(),
      hg_wire_cache_misses(),
      hg_bulk_cache_hits(),
      hg_bulk_cache_misses(),
    );
    check_small_and_bulk_hits(port, &name, &tip_hex);
    let daemon_hits = (
      daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS),
      daemon_counter_sum(&daemon, HG_BULK_CACHE_HITS),
    );
    daemon.stop();

    assert_eq!(
      (
        hg_wire_cache_hits() >= before.0.saturating_add(5),
        hg_wire_cache_misses() > before.1,
        hg_bulk_cache_hits() >= before.2.saturating_add(3),
        hg_bulk_cache_misses() >= before.3.saturating_add(3),
        daemon_hits.0 >= 5,
        daemon_hits.1 >= 3,
      ),
      (true, true, true, true, true, true),
      "wire and bulk non-vacuity counters moved"
    );
  }

  fn assert_heads_and_stream_moved(
    port: u16,
    name: &str,
    expected_head: &str,
    prev_stream: &[u8],
  ) -> Vec<u8> {
    let heads = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!(heads.2, format!("{expected_head}\n").into_bytes());
    let stream = hg_get(
      port,
      &format!("/{name}?cmd=stream_out"),
      Some(OWNER_TOKEN),
      &[],
    );
    assert_ne!(stream.2, prev_stream);
    stream.2
  }

  fn verify_bookmark_and_branch_invalidation(
    port: u16,
    name: &str,
    made: &[Made],
    k0: &[u8],
    prev_stream: &[u8],
    b0: &[u8],
  ) {
    let hex = |idx: usize| crate::verbs::hex_of(&made.get(idx).expect("made commit").node);
    let pk = hg_pushkey_post(port, name, "bookmarks", "live-bm", "", &hex(1));
    assert_eq!(pk.0, 200, "pushkey bookmark succeeded");
    let k1 = hg_get(
      port,
      &format!("/{name}?cmd=listkeys&namespace=bookmarks"),
      Some(OWNER_TOKEN),
      &[],
    );
    assert_ne!(k1.2, k0, "pushkey invalidated bookmarks listkeys");
    assert!(String::from_utf8_lossy(&k1.2).contains("live-bm"));

    hg_unbundle_post(port, name, &history_bundle(made, &[2]));
    let s2 = assert_heads_and_stream_moved(port, name, &hex(2), prev_stream);

    let br_before = hg_get(
      port,
      &format!("/{name}?cmd=branchmap"),
      Some(OWNER_TOKEN),
      &[],
    );
    assert!(!String::from_utf8_lossy(&br_before.2).contains("release"));
    hg_unbundle_post(port, name, &history_bundle(made, &[3]));
    let _s3 = assert_heads_and_stream_moved(port, name, &hex(3), &s2);
    let br_after = hg_get(
      port,
      &format!("/{name}?cmd=branchmap"),
      Some(OWNER_TOKEN),
      &[],
    );
    assert!(String::from_utf8_lossy(&br_after.2).contains("release"));
    let b3 = getbundle_full(port, name, &hex(3));
    assert_ne!(b3.2, b0, "branch push invalidated bundle2");
  }

  /// Leap H3 + S7d2: do warm `heads`, `branchmap`, `listkeys`, `batch`, `stream_out`, and full
  /// `bundle2` caches, then push (1) a new changeset, (2) a bookmark via `pushkey`, (3) a `.hgtags`
  /// tag commit, and (4) a new named branch commit. Expect immediate invalidation after EVERY push
  /// with zero stale reads.
  #[test]
  fn pushes_of_changeset_tag_bookmark_and_branch_immediately_invalidate_all_caches() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[
      ("c0", "a.txt", b"v0\n", None, "default"),
      ("c1", "b.txt", b"v1\n", Some(0), "default"),
      (
        "tag",
        ".hgtags",
        b"0000000000000000000000000000000000000000 v1\n",
        Some(1),
        "default",
      ),
      ("br", "c.txt", b"branch-data\n", Some(2), "release"),
    ]);
    let hex = |idx: usize| crate::verbs::hex_of(&made.get(idx).expect("made commit").node);

    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let h0 = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    let s0 = hg_get(
      port,
      &format!("/{name}?cmd=stream_out"),
      Some(OWNER_TOKEN),
      &[],
    );
    let b0 = getbundle_full(port, &name, &hex(0));
    let k0 = hg_get(
      port,
      &format!("/{name}?cmd=listkeys&namespace=bookmarks"),
      Some(OWNER_TOKEN),
      &[],
    );
    assert_eq!(h0.2, format!("{}\n", hex(0)).into_bytes());
    assert_twice_identical(
      "warm heads",
      h0,
      hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]),
    );
    assert_twice_identical(
      "warm stream_out",
      s0.clone(),
      hg_get(
        port,
        &format!("/{name}?cmd=stream_out"),
        Some(OWNER_TOKEN),
        &[],
      ),
    );
    assert_twice_identical(
      "warm bundle2",
      b0.clone(),
      getbundle_full(port, &name, &hex(0)),
    );

    hg_unbundle_post(port, &name, &history_bundle(&made, &[1]));
    let s1 = assert_heads_and_stream_moved(port, &name, &hex(1), &s0.2);
    let b1 = getbundle_full(port, &name, &hex(1));
    assert_ne!(b1.2, b0.2, "c1 invalidated bundle2");

    verify_bookmark_and_branch_invalidation(port, &name, &made, &k0.2, &s1, &b1.2);
    daemon.stop();
  }

  /// Minimal mock authenticator/repos/stores for direct Read-Anywhere off-owner unit testing.
  struct OffOwnerTokens;

  impl Authenticator for OffOwnerTokens {
    async fn prove(&self, credential: &Credential) -> Result<Proven, Unproven> {
      let secret = match credential {
        Credential::Basic { password, .. } => password.as_slice(),
        Credential::Bearer(tok) => tok.as_slice(),
      };
      if secret == OWNER_TOKEN.as_bytes() {
        Ok(Proven {
          principal: owner_principal(),
          bearer_expires_ns: None,
        })
      } else if secret == STRANGER_TOKEN.as_bytes() {
        Ok(Proven {
          principal: Principal::Uid {
            host: HostId(0),
            uid: STRANGER,
          },
          bearer_expires_ns: None,
        })
      } else {
        Err(Unproven::Unknown)
      }
    }
  }

  struct AwayRepos;

  impl Repositories for AwayRepos {
    fn locate(&self, _name: &str) -> Located {
      Located::Elsewhere(7)
    }

    fn find(&self, _name: &str) -> Option<RepositoryRecord> {
      None
    }
  }

  struct EmptyRepo;

  impl Repository for EmptyRepo {
    fn markers(&self) -> impl Iterator<Item = slates_hg::obsmarkers::Marker<'_>> {
      core::iter::empty()
    }
    fn count(&self) -> Rev {
      0
    }
    fn node(&self, _rev: Rev) -> Option<slates_hg::Node> {
      None
    }
    fn rev(&self, _node: &slates_hg::Node) -> Option<Rev> {
      None
    }
    fn parents(&self, _rev: Rev) -> [Option<Rev>; 2] {
      [None, None]
    }
    fn branch(&self, _rev: Rev) -> &[u8] {
      b"default"
    }
    fn closes(&self, _rev: Rev) -> bool {
      false
    }
    fn phase(&self, _rev: Rev) -> slates_hg::phases::Phase {
      slates_hg::phases::Phase::Public
    }
    fn publishing(&self) -> bool {
      true
    }
    fn bookmarks(&self) -> impl Iterator<Item = (&[u8], slates_hg::Node)> {
      core::iter::empty()
    }
    fn draft_roots(&self) -> impl Iterator<Item = slates_hg::Node> {
      core::iter::empty()
    }
    fn tags_file(
      &self,
      _rev: Rev,
      _admission: &mut Admission,
    ) -> Result<Option<slates_hg::Node>, slates_hg::serve::Refusal> {
      Ok(None)
    }
  }

  impl Store for EmptyRepo {
    fn rows_a_step(&self) -> u64 {
      u64::MAX
    }
    fn text_bytes_a_step(&self) -> u64 {
      u64::MAX
    }
    fn step_copy(&self) -> slates_hg::render::StepCopy {
      slates_hg::render::StepCopy::unlearned(u64::MAX, 128)
    }
    fn changeset_text(
      &self,
      _rev: Rev,
      _room: &mut Admission,
    ) -> Result<Option<Cow<'_, [u8]>>, slates_hg::PastAdmission> {
      Ok(None)
    }
    fn manifest(
      &self,
      _node: &slates_hg::Node,
      _room: &mut Admission,
    ) -> Result<Option<Logged<'_>>, slates_hg::PastAdmission> {
      Ok(None)
    }
    fn file_entry(
      &self,
      _path: &[u8],
      _node: &slates_hg::Node,
    ) -> Option<slates_hg::serve::getbundle::FileEntry> {
      None
    }
    fn manifest_linked(&self, _position: u64) -> Option<slates_hg::serve::getbundle::Linked> {
      None
    }
    fn file_linked_from(
      &self,
      _from: (&[u8], u64),
    ) -> Option<(Vec<u8>, u64, slates_hg::serve::getbundle::Linked)> {
      None
    }
    fn holds_manifest(&self, _node: &slates_hg::Node) -> bool {
      false
    }
    fn serves_every_changeset(&self) -> bool {
      true
    }
  }

  #[derive(Clone, Copy)]
  struct OffOwnerStores(u64);

  impl HgStores for OffOwnerStores {
    type Store<'s> = EmptyRepo;
    type Hold = ();
    fn holds(&self, _id: RepositoryId) -> bool {
      false
    }
    fn lend<R>(
      &mut self,
      _id: RepositoryId,
      _room: &mut Admission,
      _step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      None
    }
    fn hold(&mut self, _id: RepositoryId, _room: &mut Admission) -> Option<()> {
      None
    }
    fn lend_held<R>(
      &mut self,
      _hold: &(),
      _room: &mut Admission,
      _step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      None
    }
    async fn push(
      &mut self,
      _id: RepositoryId,
      _pushing: Pushing<'_>,
      _room: &mut Admission,
    ) -> Option<Outcome> {
      None
    }
    fn cache_context(&self) -> Option<(u64, usize, usize)> {
      Some((self.0, 1 << 20, 1 << 20))
    }
  }

  fn poll_ready<F: Future>(future: F) -> F::Output {
    let mut pinned = core::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    match pinned.as_mut().poll(&mut cx) {
      Poll::Ready(val) => val,
      Poll::Pending => panic!("expected immediate readiness"),
    }
  }

  fn parse_head(raw: &[u8]) -> Head<'_> {
    match HeadReader::new().read(raw, &mut slates_http::Admission::new(1 << 20)) {
      Ok(Progress::Complete { value, .. }) => value,
      other => panic!("unexpected head parse result: {other:?}"),
    }
  }

  fn test_record(id: RepositoryId, name: &str) -> RepositoryRecord {
    RepositoryRecord {
      index_bits: 0,
      id,
      name: name.to_owned(),
      tool: VcsTool::Mercurial,
      format: ObjectFormat::Sha1,
      default_branch: None,
      owner: owner_principal(),
      policy: RepositoryPolicy {
        version: 1,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    }
  }

  fn verify_off_owner_acl_and_direct_hit() {
    clear_local_for_test();
    let ns = 0x51a7_e501_u64;
    let repo_id = RepositoryId { bytes: [0x5a; 16] };
    let key = WireKey {
      namespace: ns,
      repo_name: "away-repo".to_owned(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    let body = format!("{ZERO_HEX}\n").into_bytes();
    let entry = SmallEntry::new(
      &key,
      repo_id,
      current_epoch(repo_id),
      test_record(repo_id, "away-repo"),
      slates_hg::http::MEDIA_TYPE_V1,
      body.clone(),
    );
    publish_small(key, entry, 1 << 20, 1 << 20);

    let mut site = HgSite::new(
      "slates".to_owned(),
      1 << 20,
      OffOwnerTokens,
      AwayRepos,
      OffOwnerStores(ns),
    );
    let owner_req = format!(
      "GET /away-repo?cmd=heads HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {OWNER_TOKEN}\r\n\r\n"
    );
    let owner_proven = Proven {
      principal: owner_principal(),
      bearer_expires_ns: None,
    };
    let hits_before = hg_wire_cache_hits();
    let Answer::Serve { mut exchange, .. } = site
      .decide_cached_proven(&parse_head(owner_req.as_bytes()), &owner_proven)
      .expect("off-owner cache hit")
      .answer
    else {
      panic!("expected direct off-owner Answer::Serve on hot cache");
    };
    let mut out = Vec::new();
    let more = poll_ready(exchange.reply(&mut out, ClientGone::never())).expect("reply succeeds");
    assert_eq!(
      (hg_wire_cache_hits() > hits_before, more, out),
      (true, false, body)
    );

    verify_off_owner_refusals(&mut site);
    clear_local_for_test();
  }

  fn verify_off_owner_refusals(site: &mut HgSite<OffOwnerTokens, AwayRepos, OffOwnerStores>) {
    let stranger_req = format!(
      "GET /away-repo?cmd=heads HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {STRANGER_TOKEN}\r\n\r\n"
    );
    let stranger_proven = Proven {
      principal: Principal::Uid {
        host: HostId(0),
        uid: STRANGER,
      },
      bearer_expires_ns: None,
    };
    let Answer::Refuse {
      status: stranger_status,
      ..
    } = site
      .decide_cached_proven(&parse_head(stranger_req.as_bytes()), &stranger_proven)
      .expect("stranger judged on off-owner cache")
      .answer
    else {
      panic!("stranger must be refused 403 on hot off-owner cache");
    };
    let anon_req = "GET /away-repo?cmd=heads HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let Answer::Refuse {
      status: anon_status,
      ..
    } = poll_ready(site.answer(&parse_head(anon_req.as_bytes()))).answer
    else {
      panic!("unauthenticated request must be refused 401 on hot cache");
    };
    assert_eq!(
      (stranger_status, anon_status),
      (Status::FORBIDDEN, Status::UNAUTHORIZED)
    );
  }

  /// Leap H3: do warm a repository's small cache on a real daemon and directly on an off-owner
  /// `HgSite` (`Located::Elsewhere`). Expect unauthenticated (`401`) and unauthorized (`403`)
  /// requests to STILL be refused even when the cache is hot, while authorized off-owner reads
  /// answer `200 OK` directly without `Answer::Move`.
  #[test]
  fn hot_cache_still_refuses_unauthenticated_and_unauthorized_and_serves_off_owner() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "f.txt", b"secret\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    assert_twice_identical(
      "warm heads",
      hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]),
      hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]),
    );
    let anon = hg_get(port, &format!("/{name}?cmd=heads"), None, &[]);
    let stranger = hg_get(
      port,
      &format!("/{name}?cmd=heads"),
      Some(STRANGER_TOKEN),
      &[],
    );
    daemon.stop();
    assert_eq!((anon.0, stranger.0), (401, 403));
    verify_off_owner_acl_and_direct_hit();
  }

  fn verify_small_lru_eviction(repo_id: RepositoryId, epoch: u64) {
    let record = test_record(repo_id, "cap-repo");
    let mk_small = |tag: &[u8]| {
      let key = WireKey {
        namespace: 0xca9e_u64,
        repo_name: "cap-repo".to_owned(),
        cmd: WireCmd::Listkeys,
        args: tag.to_vec(),
      };
      let entry = SmallEntry::new(
        &key,
        repo_id,
        epoch,
        record.clone(),
        slates_hg::http::MEDIA_TYPE_V1,
        vec![b'x'; 128],
      );
      (key, entry)
    };
    let (k1, e1) = mk_small(b"k1");
    let (k2, e2) = mk_small(b"k2");
    let (k3, e3) = mk_small(b"k3");
    let cap = e1.bytes.saturating_mul(2);
    set_small_cap_for_test(Some(cap));
    publish_small(k1.clone(), e1, cap, 0);
    publish_small(k2.clone(), e2, cap, 0);
    assert!(lookup_small(&k1).is_some());
    publish_small(k3.clone(), e3, cap, 0);
    assert_eq!(
      (
        small_used_bytes_for_test() <= cap,
        lookup_small(&k1).is_some(),
        lookup_small(&k2).is_none(),
        lookup_small(&k3).is_some(),
      ),
      (true, true, true, true)
    );
    set_small_cap_for_test(None);
  }

  fn verify_bulk_cap_and_pinned_lease(repo_id: RepositoryId, epoch: u64) {
    let bulk_cap = 512;
    set_bulk_cap_for_test(Some(bulk_cap));
    let bk1 = BulkKey {
      namespace: 0xca9e_u64,
      repo_id,
      kind: BulkKind::StreamOut,
      variant: b"v1".to_vec(),
    };
    let bk2 = BulkKey {
      namespace: 0xca9e_u64,
      repo_id,
      kind: BulkKind::FullBundle2,
      variant: b"v2".to_vec(),
    };
    let payload_a: Vec<u8> = (0..300usize)
      .map(|n| u8::try_from(n % 251).unwrap_or(0))
      .collect();
    assert!(insert_bulk(
      bk1.clone(),
      epoch,
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      payload_a.clone(),
      bulk_cap,
    ));
    let lease_a = lease_bulk(&bk1, epoch, 1).expect("active bulk lease on A");
    invalidate_repo(repo_id);
    let new_epoch = current_epoch(repo_id);
    let mut streamed = Vec::new();
    let mut off = 0;
    while off < lease_a.total_len() {
      off = lease_a.copy_chunk(off, 64, &mut streamed);
    }
    let used_while_leased = bulk_used_bytes_for_test();
    drop(lease_a);
    let ok_b = insert_bulk(
      bk2,
      new_epoch,
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      vec![b'B'; 300],
      bulk_cap,
    );
    let oversized = insert_bulk(
      bk1.clone(),
      new_epoch,
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      vec![b'Z'; bulk_cap.saturating_add(1)],
      bulk_cap,
    );
    assert_eq!(
      (
        lease_bulk(&bk1, epoch, 1).is_none(),
        lease_bulk(&bk1, new_epoch, 1).is_none(),
        streamed == payload_a,
        used_while_leased == payload_a.len(),
        ok_b,
        oversized,
        bulk_used_bytes_for_test() <= bulk_cap,
      ),
      (true, true, true, true, true, false, true)
    );
    set_bulk_cap_for_test(None);
  }

  /// Leap H3 + S7d2: do constrain small and bulk cache memory caps via test overrides, insert
  /// entries past the cap, and invalidate a bulk entry while an active `BulkLease` is streaming.
  /// Expect strict memory bound enforcement (`used <= cap`), LRU eviction of oldest entries, and
  /// consistent lease streaming until drop frees the retired buffer.
  #[test]
  fn tight_memory_cap_evicts_cleanly_and_active_bulk_lease_survives_invalidation() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x77; 16] };
    let epoch = current_epoch(repo_id);
    verify_small_lru_eviction(repo_id, epoch);
    verify_bulk_cap_and_pinned_lease(repo_id, epoch);
    clear_local_for_test();
  }

  fn stranger_principal() -> Principal {
    Principal::Uid {
      host: HostId(0),
      uid: STRANGER,
    }
  }

  fn stranger_read_rule(
    effect: slates_ipc::protocol::PolicyEffect,
  ) -> slates_ipc::protocol::PolicyRule {
    slates_ipc::protocol::PolicyRule {
      names: slates_ipc::protocol::PolicyNames::Branches,
      pattern: "*".to_owned(),
      right: slates_ipc::protocol::PolicyRight::Read,
      effect,
      who: slates_ipc::protocol::PolicyWho::AnyOf {
        entries: vec![slates_ipc::protocol::PolicyEntry::Is {
          principal: slates_ipc::protocol::Principal::Uid {
            host: 0,
            uid: STRANGER,
          },
        }],
      },
    }
  }

  fn set_repo_policy(
    daemon: &Daemon,
    name: &str,
    read_ver: u64,
    rules: Vec<slates_ipc::protocol::PolicyRule>,
  ) {
    let repo = name.to_owned();
    let reply = crate::daemon::observe_at(daemon, REPO_PARTITION, move |state| {
      crate::verbs::dispatch(
        state,
        1,
        &owner_principal(),
        RequestBody::SetRepositoryPolicy {
          repository: repo,
          read: read_ver,
          rules,
          hooks: Vec::new(),
          hooks_env: Vec::new(),
          signers: Vec::new(),
          hg_publishing: true,
        },
      )
    });
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  fn daemon_hg_site() -> crate::vcs_http::daemon_edge::DaemonHgSite {
    HgSite::new(
      "slates",
      1 << 20,
      crate::vcs_http::daemon_edge::RecordedCredentials,
      crate::vcs_http::daemon_edge::ShardRepositories,
      crate::vcs_store::hg_view::ServedViews,
    )
  }

  fn wait_off_owner_warm(daemon: &Daemon, name: &str) -> RepositoryId {
    let repo_id = crate::daemon::observe_at(daemon, REPO_PARTITION, {
      let name = name.to_owned();
      move |state| {
        state
          .db
          .partition()
          .repositories()
          .repository_named(&name)
          .expect("repo exists on owner partition")
          .id
      }
    });
    for _ in 0..2_000u32 {
      let name_owned = name.to_owned();
      let warmed = crate::daemon::observe_at(daemon, 0, move |state| {
        let key = WireKey {
          namespace: super::daemon_namespace(state),
          repo_name: name_owned,
          cmd: WireCmd::Heads,
          args: Vec::new(),
        };
        lookup_small(&key).is_some()
      });
      if warmed {
        return repo_id;
      }
      std::thread::yield_now();
    }
    panic!("off-owner shard 0 cache never received fan-out entry");
  }

  fn probe_off_owner_heads(
    daemon: &Daemon,
    name: &str,
    principal: Principal,
    token: &str,
  ) -> Option<Vec<u8>> {
    let name_owned = name.to_owned();
    let req = format!(
      "GET /{name}?cmd=heads HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n"
    );
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(daemon, 0, move |_state| {
      let task = slates_rt::futures::spawn(async move {
        assert!(
          matches!(
            crate::vcs_http::daemon_edge::ShardRepositories.locate(&name_owned),
            Located::Elsewhere(_)
          ),
          "shard 0 must be off-owner for this repository"
        );
        let mut site = daemon_hg_site();
        let proven = Proven {
          principal,
          bearer_expires_ns: None,
        };
        let result = match site.decide_cached_proven(&parse_head(req.as_bytes()), &proven) {
          None => None,
          Some(decided) => match decided.answer {
            Answer::Serve { mut exchange, .. } => {
              let mut out = Vec::new();
              let more = exchange
                .reply(&mut out, ClientGone::never())
                .await
                .expect("cached reply succeeds");
              assert!(!more);
              Some(out)
            }
            Answer::Refuse { status, .. } => {
              panic!("expected Answer::Serve on warm hit, got Answer::Refuse({status:?})")
            }
            Answer::RefuseWithBody { status, .. } => {
              panic!("expected Answer::Serve on warm hit, got Answer::RefuseWithBody({status:?})")
            }
            Answer::Move { shard, .. } => {
              panic!("expected Answer::Serve on warm hit, got Answer::Move({shard})")
            }
          },
        };
        let _ = tx.send(result);
      })
      .expect("spawn off-owner probe");
      let _ = slates_rt::futures::detach(task);
    });
    rx.recv_timeout(IO_TIMEOUT).expect("off-owner probe result")
  }

  /// Leap H3 security parity: do warm an off-owner shard's Read-Anywhere `HG_SMALL_CACHE` for a
  /// principal granted `Read` via `SetRepositoryPolicy`, verify the warm off-owner hit answers
  /// `200`, execute a live `SetRepositoryPolicy` denying that principal, and immediately query
  /// both the off-owner shard and loopback HTTP. Expect immediate cache invalidation on the
  /// off-owner shard and `403 Forbidden` on every subsequent request.
  #[test]
  fn live_set_policy_immediately_invalidates_off_owner_read_anywhere_cache() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"policy-live\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let expected_body = format!("{}\n", crate::verbs::hex_of(&made[0].node)).into_bytes();

    set_repo_policy(
      &daemon,
      &name,
      0,
      vec![stranger_read_rule(
        slates_ipc::protocol::PolicyEffect::Allow,
      )],
    );
    let warm_http = hg_get(
      port,
      &format!("/{name}?cmd=heads"),
      Some(STRANGER_TOKEN),
      &[],
    );
    assert_eq!((warm_http.0, warm_http.2), (200, expected_body.clone()));
    let _repo_id = wait_off_owner_warm(&daemon, &name);

    let hits_before = hg_wire_cache_hits();
    let off_owner_hit = probe_off_owner_heads(&daemon, &name, stranger_principal(), STRANGER_TOKEN);
    assert_eq!(off_owner_hit, Some(expected_body));
    assert!(
      hg_wire_cache_hits() > hits_before,
      "off-owner Read-Anywhere hit must move non-vacuity counter"
    );

    set_repo_policy(
      &daemon,
      &name,
      1,
      vec![stranger_read_rule(slates_ipc::protocol::PolicyEffect::Deny)],
    );

    let off_owner_after =
      probe_off_owner_heads(&daemon, &name, stranger_principal(), STRANGER_TOKEN);
    assert_eq!(
      off_owner_after, None,
      "off-owner Read-Anywhere cache must invalidate immediately on SetRepositoryPolicy"
    );

    for attempt in 0..8u32 {
      let reply = hg_get(
        port,
        &format!("/{name}?cmd=heads"),
        Some(STRANGER_TOKEN),
        &[],
      );
      assert_eq!(
        reply.0, 403,
        "attempt {attempt}: denied principal must receive 403 immediately"
      );
    }
    daemon.stop();
  }

  /// Leap H3 takeover parity: do warm an off-owner shard's Read-Anywhere cache, then trigger
  /// takeover owner tracking, owner forgetting, and host re-admission (`host_epoch` advance).
  /// Expect immediate off-owner cache invalidation after each ownership transition.
  #[test]
  fn takeover_and_readmission_immediately_invalidate_off_owner_read_anywhere_cache() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"takeover-live\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let expected_body = format!("{}\n", crate::verbs::hex_of(&made[0].node)).into_bytes();

    let warm = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!((warm.0, warm.2), (200, expected_body.clone()));
    let repo_id = wait_off_owner_warm(&daemon, &name);
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      Some(expected_body.clone())
    );

    crate::daemon::observe_at(&daemon, 0, move |state| {
      crate::takeover::track_owner_on_every_shard(
        state,
        slates_db::register::ObjectId(repo_id.bytes),
        HostId(2),
      );
    });
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      None,
      "track_owner_on_every_shard must invalidate off-owner cache"
    );

    let rewarm = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!(rewarm.0, 200);
    let _ = wait_off_owner_warm(&daemon, &name);
    crate::daemon::observe_at(&daemon, 0, move |state| {
      crate::takeover::forget_owner_on_every_shard(
        state,
        slates_db::register::ObjectId(repo_id.bytes),
      );
    });
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      None,
      "forget_owner_on_every_shard must invalidate off-owner cache"
    );

    let rewarm2 = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!(rewarm2.0, 200);
    let _ = wait_off_owner_warm(&daemon, &name);
    crate::daemon::observe_at(&daemon, 0, |state| {
      let mut next = state.fleet.configuration().clone();
      next.host_epoch = slates_db::register::HostEpoch(next.host_epoch.0.saturating_add(1));
      let members = state.fleet.members().to_vec();
      crate::readmission::install_placement(state, next, &members);
    });
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      None,
      "readmission host_epoch advance must invalidate off-owner cache"
    );
    daemon.stop();
  }
}
