//! Read-Anywhere generation-validated pre-rendered wire cache and owner-shard bulk payload cache
//! for Mercurial HTTP read commands (§4.17.3 "Pull and clone", R2, R3, R4, A-953).
//!
//! **Small wire replies (`heads`, `capabilities`, `branchmap`, `listkeys`, low-cardinality
//! read-only `batch`).** High-cardinality discovery commands (`known`, node-bearing `batch`) are
//! intentionally excluded so one-off negotiation queries never pollute the cache. On the owner
//! shard, replies are stored in a thread-local O(1) intrusive-index LRU [`ShardSmallCache`]
//! bounded by a derived memory cap with exact [`RepositoryRecord`] heap accounting (including
//! `rules`, `hooks`, `hooks_env`, and `signers`). To serve Read-Anywhere hits from EVERY shard
//! without `Control::Spawn` fan-out, detached tasks, `Arc`/`Mutex`/`RwLock`, per-shard RAM
//! duplication, or `unsafe`, the owner shard synchronously publishes one wire-encoded copy into a
//! bounded 4-way set-associative lock-free seqlock table ([`SHARED_SMALL`]) using the Boehm 2012
//! fence-to-fence protocol (`AtomicU64` payload words). Accepting shards read lock-free with zero
//! shared cache-line writes, validate [`REPO_EPOCHS`] in ~2 ns via one cache-line-padded
//! `AtomicU64::load(Ordering::Acquire)`, and STILL enforce full live `vcs_policy::reaches` ACL
//! checks on the cached [`RepositoryRecord`] after live credential authentication before answering
//! directly without `Answer::Move`.
//!
//! **Bulk payloads (`stream_out`, `stream2`, full-clone `bundle2`).** Stored once on the
//! repository's owner shard (never duplicated across shards so RSS stays bounded), charged against
//! both the shard's derived bulk cap (`min(reserve_per_shard, admittable + held)`) and live
//! `ShardBudget` (`Store::grow` / `budget.release`) for BOTH cached slots and in-flight
//! [`BulkRecorder`] buffers, with at most ONE active [`BulkRecorder`] per [`BulkKey`] so
//! concurrent cold clones never duplicate buffering. In-flight readers pin slots via `!Send` RAII
//! [`BulkLease`] handles returning explicit [`BulkLeaseError`] on missing slot or busy borrow.
//!
//! **Invalidation.** Every Hg push (`unbundle`, `pushkey`, `batch(pushkey)`), import, made commit,
//! rebuild, recount, live policy update (`SetRepositoryPolicy`), bookmark namespace change,
//! repository destroy, shard takeover, or owner-shard host re-admission yield
//! (`readmission::yield_repositories`) bumps the repository's [`REPO_EPOCHS`] slot with `AcqRel`
//! ordering and immediately retires owner-shard bulk and local small entries so dead payloads drop
//! from RSS right away. Host re-admission also rotates [`daemon_namespace`] on each shard as it
//! installs the advanced `host_epoch`.

use core::cell::RefCell;
use core::hash::BuildHasher;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use slates_db::catalog::{
  HookConfig, HooksEnvSection, HooksEnvVariable, PolicyEntry, PolicyRule, PolicyWho, Principal,
  RepositoryId, RepositoryPolicy, RepositoryRecord,
};
use slates_wire::Wire;

use crate::state::ShardState;

/// Counter: Mercurial small wire-cache hits served from pre-rendered bytes (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_WIRE_CACHE_HITS: &str = "vcs_http.hg_wire_cache_hits";
/// Counter: Mercurial small wire-cache misses rendered from the repository store (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_WIRE_CACHE_MISSES: &str = "vcs_http.hg_wire_cache_misses";
/// Counter: shared Read-Anywhere small-cache publishes skipped (oversized or contended slot).
/// Format: a counter name in the status report.
pub(crate) const HG_WIRE_CACHE_SHARED_SKIPPED: &str = "vcs_http.hg_wire_cache_shared_skipped";
/// Counter: Mercurial bulk clone-cache hits (`stream_out`, `stream2`, full `bundle2`, non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_HITS: &str = "vcs_http.hg_bulk_cache_hits";
/// Counter: Mercurial bulk clone-cache misses streamed from the store (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_MISSES: &str = "vcs_http.hg_bulk_cache_misses";
/// Counter: Mercurial bulk cache inserts or recorder growths refused (cap, budget, or stale epoch).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_REFUSED: &str = "vcs_http.hg_bulk_cache_refused";
/// Counter: concurrent cold-clone streams skipped from recording because one recorder is already
/// active for the same [`BulkKey`] (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_CACHE_DEDUP_SKIPPED: &str = "vcs_http.hg_bulk_cache_dedup_skipped";

/// Derived: one cache-line-padded generation slot per supported runtime shard partition
/// (`slates_rt::registry::MAX_SHARDS`, 1024 × 128 B = 128 KiB static BSS fitting inside one L2
/// slice); mixing all 16 bytes of `RepositoryId` (host + partition + counter) isolates unrelated
/// repositories onto independent 128-byte cache lines while rare collisions only force a safe miss.
const EPOCH_SLOTS: usize = slates_rt::registry::MAX_SHARDS;

/// Format: SplitMix64 first mixing multiplier (Steele et al., OOPSLA'14) spreading host,
/// partition, and counter bits uniformly across [`EPOCH_SLOTS`].
const SPLITMIX_MULT: u64 = 0xbf58_476d_1ce4_e5b9;
/// Format: SplitMix64 second mixing multiplier (Steele et al., OOPSLA'14) preventing periodic
/// repeated-byte ids from cancelling across the two 64-bit halves.
const SPLITMIX_MULT_2: u64 = 0x94d0_49bb_1331_11eb;
/// Format: half the width of a `u64` (32 bits) used to rotate the partition/counter half before add.
const HALF_U64_BITS: u32 = 32;
/// Format: SplitMix64 high-bit avalanche shift (Steele et al., OOPSLA'14).
const SPLITMIX_SHIFT: u32 = 30;

/// Format: bytes in one 64-bit atomic word of a shared seqlock payload slot.
const WORD_BYTES: usize = core::mem::size_of::<u64>();
/// Derived: 64-bit atomic payload words per Read-Anywhere seqlock slot, derived from RFC 9110 §3.1
/// `slates_http::MAX_LINE` (`8000` bytes / 8 = `1000` words) so low-cardinality wire replies plus
/// their wire-encoded `RepositoryRecord` fit in one slot without magic sizing.
const SHARED_SLOT_WORDS: usize = slates_http::MAX_LINE / WORD_BYTES;
/// Derived: exact byte capacity of one Read-Anywhere seqlock slot payload (`8000` bytes).
const SHARED_SLOT_BYTES: usize = SHARED_SLOT_WORDS * WORD_BYTES;
/// Shape: 4-way set associativity matching CPU L1/L2 cache associativity to avoid conflict misses
/// across repositories hashing to the same bucket while bounding lookup probes to 4 cache lines.
const SHARED_WAYS: usize = 4;
/// Derived: set count (`MAX_SHARDS / SHARED_WAYS²`, 64 sets × 4 ways = 256 shared slots ≈ 2 MiB
/// allocated lazily on first Mercurial HTTP publish), bounding process-wide Read-Anywhere RAM to
/// one shared copy across all shards.
const SHARED_SETS: usize = slates_rt::registry::MAX_SHARDS / (SHARED_WAYS * SHARED_WAYS);
/// Derived: total shared Read-Anywhere seqlock slots (`SHARED_SETS * SHARED_WAYS`).
const SHARED_TOTAL_SLOTS: usize = SHARED_SETS * SHARED_WAYS;
/// Format: even seqlock increment between successive published snapshots (`0` = empty, odd = write
/// in progress, even `>= 2` = readable).
const SEQLOCK_STEP: u64 = 2;
/// Shape: each local [`ShardSmallCache`] entry keeps its [`WireKey`] in both its lookup map and its
/// arena node (for O(1) tail eviction without reverse-scanning the map).
const SMALL_KEY_COPIES: usize = 2;
/// Derived: geometric buffer doubling factor (CLRS amortized O(N) growth, matching A-948
/// `git::upload::reserve_request_bytes`).
const BULK_GROWTH_FACTOR: usize = 2;

/// One repository generation bucket on its own 128-byte cache line (Apple M-series / x86-64 L2
/// spatial prefetcher isolation; R2 zero locks).
/// Shape: 128-byte cache-line alignment.
#[repr(align(128))]
struct PaddedEpoch(AtomicU64);

/// Per-shard padded hit/miss/refusal telemetry counters avoiding cross-core cache-line bouncing on
/// hot Read-Anywhere cache hits (AGENTS.md §3).
/// Shape: 128-byte cache-line alignment.
#[repr(align(128))]
struct ShardCounters {
  wire_hits: AtomicU64,
  wire_misses: AtomicU64,
  wire_shared_skipped: AtomicU64,
  bulk_hits: AtomicU64,
  bulk_misses: AtomicU64,
  bulk_refused: AtomicU64,
  bulk_dedup_skipped: AtomicU64,
}

impl ShardCounters {
  const fn new() -> Self {
    Self {
      wire_hits: AtomicU64::new(0),
      wire_misses: AtomicU64::new(0),
      wire_shared_skipped: AtomicU64::new(0),
      bulk_hits: AtomicU64::new(0),
      bulk_misses: AtomicU64::new(0),
      bulk_refused: AtomicU64::new(0),
      bulk_dedup_skipped: AtomicU64::new(0),
    }
  }
}

/// Process-lifetime lock-free generation table (never 0; starts at 1).
static REPO_EPOCHS: [PaddedEpoch; EPOCH_SLOTS] =
  [const { PaddedEpoch(AtomicU64::new(1)) }; EPOCH_SLOTS];

/// Per-shard non-vacuity counters indexed by runtime shard slot.
static COUNTERS: [ShardCounters; slates_rt::registry::MAX_SHARDS] =
  [const { ShardCounters::new() }; slates_rt::registry::MAX_SHARDS];

/// Splits `id` into `(host_hi, partition_and_counter_lo)` words.
fn split_repo_id(id: RepositoryId) -> (u64, u64) {
  let hi = u64::from_be_bytes(
    id.bytes
      .first_chunk::<WORD_BYTES>()
      .copied()
      .unwrap_or_default(),
  );
  let lo = u64::from_be_bytes(
    id.bytes
      .last_chunk::<WORD_BYTES>()
      .copied()
      .unwrap_or_default(),
  );
  (hi, lo)
}

/// Recombines `(host_hi, partition_and_counter_lo)` words into a [`RepositoryId`].
fn join_repo_id(hi: u64, lo: u64) -> RepositoryId {
  let mut bytes = [0u8; core::mem::size_of::<RepositoryId>()];
  if let Some(first) = bytes.first_chunk_mut::<WORD_BYTES>() {
    *first = hi.to_be_bytes();
  }
  if let Some(last) = bytes.last_chunk_mut::<WORD_BYTES>() {
    *last = lo.to_be_bytes();
  }
  RepositoryId { bytes }
}

/// Maps `id` to its generation bucket in [`REPO_EPOCHS`], mixing all 16 bytes (creator host,
/// partition, and counter) so distinct repositories minted on one host never collapse to one slot.
fn epoch_slot(id: RepositoryId) -> usize {
  let (hi, lo) = split_repo_id(id);
  let mixed = hi
    .wrapping_mul(SPLITMIX_MULT)
    .wrapping_add(lo.rotate_left(HALF_U64_BITS))
    .wrapping_mul(SPLITMIX_MULT_2);
  let spread = mixed ^ (mixed >> SPLITMIX_SHIFT);
  let slots = u64::try_from(EPOCH_SLOTS).unwrap_or(1);
  usize::try_from(spread.checked_rem(slots).unwrap_or(0)).unwrap_or(0)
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
      cache.flush_shard_releases();
    }
  });
}

/// Like [`invalidate_repo`] when the caller already holds `&mut ShardState`, immediately returning
/// any retired owner-shard bulk cache reservations to `state.store.budget`.
pub(crate) fn invalidate_repo_in(state: &mut ShardState, id: RepositoryId) {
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
      cache.flush_shard_releases_in(state);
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

/// Records one skipped publish to [`SHARED_SMALL`] (oversized payload or contended slot).
fn record_wire_shared_skipped() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.wire_shared_skipped.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_WIRE_CACHE_SHARED_SKIPPED, 1));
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

/// Records one refused bulk cache insert or recorder reservation (cap, budget, or stale epoch).
pub(crate) fn record_bulk_refused() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.bulk_refused.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_CACHE_REFUSED, 1));
}

/// Records one concurrent cold-clone stream skipped from recording because another recorder is
/// already active for the same [`BulkKey`].
fn record_bulk_dedup_skipped() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.bulk_dedup_skipped.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_CACHE_DEDUP_SKIPPED, 1));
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

/// Total refused bulk cache inserts or recorder reservations across all shard slots.
#[cfg(test)]
pub(crate) fn hg_bulk_cache_refused() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_refused.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total concurrent cold-clone streams deduplicated against an active [`BulkRecorder`].
#[cfg(test)]
pub(crate) fn hg_bulk_cache_dedup_skipped() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_dedup_skipped.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Stable namespace hash identifying the active daemon instance and host epoch so sequential or
/// concurrent in-process test daemons sharing repository names never cross-contaminate caches,
/// and a host re-admission (`readmission::install_placement`, advancing `host_epoch`) immediately
/// rotates each shard's lookup namespace.
pub(crate) fn daemon_namespace(state: &ShardState) -> u64 {
  let mut hasher = blake3::Hasher::new();
  hasher.update(state.config.instance.as_bytes());
  hasher.update(&state.fleet.configuration().host_epoch.0.to_le_bytes());
  let digest = hasher.finalize();
  u64::from_le_bytes(
    digest
      .as_bytes()
      .first_chunk::<WORD_BYTES>()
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

/// Derived bulk clone-cache byte ceiling on this owner shard: bounded by the lesser of the shard's
/// derived memory-class share (`DaemonConfig::reserve_per_shard`) and live admittable headroom
/// (`Store::admittable()`, which already excludes operation headroom and pressure holds) plus the
/// bytes this shard's bulk cache has already charged to `ShardBudget`.
pub(crate) fn bulk_cache_cap_bytes(state: &ShardState) -> usize {
  let held = HG_BULK_CACHE.with(|cell| {
    cell
      .try_borrow()
      .map_or(0, |cache| cache.shard_charged_bytes)
  });
  let available = state.store.admittable().saturating_add(held);
  let bound = state.config.reserve_per_shard.min(available);
  usize::try_from(bound).unwrap_or(usize::MAX)
}

/// Cacheable low-cardinality read-only Mercurial wire commands.
#[derive(Wire, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum WireCmd {
  Heads,
  Capabilities,
  Branchmap,
  Listkeys,
  Batch,
}

/// Key for one cached small read-only Mercurial HTTP wire reply.
#[derive(Wire, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// Heap bytes owned by `principal` beyond `size_of::<Principal>()`.
fn principal_heap_bytes(principal: &Principal) -> usize {
  match principal {
    Principal::Sid { sid, .. } => sid.capacity(),
    Principal::Uid { .. } | Principal::Certificate { .. } | Principal::Consumer { .. } => 0,
  }
}

/// Heap bytes owned by `rule` beyond `size_of::<PolicyRule>()`.
fn policy_rule_heap_bytes(rule: &PolicyRule) -> usize {
  let who_bytes = match &rule.who {
    PolicyWho::Anyone => 0,
    PolicyWho::AnyOf { entries } => entries
      .capacity()
      .saturating_mul(core::mem::size_of::<PolicyEntry>())
      .saturating_add(entries.iter().fold(0usize, |acc, entry| {
        let principal = match entry {
          PolicyEntry::Is { principal } | PolicyEntry::IsNot { principal } => principal,
        };
        acc.saturating_add(principal_heap_bytes(principal))
      })),
  };
  rule.pattern.capacity().saturating_add(who_bytes)
}

/// Heap bytes owned by `sections` beyond `size_of::<Vec<HooksEnvSection>>()`.
fn hooks_env_heap_bytes(sections: &[HooksEnvSection]) -> usize {
  sections.iter().fold(0usize, |acc, section| {
    let vars = section
      .variables
      .capacity()
      .saturating_mul(core::mem::size_of::<HooksEnvVariable>())
      .saturating_add(section.variables.iter().fold(0usize, |va, var| {
        va.saturating_add(var.name.capacity())
          .saturating_add(var.value.capacity())
      }));
    acc
      .saturating_add(section.name.capacity())
      .saturating_add(vars)
  })
}

/// Heap bytes owned by `policy` beyond `size_of::<RepositoryPolicy>()`.
fn policy_heap_bytes(policy: &RepositoryPolicy) -> usize {
  let rules = policy
    .rules
    .capacity()
    .saturating_mul(core::mem::size_of::<PolicyRule>())
    .saturating_add(policy.rules.iter().fold(0usize, |acc, rule| {
      acc.saturating_add(policy_rule_heap_bytes(rule))
    }));
  let hooks = policy
    .hooks
    .capacity()
    .saturating_mul(core::mem::size_of::<HookConfig>())
    .saturating_add(policy.hooks.iter().fold(0usize, |acc, hook| {
      acc
        .saturating_add(hook.name.capacity())
        .saturating_add(hook.program.capacity())
    }));
  let hooks_env = policy
    .hooks_env
    .capacity()
    .saturating_mul(core::mem::size_of::<HooksEnvSection>())
    .saturating_add(hooks_env_heap_bytes(&policy.hooks_env));
  let signers = policy
    .signers
    .capacity()
    .saturating_mul(core::mem::size_of::<Vec<u8>>())
    .saturating_add(
      policy
        .signers
        .iter()
        .fold(0usize, |acc, signer| acc.saturating_add(signer.capacity())),
    );
  rules
    .saturating_add(hooks)
    .saturating_add(hooks_env)
    .saturating_add(signers)
}

/// Exact owned heap byte footprint of `record` beyond `size_of::<RepositoryRecord>()`.
pub(crate) fn repository_record_heap_bytes(record: &RepositoryRecord) -> usize {
  record
    .name
    .capacity()
    .saturating_add(record.default_branch.as_ref().map_or(0, String::capacity))
    .saturating_add(principal_heap_bytes(&record.owner))
    .saturating_add(policy_heap_bytes(&record.policy))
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
  /// Accounted memory size in bytes (struct overhead + exact heap capacities).
  bytes: usize,
}

impl SmallEntry {
  /// Builds an entry whose accounted byte footprint includes exact struct overhead, key buffers,
  /// full [`RepositoryRecord`] heap allocations (`rules`, `hooks`, `hooks_env`, `signers`), and
  /// wire payload capacity.
  pub(crate) fn new(
    key: &WireKey,
    repo_id: RepositoryId,
    epoch: u64,
    repository: RepositoryRecord,
    media_type: &'static [u8],
    body: Vec<u8>,
  ) -> Self {
    let policy_version = repository.policy.version;
    let fixed = core::mem::size_of::<Option<SmallNode>>()
      .saturating_add(core::mem::size_of::<(WireKey, usize)>())
      .saturating_add(core::mem::size_of::<(RepositoryId, usize)>());
    let key_heap = key
      .repo_name
      .capacity()
      .saturating_add(key.args.capacity())
      .saturating_mul(SMALL_KEY_COPIES);
    let bytes = fixed
      .saturating_add(key_heap)
      .saturating_add(repository_record_heap_bytes(&repository))
      .saturating_add(body.capacity());
    Self {
      repo_id,
      epoch,
      policy_version,
      repository,
      media_type,
      body,
      bytes,
    }
  }
}

/// One node in [`ShardSmallCache`]'s intrusive index-based LRU list (zero `unsafe`).
struct SmallNode {
  key: WireKey,
  entry: SmallEntry,
  prev: Option<usize>,
  next: Option<usize>,
}

/// Bounded per-shard O(1) intrusive-index LRU cache of pre-rendered small read-only Hg wire
/// responses.
#[derive(Default)]
struct ShardSmallCache {
  nodes: Vec<Option<SmallNode>>,
  free: Vec<usize>,
  index: HashMap<WireKey, usize>,
  by_repo: BTreeSet<(RepositoryId, usize)>,
  head: Option<usize>,
  tail: Option<usize>,
  used_bytes: usize,
  #[cfg(test)]
  cap_override: Option<usize>,
}

impl ShardSmallCache {
  /// Unlinks `slot` from the doubly-linked LRU index list in O(1).
  fn unlink(&mut self, slot: usize) {
    let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) else {
      return;
    };
    let prev = node.prev.take();
    let next = node.next.take();
    match prev {
      Some(p) => {
        if let Some(pnode) = self.nodes.get_mut(p).and_then(Option::as_mut) {
          pnode.next = next;
        }
      }
      None => self.head = next,
    }
    match next {
      Some(n) => {
        if let Some(nnode) = self.nodes.get_mut(n).and_then(Option::as_mut) {
          nnode.prev = prev;
        }
      }
      None => self.tail = prev,
    }
  }

  /// Pushes detached `slot` to the MRU front of the LRU list in O(1).
  fn push_front(&mut self, slot: usize) {
    let old_head = self.head;
    if let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) {
      node.prev = None;
      node.next = old_head;
    }
    match old_head {
      Some(h) => {
        if let Some(hnode) = self.nodes.get_mut(h).and_then(Option::as_mut) {
          hnode.prev = Some(slot);
        }
      }
      None => self.tail = Some(slot),
    }
    self.head = Some(slot);
  }

  /// Removes `slot` from the LRU list, index maps, and byte accounting in O(1) amortized.
  fn remove_slot(&mut self, slot: usize) {
    self.unlink(slot);
    let Some(node) = self.nodes.get_mut(slot).and_then(Option::take) else {
      return;
    };
    self.used_bytes = self.used_bytes.saturating_sub(node.entry.bytes);
    self.index.remove(&node.key);
    self.by_repo.remove(&(node.entry.repo_id, slot));
    self.free.push(slot);
  }

  /// Removes `key` if present.
  fn remove_key(&mut self, key: &WireKey) {
    if let Some(&slot) = self.index.get(key) {
      self.remove_slot(slot);
    }
  }

  /// Removes every entry belonging to `repo_id` via `by_repo` without scanning unrelated repos.
  fn evict_repo(&mut self, repo_id: RepositoryId) {
    let doomed: Vec<usize> = self
      .by_repo
      .range((repo_id, 0)..=(repo_id, usize::MAX))
      .map(|&(_, slot)| slot)
      .collect();
    for slot in doomed {
      self.remove_slot(slot);
    }
  }

  /// Evicts least-recently-used tail entries in O(1) per eviction ONLY while `used + needed > cap`.
  fn make_room(&mut self, needed: usize, cap: usize) {
    while self.used_bytes.saturating_add(needed) > cap {
      let Some(oldest) = self.tail else {
        break;
      };
      self.remove_slot(oldest);
    }
  }

  /// Allocates a slot index from the free list or appends to the arena.
  fn alloc_slot(&mut self, node: SmallNode) -> usize {
    if let Some(slot) = self.free.pop()
      && let Some(cell) = self.nodes.get_mut(slot)
    {
      *cell = Some(node);
      return slot;
    }
    let slot = self.nodes.len();
    self.nodes.push(Some(node));
    slot
  }

  /// Inserts `entry` under `key` within `cap`, returning whether it was newly inserted for this
  /// `(repo_id, epoch, policy_version)`.
  fn insert(&mut self, key: WireKey, entry: SmallEntry, cap: usize) -> bool {
    #[cfg(test)]
    let cap = self.cap_override.unwrap_or(cap);
    if entry.bytes > cap || current_epoch(entry.repo_id) != entry.epoch {
      return false;
    }
    let already_fresh = self.index.get(&key).is_some_and(|&slot| {
      self
        .nodes
        .get(slot)
        .and_then(Option::as_ref)
        .is_some_and(|existing| {
          existing.entry.repo_id == entry.repo_id
            && existing.entry.epoch == entry.epoch
            && existing.entry.policy_version == entry.policy_version
        })
    });
    self.remove_key(&key);
    self.make_room(entry.bytes, cap);
    if self.used_bytes.saturating_add(entry.bytes) > cap {
      return false;
    }
    let repo_id = entry.repo_id;
    let bytes = entry.bytes;
    let node = SmallNode {
      key: key.clone(),
      entry,
      prev: None,
      next: None,
    };
    let slot = self.alloc_slot(node);
    self.used_bytes = self.used_bytes.saturating_add(bytes);
    self.index.insert(key, slot);
    self.by_repo.insert((repo_id, slot));
    self.push_front(slot);
    !already_fresh
  }

  /// Looks up `key` in O(1), lazily dropping generation-stale entries on access.
  fn get(&mut self, key: &WireKey) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
    let slot = *self.index.get(key)?;
    let stale = self
      .nodes
      .get(slot)
      .and_then(Option::as_ref)
      .is_some_and(|node| current_epoch(node.entry.repo_id) != node.entry.epoch);
    if stale {
      self.remove_slot(slot);
      return None;
    }
    if self.head != Some(slot) {
      self.unlink(slot);
      self.push_front(slot);
    }
    let node = self.nodes.get(slot).and_then(Option::as_ref)?;
    Some((
      node.entry.repository.clone(),
      node.entry.media_type,
      node.entry.body.clone(),
      node.entry.policy_version,
    ))
  }
}

/// Wire-encoded payload carried in one [`SharedSmallSlot`] (zero `unsafe`, zero manual framing).
#[derive(Wire)]
struct SharedWireRecord {
  key: WireKey,
  repository: RepositoryRecord,
  body: Vec<u8>,
}

/// One lock-free Read-Anywhere small-cache slot using Boehm 2012 fence-to-fence seqlock ordering
/// over `AtomicU64` words (zero locks, zero `Arc`/`Mutex`/`RwLock`, zero `unsafe`, zero shared
/// writes on read hits).
/// Shape: 128-byte cache-line alignment isolating neighboring slots.
#[repr(align(128))]
struct SharedSmallSlot {
  /// Seqlock sequence: `0` = empty, odd = writer active, even `>= 2` = published readable snapshot.
  seq: AtomicU64,
  /// Keyed SipHash-1-3 digest of [`WireKey`] for fast rejection before reading payload words.
  key_hash: AtomicU64,
  /// Creator-host half of `RepositoryId`.
  repo_id_hi: AtomicU64,
  /// Partition + counter half of `RepositoryId`.
  repo_id_lo: AtomicU64,
  /// Repository epoch in [`REPO_EPOCHS`] captured before rendering.
  epoch: AtomicU64,
  /// Policy version captured when rendered.
  policy_version: AtomicU64,
  /// Monotonic write order counter for victim selection inside a 4-way set.
  write_order: AtomicU64,
  /// Encoded payload length in bytes (`<= SHARED_SLOT_BYTES`).
  payload_len: AtomicU64,
  /// Fixed-size atomic word payload buffer (`SHARED_SLOT_BYTES` bytes).
  payload: Box<[AtomicU64]>,
}

impl SharedSmallSlot {
  fn new() -> Self {
    let payload: Vec<AtomicU64> = (0..SHARED_SLOT_WORDS).map(|_| AtomicU64::new(0)).collect();
    Self {
      seq: AtomicU64::new(0),
      key_hash: AtomicU64::new(0),
      repo_id_hi: AtomicU64::new(0),
      repo_id_lo: AtomicU64::new(0),
      epoch: AtomicU64::new(0),
      policy_version: AtomicU64::new(0),
      write_order: AtomicU64::new(0),
      payload_len: AtomicU64::new(0),
      payload: payload.into_boxed_slice(),
    }
  }
}

/// RAII guard restoring an acquired [`SharedSmallSlot`] seqlock sequence to even on drop so a
/// writer can never leave a slot wedged odd.
struct SlotWriteGuard<'a> {
  slot: &'a SharedSmallSlot,
  done_seq: u64,
}

impl Drop for SlotWriteGuard<'_> {
  fn drop(&mut self) {
    self.slot.seq.store(self.done_seq, Ordering::Release);
  }
}

/// Process-wide lazily allocated 4-way set-associative Read-Anywhere small-cache table.
struct SharedSmallTable {
  slots: Box<[SharedSmallSlot]>,
  write_clock: PaddedEpoch,
}

impl SharedSmallTable {
  fn new() -> Self {
    let slots: Vec<SharedSmallSlot> = (0..SHARED_TOTAL_SLOTS)
      .map(|_| SharedSmallSlot::new())
      .collect();
    Self {
      slots: slots.into_boxed_slice(),
      write_clock: PaddedEpoch(AtomicU64::new(1)),
    }
  }
}

/// Per-process keyed SipHash-1-3 state hashing [`WireKey`]s into [`SHARED_SMALL`] buckets.
static SHARED_SMALL_HASHER: OnceLock<RandomState> = OnceLock::new();
/// Lazily initialized Read-Anywhere shared small-cache table (0 B RSS until first Hg HTTP publish).
static SHARED_SMALL: OnceLock<SharedSmallTable> = OnceLock::new();

/// Computes a keyed 64-bit hash of `key` for [`SHARED_SMALL`] set selection and fast rejection.
fn shared_key_hash(key: &WireKey) -> u64 {
  SHARED_SMALL_HASHER
    .get_or_init(RandomState::new)
    .hash_one(key)
}

/// Returns the first slot index of the 4-way set for `key_hash`.
fn shared_set_start(key_hash: u64) -> usize {
  let sets = u64::try_from(SHARED_SETS).unwrap_or(1);
  let set = usize::try_from(key_hash.checked_rem(sets).unwrap_or(0)).unwrap_or(0);
  set.saturating_mul(SHARED_WAYS)
}

/// Copies `len` bytes out of `slot.payload` via `Relaxed` 64-bit atomic loads.
fn copy_slot_bytes(slot: &SharedSmallSlot, len: usize) -> Option<Vec<u8>> {
  let words = len.div_ceil(WORD_BYTES);
  let slice = slot.payload.get(..words)?;
  let mut out = Vec::with_capacity(words.saturating_mul(WORD_BYTES));
  for word in slice {
    out.extend_from_slice(&word.load(Ordering::Relaxed).to_le_bytes());
  }
  out.truncate(len);
  Some(out)
}

/// Copies `bytes` into `slot.payload` via `Relaxed` 64-bit atomic stores.
fn write_slot_bytes(slot: &SharedSmallSlot, bytes: &[u8]) {
  for (index, chunk) in bytes.chunks(WORD_BYTES).enumerate() {
    let mut buf = [0u8; WORD_BYTES];
    if let Some(dst) = buf.get_mut(..chunk.len()) {
      dst.copy_from_slice(chunk);
    }
    if let Some(word) = slot.payload.get(index) {
      word.store(u64::from_le_bytes(buf), Ordering::Relaxed);
    }
  }
}

/// Decodes and validates one [`SharedWireRecord`] copied from a consistent seqlock snapshot.
fn decode_shared_record(
  bytes: &[u8],
  key: &WireKey,
  repo_id: RepositoryId,
  policy_version: u64,
) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let mut cursor = bytes;
  let record = SharedWireRecord::decode(&mut cursor).ok()?;
  if !cursor.is_empty()
    || record.key != *key
    || record.repository.id != repo_id
    || record.repository.policy.version != policy_version
  {
    return None;
  }
  Some((
    record.repository,
    slates_hg::http::MEDIA_TYPE_V1,
    record.body,
    policy_version,
  ))
}

/// Attempts one wait-free Boehm-2012 fence-to-fence seqlock read from `slot`.
fn read_shared_slot(
  slot: &SharedSmallSlot,
  key: &WireKey,
  key_hash: u64,
) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let s1 = slot.seq.load(Ordering::Acquire);
  if s1 == 0 || (s1 & 1) != 0 || slot.key_hash.load(Ordering::Relaxed) != key_hash {
    return None;
  }
  let repo_id = join_repo_id(
    slot.repo_id_hi.load(Ordering::Relaxed),
    slot.repo_id_lo.load(Ordering::Relaxed),
  );
  let epoch = slot.epoch.load(Ordering::Relaxed);
  let policy_version = slot.policy_version.load(Ordering::Relaxed);
  let len = usize::try_from(slot.payload_len.load(Ordering::Relaxed)).ok()?;
  if len == 0 || len > SHARED_SLOT_BYTES || current_epoch(repo_id) != epoch {
    return None;
  }
  let bytes = copy_slot_bytes(slot, len)?;
  core::sync::atomic::fence(Ordering::Acquire);
  let s2 = slot.seq.load(Ordering::Relaxed);
  if s1 != s2 || current_epoch(repo_id) != epoch {
    return None;
  }
  decode_shared_record(&bytes, key, repo_id, policy_version)
}

/// Wait-free Read-Anywhere lookup across the 4-way set in [`SHARED_SMALL`] (zero shared writes).
fn lookup_shared_small(key: &WireKey) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let table = SHARED_SMALL.get()?;
  let key_hash = shared_key_hash(key);
  let start = shared_set_start(key_hash);
  let ways = table.slots.get(start..start.saturating_add(SHARED_WAYS))?;
  for slot in ways {
    if let Some(hit) = read_shared_slot(slot, key, key_hash) {
      return Some(hit);
    }
  }
  None
}

/// Ranks a candidate way in a 4-way set for replacement: lower tuple wins
/// `(tier: 0=same key, 1=empty, 2=stale epoch, 3=live LRU; write_order)`.
fn slot_victim_rank(
  slot: &SharedSmallSlot,
  key_hash: u64,
  repo_id: RepositoryId,
) -> Option<(u8, u64)> {
  let seq = slot.seq.load(Ordering::Acquire);
  if (seq & 1) != 0 || seq.checked_add(SEQLOCK_STEP).is_none() {
    return None;
  }
  if seq == 0 {
    return Some((1, 0));
  }
  let slot_repo = join_repo_id(
    slot.repo_id_hi.load(Ordering::Relaxed),
    slot.repo_id_lo.load(Ordering::Relaxed),
  );
  let slot_hash = slot.key_hash.load(Ordering::Relaxed);
  let slot_epoch = slot.epoch.load(Ordering::Relaxed);
  let order = slot.write_order.load(Ordering::Relaxed);
  if slot_hash == key_hash && slot_repo == repo_id {
    return Some((0, order));
  }
  /// Shape: victim priority tier for generation-stale slots (evicted before live entries).
  const STALE_TIER: u8 = 2;
  /// Shape: victim priority tier for live entries (evicted oldest `write_order` first).
  const LIVE_TIER: u8 = 3;
  if current_epoch(slot_repo) != slot_epoch {
    Some((STALE_TIER, order))
  } else {
    Some((LIVE_TIER, order))
  }
}

/// Attempts a non-blocking seqlock claim (`s -> s + 1`) on `slot`.
fn try_claim_slot(slot: &SharedSmallSlot) -> Option<SlotWriteGuard<'_>> {
  let seq = slot.seq.load(Ordering::Acquire);
  if (seq & 1) != 0 {
    return None;
  }
  let writing = seq.checked_add(1)?;
  let done_seq = seq.checked_add(SEQLOCK_STEP)?;
  slot
    .seq
    .compare_exchange(seq, writing, Ordering::Acquire, Ordering::Relaxed)
    .ok()?;
  Some(SlotWriteGuard { slot, done_seq })
}

/// Synchronously publishes one wire-encoded entry into [`SHARED_SMALL`] with zero `Control::Spawn`,
/// zero blocking, and zero per-shard duplication.
fn publish_shared_small(key: &WireKey, entry: &SmallEntry) {
  if entry.media_type != slates_hg::http::MEDIA_TYPE_V1 {
    return;
  }
  let record = SharedWireRecord {
    key: key.clone(),
    repository: entry.repository.clone(),
    body: entry.body.clone(),
  };
  let mut encoded = Vec::new();
  record.encode(&mut encoded);
  if encoded.is_empty() || encoded.len() > SHARED_SLOT_BYTES {
    record_wire_shared_skipped();
    return;
  }
  let table = SHARED_SMALL.get_or_init(SharedSmallTable::new);
  let key_hash = shared_key_hash(key);
  let start = shared_set_start(key_hash);
  let Some(ways) = table.slots.get(start..start.saturating_add(SHARED_WAYS)) else {
    record_wire_shared_skipped();
    return;
  };
  let mut candidates: Vec<((u8, u64), usize)> = ways
    .iter()
    .enumerate()
    .filter_map(|(idx, slot)| {
      slot_victim_rank(slot, key_hash, entry.repo_id).map(|rank| (rank, idx))
    })
    .collect();
  candidates.sort_unstable_by_key(|(rank, _)| *rank);
  for (_, idx) in candidates {
    let Some(slot) = ways.get(idx) else {
      continue;
    };
    let Some(_guard) = try_claim_slot(slot) else {
      continue;
    };
    // Boehm 2012 §4: writer release fence between odd `seq` store and relaxed payload writes
    // synchronizes-with the reader's acquire fence before its second `seq` load.
    core::sync::atomic::fence(Ordering::Release);
    let (hi, lo) = split_repo_id(entry.repo_id);
    let order = table.write_clock.0.fetch_add(1, Ordering::Relaxed);
    slot.payload_len.store(0, Ordering::Relaxed);
    slot.key_hash.store(key_hash, Ordering::Relaxed);
    slot.repo_id_hi.store(hi, Ordering::Relaxed);
    slot.repo_id_lo.store(lo, Ordering::Relaxed);
    slot.epoch.store(entry.epoch, Ordering::Relaxed);
    slot
      .policy_version
      .store(entry.policy_version, Ordering::Relaxed);
    slot.write_order.store(order, Ordering::Relaxed);
    write_slot_bytes(slot, &encoded);
    if current_epoch(entry.repo_id) == entry.epoch {
      let len = u64::try_from(encoded.len()).unwrap_or(0);
      slot.payload_len.store(len, Ordering::Relaxed);
    }
    return;
  }
  record_wire_shared_skipped();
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

/// Typed failure reading a chunk from a pinned [`BulkLease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BulkLeaseError {
  /// The shard-local bulk cache was already mutably borrowed on this thread.
  CacheBusy,
  /// The leased slot id was absent from this shard's bulk cache.
  MissingSlot,
  /// The requested byte offset exceeded the leased payload length.
  OutOfBounds,
}

/// One pinned immutable bulk clone payload on the owner shard.
struct BulkSlot {
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  /// Accounted heap capacity (`body.capacity()`).
  charged: usize,
  /// Bytes charged against this shard's live `ShardBudget` (`0` off-shard in unit tests).
  shard_charged: u64,
  last_used: u64,
  readers: u64,
  retired: bool,
}

/// Bounded owner-shard cache of immutable bulk clone payloads pinned by [`BulkLease`] handles,
/// tracking both cached slots and in-flight [`BulkRecorder`] buffers against the shard budget and
/// enforcing at most one active recorder per [`BulkKey`].
#[derive(Default)]
struct ShardBulkCache {
  slots: BTreeMap<u64, BulkSlot>,
  live_index: BTreeMap<BulkKey, u64>,
  active_recorders: BTreeSet<BulkKey>,
  used_bytes: usize,
  recording_bytes: usize,
  shard_charged_bytes: u64,
  pending_shard_release: u64,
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

  /// Total bytes held by cached slots plus in-flight recorders.
  fn total_used(&self) -> usize {
    self.used_bytes.saturating_add(self.recording_bytes)
  }

  /// Queues `bytes` previously charged to `ShardBudget` for release.
  fn queue_shard_release(&mut self, bytes: u64) {
    self.pending_shard_release = self.pending_shard_release.saturating_add(bytes);
  }

  /// Releases any queued `ShardBudget` bytes directly into `state.store.budget`.
  fn flush_shard_releases_in(&mut self, state: &mut ShardState) {
    let to_release = self.pending_shard_release;
    if to_release == 0 {
      return;
    }
    state
      .store
      .budget
      .release(slates_mem::budget::Reservation { bytes: to_release });
    self.pending_shard_release = 0;
    self.shard_charged_bytes = self.shard_charged_bytes.saturating_sub(to_release);
  }

  /// Releases any queued `ShardBudget` bytes when shard state is not already borrowed on this thread.
  fn flush_shard_releases(&mut self) {
    let to_release = self.pending_shard_release;
    if to_release == 0 {
      return;
    }
    if crate::state::with_state(|state| {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes: to_release });
    })
    .is_some()
    {
      self.pending_shard_release = 0;
      self.shard_charged_bytes = self.shard_charged_bytes.saturating_sub(to_release);
    }
  }

  /// Charges `delta` bytes against the live `ShardBudget` when running on a shard thread (netting
  /// against queued releases first); returns `Ok(charged_to_shard)` (`0` in off-shard unit tests).
  fn charge_shard(&mut self, delta: u64) -> Result<u64, ()> {
    if delta == 0 {
      return Ok(0);
    }
    self.flush_shard_releases();
    if delta <= self.pending_shard_release {
      self.pending_shard_release = self.pending_shard_release.saturating_sub(delta);
      return Ok(delta);
    }
    match crate::state::with_state(|state| state.store.grow(delta)) {
      Some(Ok(_)) => {
        self.shard_charged_bytes = self.shard_charged_bytes.saturating_add(delta);
        Ok(delta)
      }
      Some(Err(_)) => Err(()),
      None => Ok(0),
    }
  }

  /// Drops `slot_id` when it has zero active readers; otherwise marks it retired so the final
  /// [`BulkLease::drop`] frees it.
  fn retire_slot(&mut self, slot_id: u64) {
    let drop_now = self.slots.get_mut(&slot_id).is_some_and(|slot| {
      slot.retired = true;
      slot.readers == 0
    });
    if drop_now && let Some(slot) = self.slots.remove(&slot_id) {
      self.used_bytes = self.used_bytes.saturating_sub(slot.charged);
      self.queue_shard_release(slot.shard_charged);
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

  /// Evicts stale then unpinned LRU slots ONLY when `total_used + needed > cap`.
  fn make_room(&mut self, needed: usize, cap: usize) {
    if self.total_used().saturating_add(needed) <= cap {
      return;
    }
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
    while self.total_used().saturating_add(needed) > cap {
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
    self.flush_shard_releases();
  }

  /// Effective cap after applying any test override.
  fn effective_cap(&self, cap: usize) -> usize {
    #[cfg(test)]
    if let Some(override_cap) = self.cap_override {
      return override_cap;
    }
    cap
  }

  /// Reserves `delta` additional bytes for an active [`BulkRecorder`] within `cap` and
  /// `ShardBudget`, evicting stale/unpinned slots if needed.
  fn reserve_recording(&mut self, delta: usize, cap: usize) -> Option<u64> {
    if delta == 0 {
      return Some(0);
    }
    let cap = self.effective_cap(cap);
    self.make_room(delta, cap);
    if self.total_used().saturating_add(delta) > cap {
      return None;
    }
    let delta_u64 = u64::try_from(delta).ok()?;
    let shard_charged = self.charge_shard(delta_u64).ok()?;
    self.recording_bytes = self.recording_bytes.saturating_add(delta);
    Some(shard_charged)
  }

  /// Releases `bytes` / `shard_bytes` previously reserved for an active [`BulkRecorder`].
  fn release_recording(&mut self, bytes: usize, shard_bytes: u64) {
    self.recording_bytes = self.recording_bytes.saturating_sub(bytes);
    self.queue_shard_release(shard_bytes);
    self.flush_shard_releases();
  }

  /// Inserts a pre-charged bulk slot without double-charging `ShardBudget`.
  fn store_charged_slot(
    &mut self,
    key: BulkKey,
    (epoch, policy_version, media_type): (u64, u64, &'static [u8]),
    body: Vec<u8>,
    (charged, shard_charged): (usize, u64),
  ) {
    if let Some(old_slot) = self.live_index.remove(&key) {
      self.retire_slot(old_slot);
    }
    self.next_slot = self.next_slot.saturating_add(1);
    let slot_id = self.next_slot;
    let last_used = self.next_tick();
    self.used_bytes = self.used_bytes.saturating_add(charged);
    self.live_index.insert(key.clone(), slot_id);
    self.slots.insert(
      slot_id,
      BulkSlot {
        key,
        epoch,
        policy_version,
        media_type,
        body,
        charged,
        shard_charged,
        last_used,
        readers: 0,
        retired: false,
      },
    );
    self.flush_shard_releases();
  }

  /// Inserts a completed bulk payload if still fresh, within `cap`, and admitted by `ShardBudget`.
  fn insert(
    &mut self,
    key: BulkKey,
    epoch: u64,
    policy_version: u64,
    media_type: &'static [u8],
    mut body: Vec<u8>,
    cap: usize,
  ) -> bool {
    let cap = self.effective_cap(cap);
    body.shrink_to_fit();
    let charged = body.capacity();
    if charged > cap || current_epoch(key.repo_id) != epoch {
      return false;
    }
    if let Some(old_slot) = self.live_index.remove(&key) {
      self.retire_slot(old_slot);
    }
    self.make_room(charged, cap);
    if self.total_used().saturating_add(charged) > cap {
      return false;
    }
    let Ok(delta_u64) = u64::try_from(charged) else {
      return false;
    };
    let Ok(shard_charged) = self.charge_shard(delta_u64) else {
      return false;
    };
    self.store_charged_slot(
      key,
      (epoch, policy_version, media_type),
      body,
      (charged, shard_charged),
    );
    true
  }

  /// Commits a completed [`BulkRecorder`], transferring its already-charged capacity seamlessly to
  /// a cached [`BulkSlot`] and releasing excess tail capacity back to `ShardBudget`.
  fn commit_recorder(
    &mut self,
    key: BulkKey,
    (epoch, policy_version, media_type, limit): (u64, u64, &'static [u8], usize),
    mut body: Vec<u8>,
    (charged, shard_charged): (usize, u64),
  ) -> bool {
    self.active_recorders.remove(&key);
    self.recording_bytes = self.recording_bytes.saturating_sub(charged);
    if key.kind == BulkKind::StreamOut && body == b"1\n" {
      self.queue_shard_release(shard_charged);
      self.flush_shard_releases();
      return false;
    }
    let cap = self.effective_cap(limit);
    body.shrink_to_fit();
    let final_cap = body.capacity();
    let final_shard = if shard_charged > 0 {
      let want = u64::try_from(final_cap).unwrap_or(shard_charged);
      let excess = shard_charged.saturating_sub(want);
      self.queue_shard_release(excess);
      shard_charged.saturating_sub(excess)
    } else {
      0
    };
    if final_cap > cap || current_epoch(key.repo_id) != epoch {
      self.queue_shard_release(final_shard);
      self.flush_shard_releases();
      record_bulk_refused();
      return false;
    }
    if let Some(old_slot) = self.live_index.remove(&key) {
      self.retire_slot(old_slot);
    }
    self.make_room(final_cap, cap);
    if self.total_used().saturating_add(final_cap) > cap {
      self.queue_shard_release(final_shard);
      self.flush_shard_releases();
      record_bulk_refused();
      return false;
    }
    self.store_charged_slot(
      key,
      (epoch, policy_version, media_type),
      body,
      (final_cap, final_shard),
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
    self.flush_shard_releases();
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
      self.flush_shard_releases();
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
      self.used_bytes = self.used_bytes.saturating_sub(slot.charged);
      self.queue_shard_release(slot.shard_charged);
    }
    self.flush_shard_releases();
  }
}

/// `!Send` owner-shard bulk payload recorder enforcing single-recorder-per-key deduplication,
/// live `ShardBudget` capacity accounting, and automatic rollback on drop.
pub(crate) struct BulkRecorder {
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  limit: usize,
  charged: usize,
  shard_charged: u64,
  active: bool,
  _not_send: PhantomData<*const ()>,
}

impl BulkRecorder {
  /// Grows `self.body` to at least `target` while charging exact `Vec::capacity()` deltas against
  /// [`ShardBulkCache`] and live `ShardBudget`.
  fn try_grow_to(&mut self, target: usize) -> bool {
    let delta = target.saturating_sub(self.charged);
    let reserved = HG_BULK_CACHE.with(|cell| {
      cell
        .try_borrow_mut()
        .ok()?
        .reserve_recording(delta, self.limit)
    });
    let Some(shard_delta) = reserved else {
      return false;
    };
    if self
      .body
      .try_reserve_exact(target.saturating_sub(self.body.len()))
      .is_err()
    {
      HG_BULK_CACHE.with(|cell| {
        if let Ok(mut cache) = cell.try_borrow_mut() {
          cache.release_recording(delta, shard_delta);
        }
      });
      return false;
    }
    self.charged = self.charged.saturating_add(delta);
    self.shard_charged = self.shard_charged.saturating_add(shard_delta);
    let actual = self.body.capacity();
    if actual > self.charged {
      let extra = actual.saturating_sub(self.charged);
      let extra_res = HG_BULK_CACHE.with(|cell| {
        cell
          .try_borrow_mut()
          .ok()?
          .reserve_recording(extra, self.limit)
      });
      let Some(extra_shard) = extra_res else {
        return false;
      };
      self.charged = actual;
      self.shard_charged = self.shard_charged.saturating_add(extra_shard);
    }
    true
  }

  /// Appends `slice` while staying within `self.limit` and the shard's live budget; returns
  /// `false` (and counts [`HG_BULK_CACHE_REFUSED`]) if refused or if the repository epoch moved.
  pub(crate) fn extend(&mut self, slice: &[u8]) -> bool {
    if slice.is_empty() {
      return true;
    }
    if current_epoch(self.key.repo_id) != self.epoch {
      record_bulk_refused();
      return false;
    }
    let Some(needed) = self.body.len().checked_add(slice.len()) else {
      record_bulk_refused();
      return false;
    };
    if needed > self.limit {
      record_bulk_refused();
      return false;
    }
    if needed > self.body.capacity() {
      let target = self
        .body
        .capacity()
        .saturating_mul(BULK_GROWTH_FACTOR)
        .max(needed)
        .min(self.limit);
      let grown = self.try_grow_to(target) || (target > needed && self.try_grow_to(needed));
      if !grown {
        record_bulk_refused();
        return false;
      }
    }
    self.body.extend_from_slice(slice);
    true
  }

  /// Commits the recorded bulk payload into [`HG_BULK_CACHE`] (releasing its active-recorder slot
  /// and reconciling its budget charge); returns whether the payload was cached.
  pub(crate) fn finish(mut self) -> bool {
    self.active = false;
    let key = self.key.clone();
    let meta = (self.epoch, self.policy_version, self.media_type, self.limit);
    let body = core::mem::take(&mut self.body);
    let charges = (self.charged, self.shard_charged);
    self.charged = 0;
    self.shard_charged = 0;
    HG_BULK_CACHE.with(|cell| {
      cell
        .try_borrow_mut()
        .ok()
        .is_some_and(|mut c| c.commit_recorder(key, meta, body, charges))
    })
  }
}

impl Drop for BulkRecorder {
  fn drop(&mut self) {
    if !self.active {
      return;
    }
    self.active = false;
    let charged = self.charged;
    let shard_charged = self.shard_charged;
    self.charged = 0;
    self.shard_charged = 0;
    HG_BULK_CACHE.with(|cell| {
      if let Ok(mut cache) = cell.try_borrow_mut() {
        cache.active_recorders.remove(&self.key);
        cache.release_recording(charged, shard_charged);
      }
    });
  }
}

/// `!Send` RAII lease keeping an owner-shard bulk cache slot alive while streaming chunks to a
/// client (zero full-payload copies, zero `Arc`, zero locks, compile-time shard affinity).
pub(crate) struct BulkLease {
  slot_id: u64,
  media_type: &'static [u8],
  total_len: usize,
  _not_send: PhantomData<*const ()>,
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

  /// Appends up to `max_bytes` starting at `offset` into `out`, returning the new offset or a
  /// typed [`BulkLeaseError`] so a missing slot or busy borrow never looks like clean EOF.
  pub(crate) fn copy_chunk(
    &self,
    offset: usize,
    max_bytes: usize,
    out: &mut Vec<u8>,
  ) -> Result<usize, BulkLeaseError> {
    HG_BULK_CACHE.with(|cell| {
      let Ok(cache) = cell.try_borrow() else {
        return Err(BulkLeaseError::CacheBusy);
      };
      let Some(slot) = cache.slots.get(&self.slot_id) else {
        return Err(BulkLeaseError::MissingSlot);
      };
      if offset > slot.body.len() {
        return Err(BulkLeaseError::OutOfBounds);
      }
      let end = offset.saturating_add(max_bytes).min(slot.body.len());
      let Some(slice) = slot.body.get(offset..end) else {
        return Err(BulkLeaseError::OutOfBounds);
      };
      out.extend_from_slice(slice);
      Ok(end)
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
  /// Per-shard bounded O(1) LRU cache of small pre-rendered Hg wire responses.
  static HG_SMALL_CACHE: RefCell<ShardSmallCache> = RefCell::new(ShardSmallCache::default());
  /// Owner-shard bounded cache of immutable bulk clone payloads (`stream_out`, `stream2`, `bundle2`).
  static HG_BULK_CACHE: RefCell<ShardBulkCache> = RefCell::new(ShardBulkCache::default());
}

/// Looks up `key` in this shard's small wire cache, falling through to the lock-free shared
/// Read-Anywhere seqlock table ([`SHARED_SMALL`]), validating `REPO_EPOCHS` on every hit.
pub(crate) fn lookup_small(
  key: &WireKey,
) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let local = HG_SMALL_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    if cache.index.is_empty() {
      return None;
    }
    cache.get(key)
  });
  local.or_else(|| lookup_shared_small(key))
}

/// Inserts `(key, entry)` into this shard's small wire cache and, when newly published for this
/// epoch and within `max_shared_bytes`, publishes one copy into [`SHARED_SMALL`] synchronously so
/// future reads on ANY shard hit lock-free with zero `Control::Spawn` fan-out.
pub(crate) fn publish_small(
  key: WireKey,
  entry: SmallEntry,
  cap_bytes: usize,
  max_shared_bytes: usize,
) {
  let shared_eligible = entry.bytes <= max_shared_bytes;
  let shared_payload = shared_eligible.then(|| (key.clone(), entry.clone()));
  let newly_stored = HG_SMALL_CACHE.with(|cell| {
    cell
      .try_borrow_mut()
      .ok()
      .is_some_and(|mut c| c.insert(key, entry, cap_bytes))
  });
  if !newly_stored {
    return;
  }
  if let Some((shared_key, shared_entry)) = shared_payload {
    publish_shared_small(&shared_key, &shared_entry);
  }
}

/// Starts a budgeted [`BulkRecorder`] for `key` on this owner shard when no other concurrent
/// stream is already recording `key` and `cap_bytes > 0`.
pub(crate) fn begin_bulk_recorder(
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  cap_bytes: usize,
) -> Option<BulkRecorder> {
  if cap_bytes == 0 || current_epoch(key.repo_id) != epoch {
    return None;
  }
  let claimed = HG_BULK_CACHE.with(|cell| {
    let Ok(mut cache) = cell.try_borrow_mut() else {
      return None;
    };
    cache.flush_shard_releases();
    if cache.active_recorders.contains(&key) {
      return Some(false);
    }
    cache.active_recorders.insert(key.clone());
    Some(true)
  })?;
  if !claimed {
    record_bulk_dedup_skipped();
    return None;
  }
  Some(BulkRecorder {
    key,
    epoch,
    policy_version,
    media_type,
    body: Vec::new(),
    limit: cap_bytes,
    charged: 0,
    shard_charged: 0,
    active: true,
    _not_send: PhantomData,
  })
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
      _not_send: PhantomData,
    })
  })
}

/// Inserts a completed bulk clone payload into this owner shard's bounded cache, counting refusals
/// under [`HG_BULK_CACHE_REFUSED`].
#[cfg(test)]
pub(crate) fn insert_bulk(
  key: BulkKey,
  epoch: u64,
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  cap_bytes: usize,
) -> bool {
  let ok = HG_BULK_CACHE.with(|cell| {
    cell
      .try_borrow_mut()
      .ok()
      .is_some_and(|mut c| c.insert(key, epoch, policy_version, media_type, body, cap_bytes))
  });
  if !ok {
    record_bulk_refused();
  }
  ok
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
pub(crate) fn bulk_recording_bytes_for_test() -> usize {
  HG_BULK_CACHE.with(|cell| cell.borrow().recording_bytes)
}

#[cfg(test)]
pub(crate) fn clear_local_for_test() {
  HG_SMALL_CACHE.with(|cell| {
    let mut c = cell.borrow_mut();
    c.nodes.clear();
    c.free.clear();
    c.index.clear();
    c.by_repo.clear();
    c.head = None;
    c.tail = None;
    c.used_bytes = 0;
  });
  HG_BULK_CACHE.with(|cell| {
    let mut c = cell.borrow_mut();
    c.slots.clear();
    c.live_index.clear();
    c.active_recorders.clear();
    c.used_bytes = 0;
    c.recording_bytes = 0;
    c.pending_shard_release = 0;
    c.shard_charged_bytes = 0;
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
    invalidate_repo(repo_id);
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
      off = lease_a
        .copy_chunk(off, 64, &mut streamed)
        .expect("leased bulk chunk copy succeeds");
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
    let refused_before = super::hg_bulk_cache_refused();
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
        super::hg_bulk_cache_refused() > refused_before,
        bulk_used_bytes_for_test() <= bulk_cap,
      ),
      (true, true, true, true, true, false, true, true)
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

  /// A-953 (readmission owner-shard-only yield race): do warm an off-owner shard's Read-Anywhere
  /// cache for a Mercurial repository owned by partition 1, then install a re-admission placement
  /// (`host_epoch + 1`) on the OWNER shard ONLY (mirroring asynchronous per-shard placement
  /// delivery while off-owner shard 0 still carries the old `host_epoch`). Expect off-owner cache
  /// lookup to return `None` immediately so requests reach the owner's `307` (`elsewhere()`).
  #[test]
  fn owner_shard_yield_without_off_owner_install_immediately_invalidates_off_owner_cache() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"yield-race\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let expected_body = format!("{}\n", crate::verbs::hex_of(&made[0].node)).into_bytes();

    let warm = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!((warm.0, warm.2), (200, expected_body.clone()));
    let repo_id = wait_off_owner_warm(&daemon, &name);
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      Some(expected_body)
    );

    let yielded = crate::daemon::observe_at(&daemon, REPO_PARTITION, move |state| {
      let mut next = state.fleet.configuration().clone();
      next.host_epoch = slates_db::register::HostEpoch(next.host_epoch.0.saturating_add(1));
      let members = state.fleet.members().to_vec();
      crate::readmission::install_placement(state, next, &members);
      state.yielded_repositories.contains(&repo_id)
    });
    assert!(
      yielded,
      "owner shard must hold the repository yielded after its placement install"
    );

    let after = probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN);
    daemon.stop();
    assert_eq!(
      after, None,
      "off-owner shard must not serve a cached reply after owner-shard yield"
    );
  }

  fn insert_numbered_small(
    cache: &mut super::ShardSmallCache,
    repo: RepositoryId,
    record: &RepositoryRecord,
    namespace: u64,
    serial: u64,
  ) {
    let key = WireKey {
      namespace,
      repo_name: record.name.clone(),
      cmd: WireCmd::Listkeys,
      args: serial.to_le_bytes().to_vec(),
    };
    let entry = SmallEntry::new(
      &key,
      repo,
      current_epoch(repo),
      record.clone(),
      slates_hg::http::MEDIA_TYPE_V1,
      b"1\n".to_vec(),
    );
    let _ = cache.insert(key, entry, usize::MAX);
  }

  fn build_heavy_policy_record(repo: RepositoryId) -> RepositoryRecord {
    let mut record = test_record(repo, "heavy/policy");
    for n in 0..64u32 {
      record.policy.rules.push(slates_db::catalog::PolicyRule {
        names: slates_db::catalog::PolicyNames::Branches,
        pattern: format!("release/branch-{n:04}-{}", "x".repeat(64)),
        right: slates_db::catalog::PolicyRight::Read,
        effect: slates_db::catalog::PolicyEffect::Allow,
        who: slates_db::catalog::PolicyWho::Anyone,
      });
      record.policy.signers.push(vec![0xaa; 128]);
    }
    record
  }

  /// A-953 (O(1) small-cache insert/eviction and real `RepositoryRecord` memory accounting): do
  /// fill `ShardSmallCache` past 20,000 distinct entries and measure 200-insert batches at 1k, 5k,
  /// and 20k held entries, plus verify `evict_repo` removes only the target repo and that a
  /// `RepositoryRecord` carrying large `rules`/`hooks`/`signers` is charged its real heap bytes.
  #[test]
  fn small_cache_o1_insert_eviction_and_exact_repository_record_accounting() {
    let repo_a = RepositoryId { bytes: [0x61; 16] };
    let repo_b = RepositoryId { bytes: [0x62; 16] };
    let record_a = test_record(repo_a, "scale/a");
    let record_b = test_record(repo_b, "scale/b");

    let mut cache = super::ShardSmallCache::default();
    let mut inserted = 0u64;
    let mut per_insert_ns = Vec::new();
    for held in [1_000u64, 5_000, 20_000] {
      while inserted < held {
        insert_numbered_small(&mut cache, repo_a, &record_a, 1, inserted);
        inserted += 1;
      }
      let start = std::time::Instant::now();
      for probe in 0..200u64 {
        insert_numbered_small(&mut cache, repo_a, &record_a, 2, inserted + probe);
      }
      inserted += 200;
      per_insert_ns.push((cache.index.len(), start.elapsed().as_nanos() / 200));
    }
    let first_ns = per_insert_ns.first().map_or(1, |t| t.1.max(1));
    let last_ns = per_insert_ns.last().map_or(0, |t| t.1);
    let key_b = WireKey {
      namespace: 3,
      repo_name: "scale/b".into(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    let entry_b = SmallEntry::new(
      &key_b,
      repo_b,
      current_epoch(repo_b),
      record_b,
      slates_hg::http::MEDIA_TYPE_V1,
      b"head\n".to_vec(),
    );
    let expected_b_bytes = entry_b.bytes;
    let inserted_b = cache.insert(key_b.clone(), entry_b, usize::MAX);
    cache.evict_repo(repo_a);

    let heavy_key = WireKey {
      namespace: 4,
      repo_name: "heavy/policy".into(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    let heavy_entry = SmallEntry::new(
      &heavy_key,
      repo_b,
      current_epoch(repo_b),
      build_heavy_policy_record(repo_b),
      slates_hg::http::MEDIA_TYPE_V1,
      b"h\n".to_vec(),
    );
    let heavy_bytes = heavy_entry.bytes;
    let tight_cap = heavy_bytes.saturating_sub(1);
    let heavy_accepted = cache.insert(heavy_key, heavy_entry, tight_cap);

    assert_eq!(
      (
        inserted >= 20_000,
        last_ns < first_ns.saturating_mul(10),
        inserted_b,
        cache.index.len(),
        cache.used_bytes,
        cache.get(&key_b).is_some(),
        heavy_bytes > 12_000,
        heavy_accepted,
      ),
      (true, true, true, 1, expected_b_bytes, true, true, false),
      "o1 timings={per_insert_ns:?}, heavy_bytes={heavy_bytes}"
    );
  }

  /// A-953 (`BulkLease` `!Send` + explicit typed error on missing slot / busy borrow): do lease a
  /// cached bulk slot, force a busy mutable borrow (`CacheBusy`), clear the local bulk cache to
  /// drop the slot (`MissingSlot`), and verify out-of-bounds offsets (`OutOfBounds`). Expect typed
  /// `Err(BulkLeaseError::*)` rather than silent `Ok(total_len)` EOF.
  #[test]
  fn bulk_lease_missing_slot_and_busy_borrow_return_typed_errors() {
    // Compile-time `!Send` check on `BulkLease` and `BulkRecorder`: if either type ever became
    // `Send`, both `AmbiguousIfSend<()>` and `AmbiguousIfSend<IfSend>` would match and fail to
    // compile (the `static_assertions::assert_not_impl_any!` pattern).
    trait AmbiguousIfSend<A> {
      fn check_not_send() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    struct IfSend;
    impl<T: Send + ?Sized> AmbiguousIfSend<IfSend> for T {}
    <super::BulkLease as AmbiguousIfSend<_>>::check_not_send();
    <super::BulkRecorder as AmbiguousIfSend<_>>::check_not_send();

    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x88; 16] };
    let epoch = current_epoch(repo_id);
    let key = BulkKey {
      namespace: 0x1ea5_e001,
      repo_id,
      kind: BulkKind::StreamOut,
      variant: b"err-check".to_vec(),
    };
    let payload = b"0123456789abcdef".to_vec();
    assert!(insert_bulk(
      key.clone(),
      epoch,
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      payload.clone(),
      4096,
    ));
    let lease = lease_bulk(&key, epoch, 1).expect("lease succeeds");
    let mut out = Vec::new();
    assert_eq!(lease.copy_chunk(0, 8, &mut out), Ok(8));
    assert_eq!(out, b"01234567");
    assert_eq!(
      lease.copy_chunk(payload.len().saturating_add(1), 8, &mut out),
      Err(super::BulkLeaseError::OutOfBounds)
    );
    super::HG_BULK_CACHE.with(|cell| {
      let _busy = cell.borrow_mut();
      assert_eq!(
        lease.copy_chunk(8, 8, &mut out),
        Err(super::BulkLeaseError::CacheBusy)
      );
    });
    clear_local_for_test();
    assert_eq!(
      lease.copy_chunk(8, 8, &mut out),
      Err(super::BulkLeaseError::MissingSlot)
    );
    drop(lease);
    clear_local_for_test();
  }

  /// A-953 (single active `BulkRecorder` per key, live budget accounting, rollback on drop, and
  /// counted refusals): do start one recorder for a key, attempt a concurrent second recorder for
  /// the same key, grow the recorder past cap to verify refusal counting and automatic rollback on
  /// drop, then complete a fresh recorder and verify `lease_bulk` serves the exact payload.
  #[test]
  fn bulk_recorder_dedups_concurrent_cold_clones_and_enforces_cap() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x99; 16] };
    let epoch = current_epoch(repo_id);
    let key = BulkKey {
      namespace: 0xde00_b001,
      repo_id,
      kind: BulkKind::FullBundle2,
      variant: b"clone".to_vec(),
    };
    let cap = 256;
    set_bulk_cap_for_test(Some(cap));
    let dedup_before = super::hg_bulk_cache_dedup_skipped();
    let refused_before = super::hg_bulk_cache_refused();

    let mut rec1 =
      super::begin_bulk_recorder(key.clone(), epoch, 1, slates_hg::http::MEDIA_TYPE_V1, cap)
        .expect("first recorder claims key");
    let dup_none =
      super::begin_bulk_recorder(key.clone(), epoch, 1, slates_hg::http::MEDIA_TYPE_V1, cap)
        .is_none();
    let dedup_moved = super::hg_bulk_cache_dedup_skipped() > dedup_before;
    let first_ok = rec1.extend(&[b'A'; 128]);
    let rec_bytes_mid = super::bulk_recording_bytes_for_test();
    let overflow_ok = rec1.extend(&[b'B'; 200]);
    let refused_moved = super::hg_bulk_cache_refused() > refused_before;
    drop(rec1);
    let rec_bytes_after_drop = super::bulk_recording_bytes_for_test();

    let mut rec2 =
      super::begin_bulk_recorder(key.clone(), epoch, 1, slates_hg::http::MEDIA_TYPE_V1, cap)
        .expect("key unlocked after previous recorder dropped");
    let committed = rec2.extend(b"hello-") && rec2.extend(b"recorded-bundle2") && rec2.finish();
    let rec_bytes_after_commit = super::bulk_recording_bytes_for_test();
    let lease = lease_bulk(&key, epoch, 1).expect("committed recorder payload is leaseable");
    let mut got = Vec::new();
    let end = lease
      .copy_chunk(0, lease.total_len(), &mut got)
      .expect("copy committed bulk payload");
    drop(lease);
    set_bulk_cap_for_test(None);
    clear_local_for_test();

    assert_eq!(
      (
        dup_none,
        dedup_moved,
        first_ok,
        rec_bytes_mid >= 128 && rec_bytes_mid <= cap,
        overflow_ok,
        refused_moved,
        rec_bytes_after_drop,
        committed,
        rec_bytes_after_commit,
        end,
        got,
      ),
      (
        true,
        true,
        true,
        true,
        false,
        true,
        0,
        true,
        0,
        22,
        b"hello-recorded-bundle2".to_vec(),
      )
    );
  }

  /// A-953 (high-cardinality discovery exclusion): do issue `?cmd=known` and node-bearing
  /// `?cmd=batch` requests against a real two-shard daemon alongside low-cardinality `heads` and
  /// `batch(heads;listkeys bookmarks)`. Expect `known` and node-bearing `batch` to answer `200`
  /// accurately while NEVER moving `hg_wire_cache_hits` or `hg_wire_cache_misses`, whereas
  /// low-cardinality commands hit the Read-Anywhere cache cleanly.
  #[test]
  fn known_and_node_bearing_batch_bypass_small_cache() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"known-bypass\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let tip_hex = crate::verbs::hex_of(&made[0].node);

    let before_hits = daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS);
    let before_misses = daemon_counter_sum(&daemon, super::HG_WIRE_CACHE_MISSES);
    let known_q = format!("/{name}?cmd=known&nodes={tip_hex}");
    let known_reply = hg_get(port, &known_q, Some(OWNER_TOKEN), &[]);
    assert_eq!((known_reply.0, known_reply.2), (200, b"1".to_vec()));
    let batch_known_q = format!("/{name}?cmd=batch&cmds=known+nodes%3D{tip_hex}");
    let batch_known = hg_get(port, &batch_known_q, Some(OWNER_TOKEN), &[]);
    assert_eq!((batch_known.0, batch_known.2), (200, b"1".to_vec()));
    let batch_between_q = format!("/{name}?cmd=batch&cmds=between+pairs%3D{tip_hex}-{ZERO_HEX}");
    let batch_between = hg_get(port, &batch_between_q, Some(OWNER_TOKEN), &[]);
    assert_eq!(batch_between.0, 200);
    assert_eq!(
      (
        daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS),
        daemon_counter_sum(&daemon, super::HG_WIRE_CACHE_MISSES),
      ),
      (before_hits, before_misses),
      "high-cardinality known/between/node-batch must never touch the small wire cache"
    );

    // Low-cardinality batch (`heads` + `listkeys namespace=bookmarks`) IS cached and hits.
    let low_batch_q = format!("/{name}?cmd=batch&cmds=heads+%3Blistkeys+namespace%3Dbookmarks");
    let b1 = hg_get(port, &low_batch_q, Some(OWNER_TOKEN), &[]);
    let b2 = hg_get(port, &low_batch_q, Some(OWNER_TOKEN), &[]);
    assert_twice_identical("low-cardinality batch", b1, b2);
    assert!(daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS) > before_hits);
    daemon.stop();
  }

  /// A-953 (`epoch_slot` mixes all 16 bytes of `RepositoryId`): do mint 64 distinct
  /// `RepositoryId`s sharing the exact same creator-host high 8 bytes (`bytes[0..8]`) with
  /// sequential partition/counter low 8 bytes, plus 64 periodic repeated-byte ids `[b; 16]`.
  /// Expect both families to spread across many distinct `REPO_EPOCHS` cache lines.
  #[test]
  fn same_host_repository_ids_spread_across_epoch_slots() {
    let mut same_host_slots = std::collections::BTreeSet::new();
    for counter in 0..64u64 {
      let mut bytes = [0u8; 16];
      bytes[..8].copy_from_slice(&0x1234_5678_9abc_def0_u64.to_be_bytes());
      bytes[8..].copy_from_slice(&counter.to_be_bytes());
      same_host_slots.insert(super::epoch_slot(RepositoryId { bytes }));
    }
    assert!(
      same_host_slots.len() >= 48,
      "64 same-host repos should spread across >= 48 epoch slots, got {}",
      same_host_slots.len()
    );
    let mut repeated_slots = std::collections::BTreeSet::new();
    for byte in 0..64u8 {
      repeated_slots.insert(super::epoch_slot(RepositoryId { bytes: [byte; 16] }));
    }
    assert!(
      repeated_slots.len() >= 48,
      "64 repeated-byte repo ids should spread across >= 48 epoch slots, got {}",
      repeated_slots.len()
    );
  }
}
