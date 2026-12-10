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
//! lazily sized 4-way set-associative lock-free seqlock table ([`SHARED_SMALL`], set count derived
//! from host CPUs and effective RAM via `slates-machine`, indexed by Lemire multiply-high) using
//! the Boehm 2012 fence-to-fence protocol (`AtomicU64` payload words). Owner local hits and
//! refreshes check `has_shared_small` (header-only, zero allocation) and republish if set pressure
//! evicted the shared copy. Accepting shards read lock-free with zero shared cache-line writes,
//! validate [`REPO_EPOCHS`] (full SplitMix64 + Lemire multiply-high over all 16 `RepositoryId`
//! bytes) in ~2 ns via one cache-line-padded `AtomicU64::load(Ordering::Acquire)`, and STILL
//! enforce full live `vcs_policy::reaches` ACL checks on the cached [`RepositoryRecord`] after
//! live credential authentication before answering directly without `Answer::Move`.
//!
//! **Bulk payloads (`stream_out`, `stream2`, full-clone `bundle2`).** Stored once on the
//! repository's owner shard (never duplicated across shards so RSS stays bounded), charged against
//! both the shard's derived bulk cap (`min(reserve_per_shard, admittable + held)`) and live
//! `ShardBudget` (`Store::grow` / `budget.release`) for BOTH cached slots and in-flight
//! [`BulkRecorder`] buffers, with at most ONE active [`BulkRecorder`] per epoch-qualified
//! [`BulkKey`] so concurrent cold clones at the same epoch never duplicate buffering while a
//! stale pre-push recorder never blocks recording of the first clone after a push. In-flight
//! readers pin slots via `!Send` RAII [`BulkLease`] handles returning explicit [`BulkLeaseError`]
//! on missing slot or busy borrow.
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
/// Counter: `GET ?cmd=capabilities` cache hits served from the policy-only epoch after a revlog
/// push advanced `REPO_EPOCHS` (non-vacuity, Wave-13 Card 7).
/// Format: a counter name in the status report.
pub(crate) const HG_CAPABILITIES_POST_PUSH_HITS: &str = "vcs_http.hg_capabilities_post_push_hits";
/// Counter: warm Hg bulk clone bytes streamed directly from slab slices via
/// `BulkLease::with_chunk_slice` without copying into `Parts::reply` (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_DIRECT_STREAM_BYTES: &str = "vcs_http.hg_bulk_direct_stream_bytes";
/// Counter: owned reply `Vec<u8>` slabs moved zero-copy into `BulkRecorder::push_slab`
/// without copying into intermediate fixed-cap buffers (non-vacuity, W13.2-B).
/// Format: a counter name in the status report.
pub(crate) const HG_BULK_ZERO_COPY_SLABS: &str = "vcs_http.hg_bulk_zero_copy_slabs";

/// Derived: one cache-line-padded generation slot per supported runtime shard partition
/// (`slates_rt::registry::MAX_SHARDS`, 1024 × 128 B = 128 KiB static BSS fitting inside one L2
/// slice); mixing all 16 bytes of `RepositoryId` (host + partition + counter) isolates unrelated
/// repositories onto independent 128-byte cache lines while rare collisions only force a safe miss.
const EPOCH_SLOTS: usize = slates_rt::registry::MAX_SHARDS;

/// Format: SplitMix64 `mix64` first shift (Steele, Lea, Flood, OOPSLA 2014 [A]).
const SPLITMIX_SHIFT_1: u32 = 30;
/// Format: SplitMix64 `mix64` first mixing multiplier (Steele, Lea, Flood, OOPSLA 2014 [A]).
const SPLITMIX_MULT_1: u64 = 0xbf58_476d_1ce4_e5b9;
/// Format: SplitMix64 `mix64` second shift (Steele, Lea, Flood, OOPSLA 2014 [A]).
const SPLITMIX_SHIFT_2: u32 = 27;
/// Format: SplitMix64 `mix64` second mixing multiplier (Steele, Lea, Flood, OOPSLA 2014 [A]).
const SPLITMIX_MULT_2: u64 = 0x94d0_49bb_1331_11eb;
/// Format: SplitMix64 `mix64` final avalanche shift (Steele, Lea, Flood, OOPSLA 2014 [A]).
const SPLITMIX_SHIFT_3: u32 = 31;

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
/// Derived: per-entry cached principal read-verdict slots matching one core's `SHARED_WAYS²`
/// shared-set fan-out (`16` distinct principals per cached entry), bounding memory while avoiding
/// repeated `vcs_policy::reaches` compilation on warm keep-alive hits.
const SMALL_POLICY_VERDICT_CAP: usize = SHARED_WAYS * SHARED_WAYS;
/// Format: even seqlock increment between successive published snapshots (`0` = empty, odd = write
/// in progress, even `>= 2` = readable).
const SEQLOCK_STEP: u64 = 2;
/// Shape: each local [`ShardSmallCache`] entry keeps its [`WireKey`] in both its lookup map and its
/// arena node (for O(1) tail eviction without reverse-scanning the map).
const SMALL_KEY_COPIES: usize = 2;
/// Derived: geometric buffer doubling factor (CLRS amortized O(N) growth, matching A-948
/// `git::upload::reserve_request_bytes`).
pub(crate) const BULK_GROWTH_FACTOR: usize = 2;

/// Shape: shared-slot epoch discriminant — entry validated against revlog/data [`REPO_EPOCHS`].
const EPOCH_KIND_DATA: u64 = 0;
/// Shape: shared-slot epoch discriminant — entry (`capabilities`) validated against policy-only
/// [`POLICY_EPOCHS`] so revlog pushes never wipe `capabilities`.
const EPOCH_KIND_POLICY: u64 = 1;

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
  capabilities_post_push_hits: AtomicU64,
  bulk_direct_stream_bytes: AtomicU64,
  bulk_zero_copy_slabs: AtomicU64,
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
      capabilities_post_push_hits: AtomicU64::new(0),
      bulk_direct_stream_bytes: AtomicU64::new(0),
      bulk_zero_copy_slabs: AtomicU64::new(0),
    }
  }
}

/// Process-lifetime lock-free revlog/data generation table (never 0; starts at 1).
static REPO_EPOCHS: [PaddedEpoch; EPOCH_SLOTS] =
  [const { PaddedEpoch(AtomicU64::new(1)) }; EPOCH_SLOTS];

/// Process-lifetime lock-free policy/existence generation table for `capabilities` (never 0;
/// starts at 1). Unchanged by normal revlog pushes so `hg pull`'s `GET ?cmd=capabilities` stays
/// 100% hot across all shards; bumped synchronously on any policy edit, secret-phase change,
/// destroy, takeover, yield, or host re-admission.
static POLICY_EPOCHS: [PaddedEpoch; EPOCH_SLOTS] =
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

/// Full SplitMix64 `mix64` avalanche finalizer (Steele, Lea, Flood, OOPSLA 2014 [A]): bijective
/// over `u64` so every input bit influences every output bit.
const fn splitmix64(mut z: u64) -> u64 {
  z = (z ^ (z >> SPLITMIX_SHIFT_1)).wrapping_mul(SPLITMIX_MULT_1);
  z = (z ^ (z >> SPLITMIX_SHIFT_2)).wrapping_mul(SPLITMIX_MULT_2);
  z ^ (z >> SPLITMIX_SHIFT_3)
}

/// Reduces a full-avalanche 64-bit hash `mixed` uniformly into `0..bound` without division
/// (Lemire 2019 multiply-high [A]).
fn lemire_reduce(mixed: u64, bound: usize) -> usize {
  let bound_u128 = u128::try_from(bound.max(1)).unwrap_or(1);
  let product = u128::from(mixed).wrapping_mul(bound_u128);
  usize::try_from(product >> u64::BITS).unwrap_or(0)
}

/// Maps `id` to its generation bucket in [`REPO_EPOCHS`], avalanching all 16 bytes (creator host,
/// partition, and counter) via full SplitMix64 + Lemire multiply-high so distinct repositories
/// minted on one host — including counters stepped by powers of 256 or varying top host bytes —
/// spread uniformly across independent 128-byte cache lines.
fn epoch_slot(id: RepositoryId) -> usize {
  let (hi, lo) = split_repo_id(id);
  let mixed = splitmix64(lo ^ splitmix64(hi));
  lemire_reduce(mixed, EPOCH_SLOTS)
}

/// Current monotonic revlog/data generation of repository `id` (`Acquire` load, ~2 ns, zero
/// cache-line writes).
pub(crate) fn current_epoch(id: RepositoryId) -> u64 {
  REPO_EPOCHS
    .get(epoch_slot(id))
    .map_or(1, |slot| slot.0.load(Ordering::Acquire))
}

/// Current monotonic policy/existence generation of repository `id` (`Acquire` load, ~2 ns, zero
/// cache-line writes), governing `WireCmd::Capabilities`.
pub(crate) fn current_policy_epoch(id: RepositoryId) -> u64 {
  POLICY_EPOCHS
    .get(epoch_slot(id))
    .map_or(1, |slot| slot.0.load(Ordering::Acquire))
}

/// Returns the active generation governing command `cmd` for repository `id`: policy-only for
/// `WireCmd::Capabilities`, revlog/data for all other commands.
fn epoch_for_cmd(cmd: WireCmd, id: RepositoryId) -> u64 {
  match cmd {
    WireCmd::Capabilities => current_policy_epoch(id),
    _ => current_epoch(id),
  }
}

/// Returns the shared-slot epoch discriminant for command `cmd`.
const fn epoch_kind_for_cmd(cmd: WireCmd) -> u64 {
  match cmd {
    WireCmd::Capabilities => EPOCH_KIND_POLICY,
    _ => EPOCH_KIND_DATA,
  }
}

/// Loads the live generation for `(repo_id, epoch_kind)`.
fn current_epoch_by_kind(repo_id: RepositoryId, epoch_kind: u64) -> u64 {
  if epoch_kind == EPOCH_KIND_POLICY {
    current_policy_epoch(repo_id)
  } else {
    current_epoch(repo_id)
  }
}

/// Format: capability token advertised in `GET ?cmd=capabilities` whenever the repository has zero
/// secret changesets (`slates_hg::serve::session::STREAMREQS`).
const CAP_STREAMREQS_TOKEN: &[u8] = b"streamreqs";

/// What a cache holds of a repository's `capabilities` reply, judged against its live policy. In the order their looks are
/// joined by: the greatest of several is what the places looked in hold together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CachedCapabilities {
  /// No copy is held.
  Absent,
  /// A copy is held, and every one is the reply a request would be answered now.
  Live,
  /// A copy held was made under another policy or while a secret changeset hid `streamreqs`, or could not be judged: a
  /// writer held its slot.
  Stale,
}

impl CachedCapabilities {
  /// Judges one copy of `body` made at `(epoch, policy_version)` against the live ones.
  fn of(body: &[u8], made_at: (u64, u64), live: (u64, u64)) -> Self {
    let has_streamreqs = body
      .windows(CAP_STREAMREQS_TOKEN.len())
      .any(|window| window == CAP_STREAMREQS_TOKEN);
    if made_at == live && has_streamreqs {
      Self::Live
    } else {
      Self::Stale
    }
  }
}

/// What [`SHARED_SMALL`] holds of `repo`'s `capabilities` reply, every way of its set judged. Every shard's copy but the
/// owner's names the shared slot it was decoded from and dies with it ([`shared_slot_seq_matches`]), so this one look
/// answers for all of them.
fn shared_capabilities(
  namespace: u64,
  repo: &RepositoryRecord,
  live: (u64, u64),
) -> CachedCapabilities {
  let Some(table) = SHARED_SMALL.get() else {
    return CachedCapabilities::Absent;
  };
  let key = WireKeyRef {
    namespace,
    repo_name: &repo.name,
    cmd: WireCmd::Capabilities,
    args: &[],
  };
  let key_hash = shared_key_hash(&key);
  let start = shared_set_start(key_hash, table.sets);
  let ways = table.slots.get(start..start.saturating_add(SHARED_WAYS));
  let judged = |(way, slot): (usize, &SharedSmallSlot)| {
    let read = || read_shared_slot(slot, start.saturating_add(way), &key, key_hash);
    match read_undisturbed(slot, read) {
      Some(None) => CachedCapabilities::Absent,
      Some(Some(hit)) if hit.repository.id == repo.id => {
        CachedCapabilities::of(&hit.body, (hit.epoch, hit.policy_version), live)
      }
      Some(Some(_)) | None => CachedCapabilities::Stale,
    }
  };
  ways.map_or(CachedCapabilities::Stale, |ways| {
    ways
      .iter()
      .enumerate()
      .map(judged)
      .max()
      .unwrap_or(CachedCapabilities::Absent)
  })
}

/// Whether repository `id` holds a secret changeset, which no served view shows.
pub(crate) fn has_secret_roots(state: &ShardState, id: RepositoryId) -> bool {
  state
    .db
    .partition()
    .repositories()
    .phase_roots(id)
    .any(|(phase, _)| {
      slates_hg::phases::Phase::from_number(i32::from(phase))
        == Some(slates_hg::phases::Phase::Secret)
    })
}

/// Checks whether repository `id` is live, unyielded, store-held and secret-free, and whether a
/// `capabilities` copy is cached and every one (the owner shard's and [`SHARED_SMALL`]'s) was made
/// under its live policy, so a revlog-only push can preserve `WireCmd::Capabilities` across all
/// shards with zero stale-policy or stale-streamreqs window. With no copy found there is none to
/// preserve, and the epoch moves on past any this shard could not see.
fn repo_preserves_capabilities_in(state: &ShardState, id: RepositoryId) -> bool {
  let repos = state.db.partition().repositories();
  let Some(repo) = repos.repository(id) else {
    return false;
  };
  if repo.tool != slates_db::catalog::VcsTool::Mercurial
    || state.yielded_repositories.contains(&id)
    || state.vcs_stores.mercurial_ref(id).is_none()
    || state.vcs_stores.importing(id)
    || state.vcs_stores.rebuilding(id)
  {
    return false;
  }
  if has_secret_roots(state, id) {
    return false;
  }
  let live = (current_policy_epoch(id), repo.policy.version);
  let own = HG_SMALL_CACHE.with(|cell| {
    cell
      .try_borrow()
      .map_or(CachedCapabilities::Stale, |cache| {
        cache.capabilities_held(id, live)
      })
  });
  own.max(shared_capabilities(daemon_namespace(state), repo, live)) == CachedCapabilities::Live
}

/// Invalidates revlog-dependent small wire entries and bulk entries for repository `id` across
/// every shard by bumping [`REPO_EPOCHS`] ONLY while keeping `WireCmd::Capabilities` warm on its
/// independent [`POLICY_EPOCHS`] generation.
fn invalidate_repo_data_in(state: &mut ShardState, id: RepositoryId) {
  if let Some(slot) = REPO_EPOCHS.get(epoch_slot(id)) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  HG_SMALL_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.evict_repo_data(id);
    }
  });
  HG_BULK_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.reconcile_owner(crate::state::current_owner());
      cache.retire_repo(id);
      cache.flush_shard_releases_in(state);
    }
  });
}

/// Invalidates ALL cached entries (including `WireCmd::Capabilities`) for repository `id` across
/// every shard by bumping both [`REPO_EPOCHS`] and [`POLICY_EPOCHS`].
pub(crate) fn invalidate_repo_policy(id: RepositoryId) {
  let slot_idx = epoch_slot(id);
  if let Some(slot) = REPO_EPOCHS.get(slot_idx) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  if let Some(slot) = POLICY_EPOCHS.get(slot_idx) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  HG_SMALL_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.evict_repo(id);
    }
  });
  HG_BULK_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.reconcile_owner(crate::state::current_owner());
      cache.retire_repo(id);
      cache.flush_shard_releases();
    }
  });
}

/// Invalidates cached wire and bulk entries for repository `id` across every shard, as
/// [`invalidate_revlogs_in`] does where this shard's state is to be had; both epochs bumped where it
/// is not.
pub(crate) fn invalidate_repo(id: RepositoryId) {
  if crate::state::with_state(|state| invalidate_revlogs_in(state, id)).is_none() {
    invalidate_repo_policy(id);
  }
}

/// Invalidates cached wire and bulk entries for repository `id` across every shard for a caller that
/// holds its shard's state (a push's commit, in the step that put its index in place): preserves
/// `WireCmd::Capabilities` on its policy-only epoch when that state proves a pure revlog push
/// (unchanged policy, unyielded, store-held, zero secret roots, a live copy cached and no other),
/// and bumps both data and policy epochs otherwise so policy edits, secret roots or destroys have
/// zero stale window.
pub(crate) fn invalidate_revlogs_in(state: &mut ShardState, id: RepositoryId) {
  if repo_preserves_capabilities_in(state, id) {
    invalidate_repo_data_in(state, id);
  } else {
    invalidate_repo_in(state, id);
  }
}

/// Like [`invalidate_repo_policy`] when the caller already holds `&mut ShardState` (policy edit,
/// repository destroy, takeover, host re-admission yield), bumping both data and policy epochs and
/// immediately returning any retired owner-shard bulk cache reservations to `state.store.budget`.
pub(crate) fn invalidate_repo_in(state: &mut ShardState, id: RepositoryId) {
  let slot_idx = epoch_slot(id);
  if let Some(slot) = REPO_EPOCHS.get(slot_idx) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  if let Some(slot) = POLICY_EPOCHS.get(slot_idx) {
    slot.0.fetch_add(1, Ordering::AcqRel);
  }
  HG_SMALL_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.evict_repo(id);
    }
  });
  HG_BULK_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.reconcile_owner(crate::state::current_owner());
      cache.retire_repo(id);
      cache.flush_shard_releases_in(state);
    }
  });
}

/// Returns the calling shard's slot in [`COUNTERS`] (0 when invoked off a runtime shard in tests).
fn counter_slot() -> usize {
  let shard = slates_rt::futures::shard_id().map_or(0, |id| id.0);
  usize::from(shard)
    .checked_rem(slates_rt::registry::MAX_SHARDS)
    .unwrap_or(0)
}

/// Records one small wire-cache hit on this shard's padded atomic counter and `ShardState` when
/// the caller already holds `&mut ShardState`, avoiding a redundant shard-state borrow.
pub(crate) fn record_wire_hit_in(state: &mut ShardState) {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.wire_hits.fetch_add(1, Ordering::Relaxed);
  }
  state.count(HG_WIRE_CACHE_HITS, 1);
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

/// Records one `GET ?cmd=capabilities` hit served from the policy-only epoch after a revlog push
/// advanced `REPO_EPOCHS` when the caller already holds `&mut ShardState`, avoiding a re-entrant
/// `with_state` borrow that would silently drop the `ShardState` counter.
pub(crate) fn record_capabilities_post_push_hit_in(state: &mut ShardState) {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot
      .capabilities_post_push_hits
      .fetch_add(1, Ordering::Relaxed);
  }
  state.count(HG_CAPABILITIES_POST_PUSH_HITS, 1);
}

/// Records one `GET ?cmd=capabilities` hit served from the policy-only epoch after a revlog push
/// advanced `REPO_EPOCHS`.
fn record_capabilities_post_push_hit() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot
      .capabilities_post_push_hits
      .fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_CAPABILITIES_POST_PUSH_HITS, 1));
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

/// Total `GET ?cmd=capabilities` hits served from the policy-only epoch after a revlog push
/// advanced `REPO_EPOCHS` (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_capabilities_post_push_hits() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.capabilities_post_push_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Flushes `bytes` streamed directly from a leased bulk slab slice without copying into
/// `Parts::reply` to both this shard's padded atomic counter and `ShardState` once on guard drop,
/// keeping atomic and status-report counters identical across normal completion, mid-stream
/// disconnects, and errors.
pub(crate) fn flush_bulk_direct_stream_bytes(bytes: u64) {
  if bytes == 0 {
    return;
  }
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot
      .bulk_direct_stream_bytes
      .fetch_add(bytes, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_DIRECT_STREAM_BYTES, bytes));
}

/// Total warm Hg bulk bytes streamed directly via `BulkLease::with_chunk_slice` across all shards
/// (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_bulk_direct_stream_bytes() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_direct_stream_bytes.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Records one owned `Vec<u8>` slab moved zero-copy into [`BulkRecorder::push_slab`].
fn record_bulk_zero_copy_slab() {
  if let Some(slot) = COUNTERS.get(counter_slot()) {
    slot.bulk_zero_copy_slabs.fetch_add(1, Ordering::Relaxed);
  }
  let _ = crate::state::with_state(|state| state.count(HG_BULK_ZERO_COPY_SLABS, 1));
}

/// Total owned reply `Vec<u8>` slabs moved zero-copy into `BulkRecorder::push_slab` across all
/// shards (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_bulk_zero_copy_slabs() -> u64 {
  COUNTERS
    .iter()
    .map(|slot| slot.bulk_zero_copy_slabs.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Cached per-shard `(instance, host_epoch) -> namespace` digest so hot Hg cache lookups avoid
/// running BLAKE3 on every request while rotating immediately when `host_epoch` or `instance`
/// changes.
#[derive(Default)]
struct CachedNamespace {
  instance: String,
  host_epoch: u64,
  namespace: u64,
}

thread_local! {
  static HG_NAMESPACE_CACHE: RefCell<CachedNamespace> = RefCell::new(CachedNamespace::default());
}

/// Stable namespace hash identifying the active daemon instance and host epoch so sequential or
/// concurrent in-process test daemons sharing repository names never cross-contaminate caches,
/// and a host re-admission (`readmission::install_placement`, advancing `host_epoch`) immediately
/// rotates each shard's lookup namespace.
pub(crate) fn daemon_namespace(state: &ShardState) -> u64 {
  let host_epoch = state.fleet.configuration().host_epoch.0;
  let instance = state.config.instance.as_str();
  HG_NAMESPACE_CACHE.with(|cell| {
    if let Ok(mut cached) = cell.try_borrow_mut() {
      if cached.host_epoch == host_epoch
        && !cached.instance.is_empty()
        && cached.instance == instance
      {
        return cached.namespace;
      }
      let namespace = compute_daemon_namespace(instance, host_epoch);
      cached.instance.clear();
      cached.instance.push_str(instance);
      cached.host_epoch = host_epoch;
      cached.namespace = namespace;
      return namespace;
    }
    compute_daemon_namespace(instance, host_epoch)
  })
}

/// Computes the 64-bit BLAKE3 namespace digest for `(instance, host_epoch)`.
fn compute_daemon_namespace(instance: &str, host_epoch: u64) -> u64 {
  let mut hasher = blake3::Hasher::new();
  hasher.update(instance.as_bytes());
  hasher.update(&host_epoch.to_le_bytes());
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
  let active_owner = crate::state::current_owner();
  let held = HG_BULK_CACHE.with(|cell| {
    cell.try_borrow().map_or(0, |cache| {
      if active_owner.is_some()
        && cache.owner == active_owner
        && active_owner.is_some_and(|(shard, _)| shard == state.shard)
      {
        cache.shard_charged_bytes
      } else {
        0
      }
    })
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
#[derive(Wire, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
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

/// Borrowed counterpart of [`WireKey`] enabling zero-allocation lookups into `ShardSmallCache`
/// and `SHARED_SMALL` directly from HTTP request head slices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WireKeyRef<'a> {
  pub(crate) namespace: u64,
  pub(crate) repo_name: &'a str,
  pub(crate) cmd: WireCmd,
  pub(crate) args: &'a [u8],
}

impl WireKeyRef<'_> {
  /// Promotes this borrowed key to an owned [`WireKey`] (cold cache-miss / shared-fill path only).
  fn to_owned_key(self) -> WireKey {
    WireKey {
      namespace: self.namespace,
      repo_name: self.repo_name.to_owned(),
      cmd: self.cmd,
      args: self.args.to_vec(),
    }
  }
}

/// Common key view implemented by both [`WireKey`] and [`WireKeyRef`] so `HashMap<WireKey, usize>`
/// probes by borrowed slices with zero heap allocations and guaranteed identical hashes.
trait WireKeyLike {
  fn parts(&self) -> (u64, &str, WireCmd, &[u8]);
}

impl WireKeyLike for WireKey {
  fn parts(&self) -> (u64, &str, WireCmd, &[u8]) {
    (
      self.namespace,
      self.repo_name.as_str(),
      self.cmd,
      self.args.as_slice(),
    )
  }
}

impl WireKeyLike for WireKeyRef<'_> {
  fn parts(&self) -> (u64, &str, WireCmd, &[u8]) {
    (self.namespace, self.repo_name, self.cmd, self.args)
  }
}

impl core::hash::Hash for WireKey {
  fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
    hash_wire_key_parts(self.parts(), state);
  }
}

impl core::hash::Hash for dyn WireKeyLike + '_ {
  fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
    hash_wire_key_parts(self.parts(), state);
  }
}

impl PartialEq for dyn WireKeyLike + '_ {
  fn eq(&self, other: &Self) -> bool {
    self.parts() == other.parts()
  }
}

impl Eq for dyn WireKeyLike + '_ {}

impl<'a> core::borrow::Borrow<dyn WireKeyLike + 'a> for WireKey {
  fn borrow(&self) -> &(dyn WireKeyLike + 'a) {
    self
  }
}

/// Single shared hash routine used by both [`WireKey`] and `dyn WireKeyLike`.
fn hash_wire_key_parts<H: core::hash::Hasher>(
  (namespace, repo_name, cmd, args): (u64, &str, WireCmd, &[u8]),
  state: &mut H,
) {
  use core::hash::Hash;
  namespace.hash(state);
  repo_name.hash(state);
  cmd.hash(state);
  args.hash(state);
}

/// Heap bytes owned by `principal` beyond `size_of::<Principal>()`.
pub(crate) fn principal_heap_bytes(principal: &Principal) -> usize {
  match principal {
    Principal::Sid { sid, .. } => sid.capacity(),
    Principal::Uid { .. } | Principal::Certificate { .. } | Principal::Consumer { .. } => 0,
  }
}

/// Exact heap bytes a fresh `principal.clone()` allocates (`sid.len()` for Windows SIDs; `0` on Unix).
pub(crate) fn principal_cloned_heap_bytes(principal: &Principal) -> usize {
  match principal {
    Principal::Sid { sid, .. } => sid.len(),
    Principal::Uid { .. } | Principal::Certificate { .. } | Principal::Consumer { .. } => 0,
  }
}

/// Exact owned heap bytes held by `verdicts` (`Vec` backing buffer + per-principal heap strings).
fn read_verdicts_heap_bytes(verdicts: &Vec<(Principal, bool)>) -> usize {
  verdicts
    .capacity()
    .saturating_mul(core::mem::size_of::<(Principal, bool)>())
    .saturating_add(verdicts.iter().fold(0usize, |acc, (principal, _)| {
      acc.saturating_add(principal_heap_bytes(principal))
    }))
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
  /// Repository id owning this entry (validated against [`REPO_EPOCHS`] or [`POLICY_EPOCHS`]).
  pub(crate) repo_id: RepositoryId,
  /// Governing generation epoch (`POLICY_EPOCHS` for `Capabilities`, `REPO_EPOCHS` otherwise).
  pub(crate) epoch: u64,
  /// Revlog/data generation in [`REPO_EPOCHS`] captured when rendered (used to detect post-push
  /// `Capabilities` hits for [`HG_CAPABILITIES_POST_PUSH_HITS`]).
  pub(crate) data_epoch: u64,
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
  /// Bounded per-entry cache of `vcs_policy::reaches(&repository, principal, &[Right::Read])`
  /// verdicts for this exact `(repo_id, epoch, policy_version)` snapshot.
  read_verdicts: Vec<(Principal, bool)>,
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
      data_epoch: epoch,
      policy_version,
      repository,
      media_type,
      body,
      bytes,
      read_verdicts: Vec::new(),
    }
  }

  /// Returns the cached `Right::Read` policy verdict for `principal` on this epoch-validated
  /// snapshot with zero heap allocations on warm hits.
  fn cached_read_verdict(&self, principal: &Principal) -> Option<bool> {
    self
      .read_verdicts
      .iter()
      .find(|(known, _)| known == principal)
      .map(|&(_, allowed)| allowed)
  }

  /// Exact owned heap bytes currently held by `self.read_verdicts`.
  fn verdicts_heap_bytes(&self) -> usize {
    read_verdicts_heap_bytes(&self.read_verdicts)
  }
}

/// Plans whether inserting one principal carrying `sid_bytes` of cloned heap storage into
/// `entry.read_verdicts` fits within `cap`, returning `(should_clear, target_vec_cap,
/// projected_entry_bytes)` or `None` if even a single verdict would exceed `cap`.
fn plan_verdict_growth(
  entry: &SmallEntry,
  sid_bytes: usize,
  cap: usize,
) -> Option<(bool, usize, usize)> {
  let elem_size = core::mem::size_of::<(Principal, bool)>();
  let old_verdicts = entry.verdicts_heap_bytes();
  let base_bytes = entry.bytes.saturating_sub(old_verdicts);
  let min_one = base_bytes
    .saturating_add(elem_size)
    .saturating_add(sid_bytes);
  if min_one > cap {
    return None;
  }
  let len = entry.read_verdicts.len();
  let vec_cap = entry.read_verdicts.capacity();
  if len >= SMALL_POLICY_VERDICT_CAP {
    return Some((true, 1, min_one));
  }
  let existing_sids = old_verdicts.saturating_sub(vec_cap.saturating_mul(elem_size));
  let desired_cap = if len < vec_cap {
    vec_cap
  } else {
    vec_cap
      .saturating_mul(BULK_GROWTH_FACTOR)
      .clamp(1, SMALL_POLICY_VERDICT_CAP)
  };
  let desired_total = base_bytes
    .saturating_add(desired_cap.saturating_mul(elem_size))
    .saturating_add(existing_sids)
    .saturating_add(sid_bytes);
  if desired_total <= cap {
    return Some((false, desired_cap, desired_total));
  }
  let tight_cap = len.saturating_add(1);
  let tight_total = base_bytes
    .saturating_add(tight_cap.saturating_mul(elem_size))
    .saturating_add(existing_sids)
    .saturating_add(sid_bytes);
  if tight_total <= cap {
    Some((false, tight_cap, tight_total))
  } else {
    Some((true, 1, min_one))
  }
}

/// One node in [`ShardSmallCache`]'s intrusive index-based LRU list (zero `unsafe`).
struct SmallNode {
  key: WireKey,
  entry: SmallEntry,
  /// Whether this entry is eligible for Read-Anywhere sharing in [`SHARED_SMALL`] (`false` when
  /// opted out via `max_shared_bytes`, permanently exceeding `SHARED_SLOT_BYTES`, or cached on a
  /// non-owner shard from [`SHARED_SMALL`]).
  share_eligible: bool,
  /// When decoded on an off-owner shard from [`SHARED_SMALL`], the `(slot_index, seqlock_seq)`
  /// verified in ~2 ns on every hit so shared-set eviction invalidates the local copy immediately.
  shared_origin: Option<(usize, u64)>,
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

  /// Removes every revlog-dependent entry belonging to `repo_id` while preserving
  /// `WireCmd::Capabilities` entries validated by [`POLICY_EPOCHS`].
  fn evict_repo_data(&mut self, repo_id: RepositoryId) {
    let doomed: Vec<usize> = self
      .by_repo
      .range((repo_id, 0)..=(repo_id, usize::MAX))
      .filter_map(|&(_, slot)| {
        let node = self.nodes.get(slot).and_then(Option::as_ref)?;
        (node.key.cmd != WireCmd::Capabilities).then_some(slot)
      })
      .collect();
    for slot in doomed {
      self.remove_slot(slot);
    }
  }

  /// This shard's own copies of `repo_id`'s `WireCmd::Capabilities` reply against the live
  /// `(policy epoch, policy version)`: stale where any one is.
  fn capabilities_held(&self, repo_id: RepositoryId, live: (u64, u64)) -> CachedCapabilities {
    self
      .by_repo
      .range((repo_id, 0)..=(repo_id, usize::MAX))
      .filter_map(|&(_, slot)| self.nodes.get(slot).and_then(Option::as_ref))
      .filter(|node| node.key.cmd == WireCmd::Capabilities)
      .map(|node| {
        let entry = &node.entry;
        CachedCapabilities::of(&entry.body, (entry.epoch, entry.policy_version), live)
      })
      .max()
      .unwrap_or(CachedCapabilities::Absent)
  }

  /// Effective byte cap after applying any test override.
  fn effective_cap(&self, cap: usize) -> usize {
    #[cfg(test)]
    if let Some(override_cap) = self.cap_override {
      return override_cap;
    }
    cap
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

  /// Evicts least-recently-used tail entries other than `keep_slot` while `used + needed > cap`.
  fn evict_other_lru(&mut self, keep_slot: usize, needed: usize, cap: usize) {
    while self.used_bytes.saturating_add(needed) > cap {
      let Some(oldest) = self.tail else {
        break;
      };
      if oldest == keep_slot {
        break;
      }
      self.remove_slot(oldest);
    }
  }

  /// Clears cached `read_verdicts` on `slot` and releases their accounted heap bytes immediately.
  fn clear_slot_verdicts(&mut self, slot: usize) {
    let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) else {
      return;
    };
    let old_verdicts = node.entry.verdicts_heap_bytes();
    if old_verdicts == 0 && node.entry.read_verdicts.is_empty() {
      return;
    }
    node.entry.read_verdicts = Vec::new();
    node.entry.bytes = node.entry.bytes.saturating_sub(old_verdicts);
    self.used_bytes = self.used_bytes.saturating_sub(old_verdicts);
  }

  /// Reserves up to `target_cap`, pushes `(principal, allowed)` onto `slot`'s `read_verdicts`,
  /// and reconciles `entry.bytes` and `self.used_bytes` strictly within `cap`.
  fn push_verdict_and_account(
    &mut self,
    slot: usize,
    principal: &Principal,
    allowed: bool,
    target_cap: usize,
    cap: usize,
  ) {
    let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut) else {
      return;
    };
    let old_entry = node.entry.bytes;
    let base_bytes = old_entry.saturating_sub(node.entry.verdicts_heap_bytes());
    let need = target_cap.saturating_sub(node.entry.read_verdicts.len());
    if node.entry.read_verdicts.capacity() < target_cap {
      node.entry.read_verdicts.reserve_exact(need);
    }
    node.entry.read_verdicts.push((principal.clone(), allowed));
    let actual_entry = base_bytes.saturating_add(node.entry.verdicts_heap_bytes());
    let next_used = self
      .used_bytes
      .saturating_sub(old_entry)
      .saturating_add(actual_entry);
    if next_used > cap {
      node.entry.read_verdicts = Vec::new();
      node.entry.bytes = base_bytes;
      self.used_bytes = self
        .used_bytes
        .saturating_sub(old_entry)
        .saturating_add(base_bytes);
      return;
    }
    node.entry.bytes = actual_entry;
    self.used_bytes = next_used;
  }

  /// Caches `(principal, allowed)` on `slot` while strictly enforcing `self.used_bytes <= cap`
  /// (evicting other LRU entries first, then clearing stale verdicts on `slot` if needed).
  fn cache_read_verdict(&mut self, slot: usize, principal: &Principal, allowed: bool, cap: usize) {
    let sid_bytes = principal_cloned_heap_bytes(principal);
    let Some((should_clear, mut target_cap, projected_entry)) = self
      .nodes
      .get(slot)
      .and_then(Option::as_ref)
      .and_then(|node| plan_verdict_growth(&node.entry, sid_bytes, cap))
    else {
      return;
    };
    if should_clear {
      self.clear_slot_verdicts(slot);
    }
    let old_entry = self
      .nodes
      .get(slot)
      .and_then(Option::as_ref)
      .map_or(0, |node| node.entry.bytes);
    let mut delta = projected_entry.saturating_sub(old_entry);
    self.evict_other_lru(slot, delta, cap);
    if self.used_bytes.saturating_add(delta) > cap {
      self.clear_slot_verdicts(slot);
      target_cap = 1;
      delta = core::mem::size_of::<(Principal, bool)>().saturating_add(sid_bytes);
      self.evict_other_lru(slot, delta, cap);
    }
    if self.used_bytes.saturating_add(delta) <= cap {
      self.push_verdict_and_account(slot, principal, allowed, target_cap, cap);
    }
  }

  /// Evaluates or reuses `Right::Read` policy for `principal` on `slot` with zero allocations on
  /// warm hits and exact byte-cap accounting into `self.used_bytes` on verdict inserts.
  fn reaches_read_slot(
    &mut self,
    slot: usize,
    principal: &Principal,
    cap_bytes: usize,
  ) -> Option<bool> {
    let node = self.nodes.get(slot).and_then(Option::as_ref)?;
    if let Some(allowed) = node.entry.cached_read_verdict(principal) {
      return Some(allowed);
    }
    let allowed = crate::vcs_policy::reaches(
      &node.entry.repository,
      principal,
      &[crate::vcs_policy::Right::Read],
    )
    .ok()?;
    let cap = self.effective_cap(cap_bytes);
    self.cache_read_verdict(slot, principal, allowed, cap);
    Some(allowed)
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

  /// Inserts `entry` under `key` within `cap`, returning `(stored, newly_stored)` where `stored`
  /// is whether the entry is now held locally for this epoch and `newly_stored` is whether it was
  /// newly inserted for this `(repo_id, epoch, policy_version)`.
  fn insert(
    &mut self,
    key: WireKey,
    entry: SmallEntry,
    cap: usize,
    share_eligible: bool,
    shared_origin: Option<(usize, u64)>,
  ) -> (bool, bool) {
    let cap = self.effective_cap(cap);
    if entry.bytes > cap || epoch_for_cmd(key.cmd, entry.repo_id) != entry.epoch {
      return (false, false);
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
      return (false, false);
    }
    let repo_id = entry.repo_id;
    let bytes = entry.bytes;
    let node = SmallNode {
      key: key.clone(),
      entry,
      share_eligible,
      shared_origin,
      prev: None,
      next: None,
    };
    let slot = self.alloc_slot(node);
    self.used_bytes = self.used_bytes.saturating_add(bytes);
    self.index.insert(key, slot);
    self.by_repo.insert((repo_id, slot));
    self.push_front(slot);
    (true, !already_fresh)
  }

  /// Marks `key` ineligible for [`SHARED_SMALL`] republishing after proving its encoded record
  /// exceeds [`SHARED_SLOT_BYTES`], preventing repeated encode attempts on subsequent local hits.
  fn mark_unshareable(&mut self, key: &dyn WireKeyLike) {
    if let Some(&slot) = self.index.get(key)
      && let Some(node) = self.nodes.get_mut(slot).and_then(Option::as_mut)
    {
      node.share_eligible = false;
    }
  }

  /// Clones `(WireKey, SmallEntry)` for `key` ONLY when it is `share_eligible`, still at its
  /// current epoch, and absent from [`SHARED_SMALL`] (zero allocations on steady-state hits).
  fn missing_shared_entry(&self, key: &dyn WireKeyLike) -> Option<(WireKey, SmallEntry)> {
    let slot = *self.index.get(key)?;
    let node = self.nodes.get(slot).and_then(Option::as_ref)?;
    if !node.share_eligible || epoch_for_cmd(node.key.cmd, node.entry.repo_id) != node.entry.epoch {
      return None;
    }
    if has_shared_small(
      key,
      node.entry.repo_id,
      node.entry.epoch,
      node.entry.policy_version,
    ) {
      return None;
    }
    Some((node.key.clone(), node.entry.clone()))
  }

  /// Resolves `key` in O(1) without allocating, lazily dropping epoch-stale or shared-evicted
  /// entries and promoting fresh hits to MRU head.
  fn get_slot_mut(&mut self, key: &dyn WireKeyLike) -> Option<usize> {
    let slot = *self.index.get(key)?;
    let stale = self
      .nodes
      .get(slot)
      .and_then(Option::as_ref)
      .is_some_and(|node| {
        epoch_for_cmd(node.key.cmd, node.entry.repo_id) != node.entry.epoch
          || node
            .shared_origin
            .is_some_and(|(shared_idx, seq)| !shared_slot_seq_matches(shared_idx, seq))
      });
    if stale {
      self.remove_slot(slot);
      return None;
    }
    if self.head != Some(slot) {
      self.unlink(slot);
      self.push_front(slot);
    }
    Some(slot)
  }

  /// Looks up `key` in O(1), lazily dropping generation-stale entries on access.
  fn get(&mut self, key: &WireKey) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
    let slot = self.get_slot_mut(key)?;
    let node = self.nodes.get(slot).and_then(Option::as_ref)?;
    if key.cmd == WireCmd::Capabilities
      && current_epoch(node.entry.repo_id) != node.entry.data_epoch
    {
      record_capabilities_post_push_hit();
    }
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
  /// Governing epoch in [`REPO_EPOCHS`] or [`POLICY_EPOCHS`] captured when rendered.
  epoch: AtomicU64,
  /// Epoch discriminant ([`EPOCH_KIND_DATA`] or [`EPOCH_KIND_POLICY`]).
  epoch_kind: AtomicU64,
  /// Revlog/data epoch in [`REPO_EPOCHS`] captured when rendered (for post-push hit counting).
  data_epoch: AtomicU64,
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
      epoch_kind: AtomicU64::new(EPOCH_KIND_DATA),
      data_epoch: AtomicU64::new(0),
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

/// Derives the 4-way set count for [`SHARED_SMALL`] from host concurrency (`cpus`) and effective
/// memory (`effective_mem_bytes`, respecting cgroup/rlimit caps via `slates-machine`): gives each
/// active core [`SHARED_WAYS`] sets (`SHARED_WAYS²` = 16 slots/core, holding hot repos' low-cardinality
/// wire replies), bounded by `effective_mem_bytes / MAX_SHARDS` (~0.1% of RAM) and `MAX_SHARDS`.
fn derive_shared_sets(cpus: usize, effective_mem_bytes: u64) -> usize {
  let slot_bytes = core::mem::size_of::<SharedSmallSlot>().saturating_add(SHARED_SLOT_BYTES);
  let set_bytes = slot_bytes.saturating_mul(SHARED_WAYS).max(1);
  let by_cores = cpus.max(1).saturating_mul(SHARED_WAYS);
  let max_shards_u64 = u64::try_from(slates_rt::registry::MAX_SHARDS).unwrap_or(1);
  let mem_budget = usize::try_from(effective_mem_bytes.checked_div(max_shards_u64).unwrap_or(0))
    .unwrap_or(usize::MAX);
  let by_mem = mem_budget.checked_div(set_bytes).unwrap_or(0).max(1);
  by_cores
    .min(by_mem)
    .clamp(1, slates_rt::registry::MAX_SHARDS)
}

/// Process-wide lazily allocated 4-way set-associative Read-Anywhere small-cache table.
struct SharedSmallTable {
  sets: usize,
  slots: Box<[SharedSmallSlot]>,
  write_clock: PaddedEpoch,
}

impl SharedSmallTable {
  fn new() -> Self {
    let facts = slates_machine::facts::Facts::query();
    let effective_mem =
      slates_machine::facts::effective_capacity(facts.memory.total, facts.memory.limit);
    let sets = derive_shared_sets(facts.cpus_at_once(), effective_mem);
    let total_slots = sets.saturating_mul(SHARED_WAYS);
    let slots: Vec<SharedSmallSlot> = (0..total_slots).map(|_| SharedSmallSlot::new()).collect();
    Self {
      sets,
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
fn shared_key_hash(key: &dyn WireKeyLike) -> u64 {
  SHARED_SMALL_HASHER
    .get_or_init(RandomState::new)
    .hash_one(key)
}

/// Wait-free 2 ns check verifying that `SHARED_SMALL.slots[slot_idx]` still holds the exact
/// seqlock sequence `expected_seq` observed when an off-owner shard cached its decoded snapshot.
fn shared_slot_seq_matches(slot_idx: usize, expected_seq: u64) -> bool {
  SHARED_SMALL
    .get()
    .and_then(|table| table.slots.get(slot_idx))
    .is_some_and(|slot| slot.seq.load(Ordering::Acquire) == expected_seq)
}

/// Returns the first slot index of the 4-way set for `key_hash` within `sets` sets.
fn shared_set_start(key_hash: u64, sets: usize) -> usize {
  lemire_reduce(key_hash, sets).saturating_mul(SHARED_WAYS)
}

/// Outcome of attempting to publish one entry into [`SHARED_SMALL`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedPublish {
  /// Published cleanly into one slot of the key's 4-way set.
  Published,
  /// Permanently ineligible (`media_type` non-v1 or wire-encoded size exceeds [`SHARED_SLOT_BYTES`]).
  Oversized,
  /// Transiently skipped (stale epoch or all ways contended by concurrent writers).
  Skipped,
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
  key: &dyn WireKeyLike,
  repo_id: RepositoryId,
  policy_version: u64,
) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let mut cursor = bytes;
  let record = SharedWireRecord::decode(&mut cursor).ok()?;
  if !cursor.is_empty()
    || record.key.parts() != key.parts()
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

/// Decoded hit read from one [`SharedSmallSlot`] alongside its epoch and seqlock metadata so
/// off-owner shards can cache it locally with zero-allocation eviction tracking.
struct SharedSlotHit {
  repository: RepositoryRecord,
  media_type: &'static [u8],
  body: Vec<u8>,
  policy_version: u64,
  epoch: u64,
  data_epoch: u64,
  slot_idx: usize,
  seq: u64,
}

/// Attempts one wait-free Boehm-2012 fence-to-fence seqlock read from `slot`, returning a
/// [`SharedSlotHit`] so off-owner shards can cache it locally without repeating Wire decodes.
fn read_shared_slot(
  slot: &SharedSmallSlot,
  slot_idx: usize,
  key: &dyn WireKeyLike,
  key_hash: u64,
) -> Option<SharedSlotHit> {
  let s1 = slot.seq.load(Ordering::Acquire);
  if s1 == 0 || (s1 & 1) != 0 || slot.key_hash.load(Ordering::Relaxed) != key_hash {
    return None;
  }
  let repo_id = join_repo_id(
    slot.repo_id_hi.load(Ordering::Relaxed),
    slot.repo_id_lo.load(Ordering::Relaxed),
  );
  let epoch = slot.epoch.load(Ordering::Relaxed);
  let expected_kind = epoch_kind_for_cmd(key.parts().2);
  let epoch_kind = slot.epoch_kind.load(Ordering::Relaxed);
  let data_epoch = slot.data_epoch.load(Ordering::Relaxed);
  let policy_version = slot.policy_version.load(Ordering::Relaxed);
  let len = usize::try_from(slot.payload_len.load(Ordering::Relaxed)).ok()?;
  if len == 0
    || len > SHARED_SLOT_BYTES
    || epoch_kind != expected_kind
    || current_epoch_by_kind(repo_id, epoch_kind) != epoch
  {
    return None;
  }
  let bytes = copy_slot_bytes(slot, len)?;
  core::sync::atomic::fence(Ordering::Acquire);
  let s2 = slot.seq.load(Ordering::Relaxed);
  if s1 != s2 || current_epoch_by_kind(repo_id, epoch_kind) != epoch {
    return None;
  }
  let (repository, media_type, body, pv) =
    decode_shared_record(&bytes, key, repo_id, policy_version)?;
  Some(SharedSlotHit {
    repository,
    media_type,
    body,
    policy_version: pv,
    epoch,
    data_epoch,
    slot_idx,
    seq: s1,
  })
}

/// What `read` makes of `slot`, where no writer held it or took it meanwhile; none where one did, so
/// that a read which found nothing is never taken for a slot that holds nothing.
fn read_undisturbed<T>(slot: &SharedSmallSlot, read: impl FnOnce() -> T) -> Option<T> {
  let before = slot.seq.load(Ordering::Acquire);
  if (before & 1) != 0 {
    return None;
  }
  let read = read();
  core::sync::atomic::fence(Ordering::Acquire);
  (slot.seq.load(Ordering::Relaxed) == before).then_some(read)
}

/// Wait-free header-only check verifying `slot` holds a consistent snapshot matching
/// `(key_hash, repo_id, epoch, epoch_kind, policy_version)` without copying or decoding payloads.
fn slot_matches_header(
  slot: &SharedSmallSlot,
  key_hash: u64,
  repo_id: RepositoryId,
  (epoch, epoch_kind): (u64, u64),
  policy_version: u64,
) -> bool {
  let s1 = slot.seq.load(Ordering::Acquire);
  if s1 == 0 || (s1 & 1) != 0 || slot.key_hash.load(Ordering::Relaxed) != key_hash {
    return false;
  }
  let slot_repo = join_repo_id(
    slot.repo_id_hi.load(Ordering::Relaxed),
    slot.repo_id_lo.load(Ordering::Relaxed),
  );
  let matched = slot_repo == repo_id
    && slot.epoch.load(Ordering::Relaxed) == epoch
    && slot.epoch_kind.load(Ordering::Relaxed) == epoch_kind
    && slot.policy_version.load(Ordering::Relaxed) == policy_version
    && slot.payload_len.load(Ordering::Relaxed) > 0;
  core::sync::atomic::fence(Ordering::Acquire);
  let s2 = slot.seq.load(Ordering::Relaxed);
  matched && s1 == s2 && current_epoch_by_kind(repo_id, epoch_kind) == epoch
}

/// Wait-free, zero-allocation presence probe in [`SHARED_SMALL`] (header words only, zero writes).
fn has_shared_small(
  key: &dyn WireKeyLike,
  repo_id: RepositoryId,
  epoch: u64,
  policy_version: u64,
) -> bool {
  let Some(table) = SHARED_SMALL.get() else {
    return false;
  };
  let key_hash = shared_key_hash(key);
  let epoch_kind = epoch_kind_for_cmd(key.parts().2);
  let start = shared_set_start(key_hash, table.sets);
  let Some(ways) = table.slots.get(start..start.saturating_add(SHARED_WAYS)) else {
    return false;
  };
  ways
    .iter()
    .any(|slot| slot_matches_header(slot, key_hash, repo_id, (epoch, epoch_kind), policy_version))
}

/// Wait-free Read-Anywhere lookup across the 4-way set in [`SHARED_SMALL`], returning a
/// [`SharedSlotHit`] for bounded local shard caching.
fn lookup_shared_small_with_origin(key: &dyn WireKeyLike) -> Option<SharedSlotHit> {
  let table = SHARED_SMALL.get()?;
  let key_hash = shared_key_hash(key);
  let start = shared_set_start(key_hash, table.sets);
  let ways = table.slots.get(start..start.saturating_add(SHARED_WAYS))?;
  for (offset, slot) in ways.iter().enumerate() {
    if let Some(hit) = read_shared_slot(slot, start.saturating_add(offset), key, key_hash) {
      return Some(hit);
    }
  }
  None
}

/// Wait-free Read-Anywhere lookup across the 4-way set in [`SHARED_SMALL`] (zero shared writes).
fn lookup_shared_small(key: &WireKey) -> Option<(RepositoryRecord, &'static [u8], Vec<u8>, u64)> {
  let hit = lookup_shared_small_with_origin(key)?;
  if key.cmd == WireCmd::Capabilities && current_epoch(hit.repository.id) != hit.data_epoch {
    record_capabilities_post_push_hit();
  }
  Some((hit.repository, hit.media_type, hit.body, hit.policy_version))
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
  let slot_kind = slot.epoch_kind.load(Ordering::Relaxed);
  let order = slot.write_order.load(Ordering::Relaxed);
  if slot_hash == key_hash && slot_repo == repo_id {
    return Some((0, order));
  }
  /// Shape: victim priority tier for generation-stale slots (evicted before live entries).
  const STALE_TIER: u8 = 2;
  /// Shape: victim priority tier for live entries (evicted oldest `write_order` first).
  const LIVE_TIER: u8 = 3;
  if current_epoch_by_kind(slot_repo, slot_kind) != slot_epoch {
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

/// Writes `encoded` and header metadata into a claimed [`SharedSmallSlot`] using the Boehm-2012
/// writer release-fence sequence.
fn write_claimed_slot(
  slot: &SharedSmallSlot,
  table: &SharedSmallTable,
  key_hash: u64,
  epoch_kind: u64,
  entry: &SmallEntry,
  encoded: &[u8],
) {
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
  slot.epoch_kind.store(epoch_kind, Ordering::Relaxed);
  slot.data_epoch.store(entry.data_epoch, Ordering::Relaxed);
  slot
    .policy_version
    .store(entry.policy_version, Ordering::Relaxed);
  slot.write_order.store(order, Ordering::Relaxed);
  write_slot_bytes(slot, encoded);
  if current_epoch_by_kind(entry.repo_id, epoch_kind) == entry.epoch {
    let len = u64::try_from(encoded.len()).unwrap_or(0);
    slot.payload_len.store(len, Ordering::Relaxed);
  }
}

/// Synchronously publishes one wire-encoded entry into [`SHARED_SMALL`] with zero `Control::Spawn`,
/// zero blocking, and zero per-shard duplication.
fn publish_shared_small(key: &WireKey, entry: &SmallEntry) -> SharedPublish {
  if entry.media_type != slates_hg::http::MEDIA_TYPE_V1 {
    return SharedPublish::Oversized;
  }
  let epoch_kind = epoch_kind_for_cmd(key.cmd);
  if current_epoch_by_kind(entry.repo_id, epoch_kind) != entry.epoch {
    return SharedPublish::Skipped;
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
    return SharedPublish::Oversized;
  }
  let table = SHARED_SMALL.get_or_init(SharedSmallTable::new);
  let key_hash = shared_key_hash(key);
  let start = shared_set_start(key_hash, table.sets);
  let Some(ways) = table.slots.get(start..start.saturating_add(SHARED_WAYS)) else {
    record_wire_shared_skipped();
    return SharedPublish::Skipped;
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
    write_claimed_slot(slot, table, key_hash, epoch_kind, entry, &encoded);
    return SharedPublish::Published;
  }
  record_wire_shared_skipped();
  SharedPublish::Skipped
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
  /// Repository generation epoch in [`REPO_EPOCHS`] so a recorder streaming from before a push
  /// or policy change never blocks recording of the first clone at the new epoch.
  pub(crate) epoch: u64,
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

/// Derived: inverse fractional slack ceiling (`FLOOR_PAGES / 4` = `16`, i.e. `<= 6.25%` slack,
/// floored at one OS page) on zero-copy bulk slabs so cached RSS stays `~1.00x–1.06x` (R3).
const DENSE_SLACK_DIVISOR: usize = slates_mem::large::FLOOR_PAGES / 4;

/// Derived: host OS page size recovered from `slates_mem::large::floor() / FLOOR_PAGES`
/// (`16 KiB` on Apple silicon, `4 KiB` on 4 KiB-page hosts; R3).
fn page_bytes() -> usize {
  slates_mem::large::floor()
    .checked_div(slates_mem::large::FLOOR_PAGES)
    .unwrap_or(1)
    .max(1)
}

/// Derived: maximum allocation slack permitted on a zero-copy bulk slab (`max(page_bytes(),
/// bytes / DENSE_SLACK_DIVISOR)` = at most `6.25%` or one OS page; `0` for `bytes == 0`; R3).
pub(crate) fn slab_slack_bytes(bytes: usize) -> usize {
  if bytes == 0 {
    return 0;
  }
  bytes
    .checked_div(DENSE_SLACK_DIVISOR)
    .unwrap_or(0)
    .max(page_bytes())
}

/// Derived: fixed per-slab cap for owner-shard bulk cache payloads, derived from
/// `slates_mem::large::floor()` (`1 MiB` on 16 KiB pages, `256 KiB` on 4 KiB pages): eliminates
/// geometric `0 -> 256 MiB` full-buffer reallocations and `shrink_to_fit()` full-payload copies
/// on `hg_clone_u` and `hg_clone_stream` (LR-3).
fn bulk_slab_bytes() -> usize {
  slates_mem::large::floor().max(1)
}

/// Slab-backed append-only / immutable bulk clone payload (`Vec<Vec<u8>>`) with arbitrary
/// variable-length slabs, cumulative end-offsets (`ends`) for O(log S) offset lookup, zero
/// full-payload reallocations, tail-only shrink on commit, and zero-copy slab ownership transfer
/// via [`BulkRecorder::push_slab`] (LR-3, W13.2-B).
///
/// **Invariants:** `slabs.len() == ends.len()`, `ends` is non-decreasing with
/// `ends[i] == sum(slabs[0..=i].len())`, and `total_len == ends.last().copied().unwrap_or(0)`.
struct SlabBody {
  slabs: Vec<Vec<u8>>,
  /// Cumulative end byte offset after each slab (`ends[i] = sum(slabs[0..=i].len())`).
  ends: Vec<usize>,
  /// Target cap for incrementally appended slabs (`extend` / `reserve_hint`).
  slab_cap: usize,
  /// Total stored payload bytes across all slabs.
  total_len: usize,
}

impl Default for SlabBody {
  fn default() -> Self {
    Self::new(bulk_slab_bytes())
  }
}

impl SlabBody {
  /// Empty slab body with incremental per-slab cap `slab_cap` (clamped to `>= 1`).
  fn new(slab_cap: usize) -> Self {
    Self {
      slabs: Vec::new(),
      ends: Vec::new(),
      slab_cap: slab_cap.max(1),
      total_len: 0,
    }
  }

  /// Wraps a flat `Vec<u8>` into slabs (test helper for `insert_bulk`).
  #[cfg(test)]
  fn from_vec(mut body: Vec<u8>, slab_cap: usize) -> Self {
    let cap = slab_cap.max(1);
    let total_len = body.len();
    if total_len == 0 {
      return Self::new(cap);
    }
    if total_len <= cap {
      body.shrink_to_fit();
      return Self {
        slabs: vec![body],
        ends: vec![total_len],
        slab_cap: cap,
        total_len,
      };
    }
    let slabs: Vec<Vec<u8>> = body.chunks(cap).map(<[u8]>::to_vec).collect();
    let mut ends = Vec::with_capacity(slabs.len());
    let mut cursor = 0_usize;
    for slab in &slabs {
      cursor = cursor.saturating_add(slab.len());
      ends.push(cursor);
    }
    Self {
      slabs,
      ends,
      slab_cap: cap,
      total_len,
    }
  }

  /// Total stored payload bytes across all slabs.
  fn len(&self) -> usize {
    self.total_len
  }

  /// Whether zero payload bytes are stored.
  fn is_empty(&self) -> bool {
    self.total_len == 0
  }

  /// Sum of allocated byte capacities across all slabs.
  fn capacity(&self) -> usize {
    self
      .slabs
      .iter()
      .fold(0_usize, |acc, slab| acc.saturating_add(slab.capacity()))
  }

  /// Opens an empty trailing slab while keeping `slabs` and `ends` in exact lockstep.
  fn open_empty_slab(&mut self) -> bool {
    if self.slabs.try_reserve(1).is_err() || self.ends.try_reserve(1).is_err() {
      return false;
    }
    self.slabs.push(Vec::new());
    self.ends.push(self.total_len);
    true
  }

  /// Pops the trailing slab (and its matching cumulative end) if it is empty.
  fn pop_empty_tail(&mut self) -> bool {
    if !self.slabs.last().is_some_and(Vec::is_empty) {
      return false;
    }
    let _ = self.slabs.pop();
    let _ = self.ends.pop();
    true
  }

  /// Appends `bytes` into the current trailing slab and updates both `total_len` and `ends`.
  fn append_to_tail(&mut self, bytes: &[u8]) -> bool {
    let Some(slab) = self.slabs.last_mut() else {
      return false;
    };
    slab.extend_from_slice(bytes);
    self.total_len = self.total_len.saturating_add(bytes.len());
    if let Some(last_end) = self.ends.last_mut() {
      *last_end = self.total_len;
    }
    true
  }

  /// Moves a non-empty owned `slab` onto the end of `self`, recording `next_len` in `ends`.
  fn push_non_empty_slab(&mut self, slab: Vec<u8>, next_len: usize) -> bool {
    if self.slabs.try_reserve(1).is_err() || self.ends.try_reserve(1).is_err() {
      return false;
    }
    self.slabs.push(slab);
    self.ends.push(next_len);
    self.total_len = next_len;
    true
  }

  /// Whether the stored payload equals `expected` byte for byte.
  fn equals_bytes(&self, expected: &[u8]) -> bool {
    if self.total_len != expected.len() {
      return false;
    }
    let mut offset = 0_usize;
    for slab in &self.slabs {
      let end = offset.saturating_add(slab.len());
      if expected.get(offset..end) != Some(slab.as_slice()) {
        return false;
      }
      offset = end;
    }
    true
  }

  /// Drops any empty trailing slabs and shrinks ONLY the final non-empty slab, never copying
  /// preceding slabs (LR-3, W13.2-B).
  fn shrink_tail(&mut self) {
    while self.pop_empty_tail() {}
    if let Some(last) = self.slabs.last_mut() {
      last.shrink_to_fit();
    }
  }

  /// Borrows one contiguous slab slice starting at `offset` (up to `max_bytes` and the current
  /// slab's end) directly to `emit` via cumulative end-offset binary search (`partition_point`),
  /// supporting arbitrary variable-length slabs with zero copies and zero `unsafe`.
  fn with_slice<R>(
    &self,
    offset: usize,
    max_bytes: usize,
    emit: impl FnOnce(&[u8]) -> R,
  ) -> Result<(usize, R), BulkLeaseError> {
    if offset > self.total_len {
      return Err(BulkLeaseError::OutOfBounds);
    }
    if offset == self.total_len || max_bytes == 0 {
      return Ok((offset, emit(&[])));
    }
    // `ends` is non-decreasing and `offset < total_len`, so `partition_point(|&end| end <= offset)`
    // automatically skips any zero-length slabs and lands on the unique slab containing `offset`.
    let slab_idx = self.ends.partition_point(|&end| end <= offset);
    let slab = self
      .slabs
      .get(slab_idx)
      .ok_or(BulkLeaseError::OutOfBounds)?;
    let slab_start = slab_idx
      .checked_sub(1)
      .and_then(|prev| self.ends.get(prev).copied())
      .unwrap_or(0);
    let in_slab = offset
      .checked_sub(slab_start)
      .ok_or(BulkLeaseError::OutOfBounds)?;
    let avail = slab.len().saturating_sub(in_slab);
    let take = self
      .total_len
      .saturating_sub(offset)
      .min(max_bytes)
      .min(avail);
    if take == 0 {
      return Err(BulkLeaseError::OutOfBounds);
    }
    let end_in_slab = in_slab
      .checked_add(take)
      .ok_or(BulkLeaseError::OutOfBounds)?;
    let slice = slab
      .get(in_slab..end_in_slab)
      .ok_or(BulkLeaseError::OutOfBounds)?;
    Ok((offset.saturating_add(take), emit(slice)))
  }
}

/// One pinned immutable bulk clone payload on the owner shard.
struct BulkSlot {
  key: BulkKey,
  policy_version: u64,
  media_type: &'static [u8],
  body: SlabBody,
  /// Accounted heap capacity (`body.capacity()`).
  charged: usize,
  /// Bytes charged against this shard's live `ShardBudget` (`0` off-shard in unit tests).
  shard_charged: u64,
  last_used: u64,
  readers: u64,
  retired: bool,
}

/// Eviction policy for [`ShardBulkCache::reserve_recording`] (R4, `no-implicit-states`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GrowthMode {
  /// Speculative headroom growth (`reserve_hint`, geometric doubling, full-slab pre-allocation):
  /// reclaims stale-epoch dead slots only and NEVER evicts live warm entries.
  Speculative,
  /// Mandatory growth for incoming payload bytes: evicts stale then unpinned LRU slots only after
  /// confirming `pinned + recording + delta <= cap`.
  Mandatory,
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
  /// Active `(shard, generation)` incarnation owning `shard_charged_bytes`,
  /// `pending_shard_release`, and every live `BulkSlot::shard_charged` (matching
  /// `hg_bundle_parallel.rs`; R4).
  owner: Option<(u16, u64)>,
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

  /// Bytes currently held by pinned slots (`readers > 0`) that `make_room` cannot evict.
  fn pinned_bytes(&self) -> usize {
    self
      .slots
      .values()
      .filter(|slot| slot.readers > 0)
      .fold(0_usize, |acc, slot| acc.saturating_add(slot.charged))
  }

  /// Reconciles shard-budget ownership against the active thread-local [`crate::state`]
  /// incarnation (`current_owner()`): when the incarnation changed (e.g. across `state::take()` /
  /// `state::install()`), drops stale `shard_charged_bytes`, `pending_shard_release`, and per-slot
  /// `shard_charged` counters so a dead shard's credits never release into a newly installed shard.
  fn reconcile_owner(&mut self, active: Option<(u16, u64)>) {
    if self.owner == active {
      return;
    }
    self.owner = active;
    self.shard_charged_bytes = 0;
    self.pending_shard_release = 0;
    for slot in self.slots.values_mut() {
      slot.shard_charged = 0;
    }
  }

  /// Queues `bytes` previously charged to the current owner's `ShardBudget` for release.
  fn queue_shard_release(&mut self, bytes: u64) {
    if self.owner.is_none() || bytes == 0 {
      return;
    }
    self.pending_shard_release = self.pending_shard_release.saturating_add(bytes);
  }

  /// Releases any queued `ShardBudget` bytes directly into `state.store.budget` only when the
  /// active thread-local owner matches both `self.owner` and `state.shard`.
  fn flush_shard_releases_in(&mut self, state: &mut ShardState) {
    let active = crate::state::current_owner();
    self.reconcile_owner(active);
    if active.is_none_or(|(shard, _)| shard != state.shard) {
      return;
    }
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
    let active = crate::state::current_owner();
    self.reconcile_owner(active);
    let to_release = self.pending_shard_release;
    if to_release == 0 || active.is_none() {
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

  /// Charges `delta` bytes against the live `ShardBudget` when running on a shard thread (binding
  /// charges to `current_owner()` and flushing queued releases first); returns
  /// `Ok(charged_to_shard)` (`Ok(0)` only on [`crate::state::StateAccess::Absent`] in off-shard
  /// unit tests; refuses on `Borrowed`, `Fenced`, or `Retention(_)` so uncharged memory never
  /// slips through).
  fn charge_shard(&mut self, delta: u64) -> Result<u64, ()> {
    if delta == 0 {
      return Ok(0);
    }
    let active = crate::state::current_owner();
    self.reconcile_owner(active);
    self.flush_shard_releases();
    if active.is_some() && crate::state::has_state() && delta <= self.pending_shard_release {
      self.pending_shard_release = self.pending_shard_release.saturating_sub(delta);
      return Ok(delta);
    }
    match crate::state::try_with_state(|state| state.store.grow(delta)) {
      Ok(Ok(_)) => {
        self.shard_charged_bytes = self.shard_charged_bytes.saturating_add(delta);
        Ok(delta)
      }
      Ok(Err(_))
      | Err(
        crate::state::StateAccess::Borrowed
        | crate::state::StateAccess::Fenced
        | crate::state::StateAccess::Retention(_),
      ) => Err(()),
      Err(crate::state::StateAccess::Absent) => Ok(0),
    }
  }

  /// Drops `slot_id` when it has zero active readers; otherwise marks it retired so the final
  /// [`BulkLease::drop`] frees it.
  fn retire_slot(&mut self, slot_id: u64) {
    self.reconcile_owner(crate::state::current_owner());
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

  /// Evicts stale-epoch slots whose repository epoch has moved past the cached entry.
  fn evict_stale_slots(&mut self) {
    let stale: Vec<(BulkKey, u64)> = self
      .live_index
      .iter()
      .filter(|(_, slot_id)| {
        self
          .slots
          .get(slot_id)
          .is_some_and(|slot| current_epoch(slot.key.repo_id) != slot.key.epoch)
      })
      .map(|(key, slot_id)| (key.clone(), *slot_id))
      .collect();
    for (key, slot_id) in stale {
      self.live_index.remove(&key);
      self.retire_slot(slot_id);
    }
  }

  /// Evicts stale then unpinned LRU slots ONLY when `total_used + needed > cap`.
  fn make_room(&mut self, needed: usize, cap: usize) {
    if self.total_used().saturating_add(needed) <= cap {
      return;
    }
    self.evict_stale_slots();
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
  /// `ShardBudget`. Fails fast BEFORE eviction whenever `recording_bytes + pinned + delta > cap`
  /// so impossible growths never evict warm entries; under [`GrowthMode::Speculative`], reclaims
  /// stale slots only and refuses without evicting live warm entries.
  fn reserve_recording(&mut self, delta: usize, cap: usize, mode: GrowthMode) -> Option<u64> {
    if delta == 0 {
      return Some(0);
    }
    let cap = self.effective_cap(cap);
    let unreclaimable = self.recording_bytes.saturating_add(self.pinned_bytes());
    if unreclaimable.saturating_add(delta) > cap {
      return None;
    }
    match mode {
      GrowthMode::Speculative => {
        self.evict_stale_slots();
        self.flush_shard_releases();
      }
      GrowthMode::Mandatory => self.make_room(delta, cap),
    }
    if self.total_used().saturating_add(delta) > cap {
      return None;
    }
    let delta_u64 = u64::try_from(delta).ok()?;
    let shard_charged = self.charge_shard(delta_u64).ok()?;
    self.recording_bytes = self.recording_bytes.saturating_add(delta);
    Some(shard_charged)
  }

  /// Releases `bytes` / `shard_bytes` previously reserved for an active [`BulkRecorder`], releasing
  /// `shard_bytes` back to `ShardBudget` only when `shard_owner` matches this cache's live owner.
  fn release_recording(&mut self, bytes: usize, shard_owner: Option<(u16, u64)>, shard_bytes: u64) {
    self.reconcile_owner(crate::state::current_owner());
    self.recording_bytes = self.recording_bytes.saturating_sub(bytes);
    if shard_owner.is_some() && shard_owner == self.owner {
      self.queue_shard_release(shard_bytes);
    }
    self.flush_shard_releases();
  }

  /// Inserts a pre-charged bulk slot without double-charging `ShardBudget`.
  fn store_charged_slot(
    &mut self,
    key: BulkKey,
    (policy_version, media_type): (u64, &'static [u8]),
    body: SlabBody,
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
  #[cfg(test)]
  fn insert(
    &mut self,
    key: BulkKey,
    policy_version: u64,
    media_type: &'static [u8],
    body: Vec<u8>,
    cap: usize,
  ) -> bool {
    let cap = self.effective_cap(cap);
    let body = SlabBody::from_vec(body, bulk_slab_bytes());
    let charged = body.capacity();
    if charged > cap || current_epoch(key.repo_id) != key.epoch {
      return false;
    }
    if let Some(old_slot) = self.live_index.remove(&key) {
      self.retire_slot(old_slot);
    }
    if self
      .recording_bytes
      .saturating_add(self.pinned_bytes())
      .saturating_add(charged)
      > cap
    {
      return false;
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
      (policy_version, media_type),
      body,
      (charged, shard_charged),
    );
    true
  }

  /// Reconciles `shard_charged` against `self.owner` and `final_cap`, queueing any shrunk tail
  /// excess for release and returning the remaining live shard charge.
  fn settle_commit_shard(
    &mut self,
    shard_owner: Option<(u16, u64)>,
    shard_charged: u64,
    final_cap: usize,
  ) -> u64 {
    if shard_charged == 0 || shard_owner.is_none() || shard_owner != self.owner {
      return 0;
    }
    let want = u64::try_from(final_cap).unwrap_or(shard_charged);
    let excess = shard_charged.saturating_sub(want);
    self.queue_shard_release(excess);
    shard_charged.saturating_sub(excess)
  }

  /// Makes room for a committing payload of `final_cap` bytes within `cap` without evicting live
  /// entries if `pinned + recording + final_cap > cap`.
  fn admit_commit_room(&mut self, key: &BulkKey, final_cap: usize, cap: usize) -> bool {
    let unreclaimable = self.recording_bytes.saturating_add(self.pinned_bytes());
    if unreclaimable.saturating_add(final_cap) > cap {
      return false;
    }
    if let Some(old_slot) = self.live_index.remove(key) {
      self.retire_slot(old_slot);
    }
    self.make_room(final_cap, cap);
    self.total_used().saturating_add(final_cap) <= cap
  }

  /// Commits a completed [`BulkRecorder`], shrinking ONLY the trailing slab and transferring its
  /// already-charged capacity seamlessly to a cached [`BulkSlot`] while releasing excess tail
  /// capacity back to `ShardBudget`.
  fn commit_recorder(
    &mut self,
    key: BulkKey,
    (policy_version, media_type, limit): (u64, &'static [u8], usize),
    mut body: SlabBody,
    (charged, shard_owner, shard_charged): (usize, Option<(u16, u64)>, u64),
  ) -> bool {
    self.reconcile_owner(crate::state::current_owner());
    self.active_recorders.remove(&key);
    self.recording_bytes = self.recording_bytes.saturating_sub(charged);
    let live_shard = if shard_owner.is_some() && shard_owner == self.owner {
      shard_charged
    } else {
      0
    };
    if key.kind == BulkKind::StreamOut && body.equals_bytes(b"1\n") {
      self.queue_shard_release(live_shard);
      self.flush_shard_releases();
      return false;
    }
    let cap = self.effective_cap(limit);
    body.shrink_tail();
    let final_cap = body.capacity();
    if final_cap > charged {
      self.queue_shard_release(live_shard);
      self.flush_shard_releases();
      record_bulk_refused();
      return false;
    }
    let final_shard = self.settle_commit_shard(shard_owner, live_shard, final_cap);
    if final_cap > cap
      || current_epoch(key.repo_id) != key.epoch
      || !self.admit_commit_room(&key, final_cap, cap)
    {
      self.queue_shard_release(final_shard);
      self.flush_shard_releases();
      record_bulk_refused();
      return false;
    }
    self.store_charged_slot(
      key,
      (policy_version, media_type),
      body,
      (final_cap, final_shard),
    );
    true
  }

  /// Pins a live matching slot and returns `(slot_id, media_type, body_len)`.
  fn lease(&mut self, key: &BulkKey, policy_version: u64) -> Option<(u64, &'static [u8], usize)> {
    self.flush_shard_releases();
    let slot_id = *self.live_index.get(key)?;
    let valid = self.slots.get(&slot_id).is_some_and(|slot| {
      !slot.retired
        && slot.key.epoch == key.epoch
        && slot.policy_version == policy_version
        && current_epoch(slot.key.repo_id) == key.epoch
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
    self.reconcile_owner(crate::state::current_owner());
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

/// Explicit lifecycle state of an owner-shard [`BulkRecorder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecorderState {
  /// Actively accepting `reserve_hint`, `push_slab`, `extend`, and `finish`.
  Recording,
  /// Aborted after an extend refusal or unshrinkable allocation rollback; no further writes or
  /// commit allowed.
  Aborted,
  /// Completed via `finish()` or `Drop`; active key and charges already released.
  Finished,
}

/// `!Send` owner-shard bulk payload recorder enforcing single-recorder-per-key deduplication,
/// slab-backed zero-copy growth (LR-3), live `ShardBudget` capacity accounting, and automatic
/// rollback on drop.
pub(crate) struct BulkRecorder {
  key: BulkKey,
  policy_version: u64,
  media_type: &'static [u8],
  body: SlabBody,
  limit: usize,
  charged: usize,
  shard_owner: Option<(u16, u64)>,
  shard_charged: u64,
  /// Whether the current trailing slab is an unsealed `extend`/`reserve_hint` slab (mutable by
  /// subsequent [`Self::extend`] calls and shrunk before a following [`Self::push_slab`]); `false`
  /// when empty or after a zero-copy [`Self::push_slab`] seals the trailing slab.
  tail_from_extend: bool,
  state: RecorderState,
  _not_send: PhantomData<*const ()>,
}

impl BulkRecorder {
  /// Releases `(delta, shard_delta)` back to [`HG_BULK_CACHE`] and `ShardBudget`.
  fn release_delta(delta: usize, shard_owner: Option<(u16, u64)>, shard_delta: u64) {
    if delta == 0 && shard_delta == 0 {
      return;
    }
    HG_BULK_CACHE.with(|cell| {
      if let Ok(mut cache) = cell.try_borrow_mut() {
        cache.release_recording(delta, shard_owner, shard_delta);
      }
    });
  }

  /// Reconciles `self.charged` and `self.shard_charged` down to `self.body.capacity()` after
  /// popping empty slabs or shrinking a trailing slab, releasing the freed delta cleanly without
  /// underflow.
  fn reconcile_shrunk_capacity(&mut self) {
    let actual = self.body.capacity();
    let freed = self.charged.saturating_sub(actual);
    if freed == 0 {
      return;
    }
    let freed_shard = if self.shard_charged > 0 {
      let want_shard = u64::try_from(actual).unwrap_or(self.shard_charged);
      self.shard_charged.saturating_sub(want_shard)
    } else {
      0
    };
    self.charged = actual;
    self.shard_charged = self.shard_charged.saturating_sub(freed_shard);
    Self::release_delta(freed, self.shard_owner, freed_shard);
  }

  /// Drops empty trailing slabs and shrinks excess slack on any trailing slab (unconditionally
  /// when populated by [`Self::extend`], or whenever slack exceeds `slab_slack_bytes` on a prior
  /// pushed slab) before [`Self::push_slab`] seals it behind a new slab so zero interior slabs
  /// ever strand unused capacity.
  fn seal_tail_before_push(&mut self) {
    while self.body.pop_empty_tail() {}
    if let Some(last) = self.body.slabs.last_mut() {
      let max_dense = last.len().saturating_add(slab_slack_bytes(last.len()));
      if (self.tail_from_extend && last.capacity() > last.len()) || last.capacity() > max_dense {
        last.shrink_to_fit();
      }
    }
    self.tail_from_extend = false;
    self.reconcile_shrunk_capacity();
  }

  /// Reserves `delta` recording bytes from [`HG_BULK_CACHE`] and live `ShardBudget`.
  fn reserve_delta(&mut self, delta: usize, mode: GrowthMode) -> Option<u64> {
    let active = crate::state::current_owner();
    if self.shard_owner != active {
      self.shard_owner = active;
      self.shard_charged = 0;
    }
    HG_BULK_CACHE.with(|cell| {
      cell
        .try_borrow_mut()
        .ok()?
        .reserve_recording(delta, self.limit, mode)
    })
  }

  /// Grows the trailing slab to at least `tail_target` bytes under [`GrowthMode::Mandatory`].
  #[cfg(test)]
  fn try_grow_tail(&mut self, tail_target: usize) -> bool {
    self.try_grow_tail_with(tail_target, GrowthMode::Mandatory)
  }

  /// Whether the next write must open a fresh trailing slab (no slab yet, the trailing slab was
  /// pushed zero-copy and is therefore sealed, or the current unsealed extend tail reached
  /// `slab_cap`).
  fn needs_new_tail_slab(&self) -> bool {
    self
      .body
      .slabs
      .last()
      .is_none_or(|slab| !self.tail_from_extend || slab.len() >= self.body.slab_cap)
  }

  /// Plans whether a tail growth opens a new slab and computes its capacity delta, returning
  /// `None` if `self` is not recording or `desired_total > self.limit`.
  fn plan_tail_growth(&self, tail_target: usize) -> Option<(bool, usize)> {
    if self.state != RecorderState::Recording {
      return None;
    }
    let opened = self.needs_new_tail_slab();
    let prior_tail_cap = if opened {
      0
    } else {
      self.body.slabs.last().map_or(0, Vec::capacity)
    };
    let sealed_cap = self.body.capacity().saturating_sub(prior_tail_cap);
    let desired_total = sealed_cap.saturating_add(tail_target);
    (desired_total <= self.limit).then_some((opened, desired_total.saturating_sub(self.charged)))
  }

  /// Opens a fresh empty slab when `opened` and reserves exact room for `tail_target` bytes on the
  /// trailing slab, popping any newly opened slab if reservation fails.
  fn reserve_tail_slab(&mut self, opened: bool, tail_target: usize) -> bool {
    if opened && !self.body.open_empty_slab() {
      return false;
    }
    let reserved = self.body.slabs.last_mut().is_some_and(|slab| {
      slab
        .try_reserve_exact(tail_target.saturating_sub(slab.len()))
        .is_ok()
    });
    if !reserved && opened {
      let _ = self.body.pop_empty_tail();
    }
    reserved
  }

  /// Grows the trailing slab (opening a new slab when none is open, the trailing slab is a sealed
  /// zero-copy push, or the current extend slab is full) to at least `tail_target` bytes while
  /// charging exact capacity deltas against [`ShardBulkCache`] and live `ShardBudget`, failing
  /// fast on `desired_total > self.limit` BEFORE reserving or evicting and rolling back cleanly on
  /// any refusal so `self.body.capacity() <= self.charged` always holds.
  fn try_grow_tail_with(&mut self, tail_target: usize, mode: GrowthMode) -> bool {
    let Some((opened, delta)) = self.plan_tail_growth(tail_target) else {
      return false;
    };
    let Some(shard_delta) = self.reserve_delta(delta, mode) else {
      return false;
    };
    if !self.reserve_tail_slab(opened, tail_target) {
      Self::release_delta(delta, self.shard_owner, shard_delta);
      return false;
    }
    self.charged = self.charged.saturating_add(delta);
    self.shard_charged = self.shard_charged.saturating_add(shard_delta);
    let ok = self.reconcile_allocator_rounding(delta, shard_delta, mode);
    if ok {
      self.tail_from_extend = true;
    }
    ok
  }

  /// Charges any excess `Vec::capacity()` added by allocator rounding on the trailing slab past
  /// `self.charged`; if refused by `self.limit` or `ShardBudget`, frees or shrinks the uncharged
  /// capacity and rolls back the reservation before returning `false`.
  fn reconcile_allocator_rounding(
    &mut self,
    delta: usize,
    shard_delta: u64,
    mode: GrowthMode,
  ) -> bool {
    let actual = self.body.capacity();
    if actual <= self.charged {
      return true;
    }
    let extra = actual.saturating_sub(self.charged);
    if actual <= self.limit
      && let Some(extra_shard) = self.reserve_delta(extra, mode)
    {
      self.charged = actual;
      self.shard_charged = self.shard_charged.saturating_add(extra_shard);
      return true;
    }
    self.rollback_uncharged_growth(delta, shard_delta);
    false
  }

  /// Rolls back an uncharged allocator-rounded allocation on the trailing slab so zero uncharged
  /// capacity persists.
  fn rollback_uncharged_growth(&mut self, delta: usize, shard_delta: u64) {
    if self.body.is_empty() {
      let all_charged = self.charged;
      let all_shard = self.shard_charged;
      self.body = SlabBody::new(self.body.slab_cap);
      self.charged = 0;
      self.shard_charged = 0;
      self.tail_from_extend = false;
      Self::release_delta(all_charged, self.shard_owner, all_shard);
      return;
    }
    let prior_charged = self.charged.saturating_sub(delta);
    let sealed_cap = self.body.slabs.last().map_or(self.body.capacity(), |last| {
      self.body.capacity().saturating_sub(last.capacity())
    });
    let target_tail = prior_charged.saturating_sub(sealed_cap);
    if !self.body.pop_empty_tail()
      && let Some(last) = self.body.slabs.last_mut()
    {
      last.shrink_to(target_tail);
      if last.capacity() > target_tail {
        last.shrink_to_fit();
      }
    }
    let shrunk_cap = self.body.capacity();
    if shrunk_cap <= prior_charged {
      self.charged = prior_charged;
      self.shard_charged = self.shard_charged.saturating_sub(shard_delta);
      Self::release_delta(delta, self.shard_owner, shard_delta);
    } else if shrunk_cap > self.charged {
      let all_charged = self.charged;
      let all_shard = self.shard_charged;
      self.body = SlabBody::new(self.body.slab_cap);
      self.charged = 0;
      self.shard_charged = 0;
      self.tail_from_extend = false;
      self.state = RecorderState::Aborted;
      Self::release_delta(all_charged, self.shard_owner, all_shard);
    } else {
      self.reconcile_shrunk_capacity();
    }
  }

  /// Transitions an active recorder to [`RecorderState::Aborted`], counts a bulk-cache refusal,
  /// and returns `false` so a caller ignoring `extend`'s return value can never commit a
  /// truncated or gap-corrupted cache entry.
  fn abort_extend(&mut self) -> bool {
    if self.state == RecorderState::Recording {
      self.state = RecorderState::Aborted;
    }
    record_bulk_refused();
    false
  }

  /// Pre-sizes the first slab (capped at `slab_cap`) and slab directory once from a known stream
  /// payload hint (`Streaming::counted()` / `exact_wire_len()`), strictly bounded by `self.limit`
  /// and live `ShardBudget` without evicting live warm entries (LR-3).
  pub(crate) fn reserve_hint(&mut self, hint_bytes: usize) {
    if self.state != RecorderState::Recording
      || !self.body.is_empty()
      || hint_bytes == 0
      || hint_bytes > self.limit
      || current_epoch(self.key.repo_id) != self.key.epoch
    {
      return;
    }
    let slab_count = hint_bytes.div_ceil(self.body.slab_cap);
    if slab_count > 1 {
      let _ = self.body.slabs.try_reserve(slab_count);
      let _ = self.body.ends.try_reserve(slab_count);
    }
    let first_target = hint_bytes.min(self.body.slab_cap);
    if first_target > self.body.capacity() {
      let _ = self.try_grow_tail_with(first_target, GrowthMode::Speculative);
    }
  }

  /// Moves an owned `Vec<u8>` slab directly into this recorder with zero byte copies (W13.2-B),
  /// shrinking any unsealed trailing slab first and charging full `slab.capacity()` against
  /// `self.limit` and live `ShardBudget` (matching [`BulkSlot::charged`]). Empty slabs are
  /// accepted as a no-op; over-limit, over-budget, or epoch-stale slabs abort cleanly.
  pub(crate) fn push_slab(&mut self, slab: Vec<u8>) -> bool {
    if self.state != RecorderState::Recording {
      return self.abort_extend();
    }
    if slab.is_empty() {
      return true;
    }
    if current_epoch(self.key.repo_id) != self.key.epoch {
      return self.abort_extend();
    }
    self.seal_tail_before_push();
    let Some((next_len, delta)) = self.plan_push_slab_delta(&slab) else {
      return self.abort_extend();
    };
    let Some(shard_delta) = self.reserve_delta(delta, GrowthMode::Mandatory) else {
      return self.abort_extend();
    };
    if !self.body.push_non_empty_slab(slab, next_len) {
      Self::release_delta(delta, self.shard_owner, shard_delta);
      return self.abort_extend();
    }
    self.charged = self.charged.saturating_add(delta);
    self.shard_charged = self.shard_charged.saturating_add(shard_delta);
    record_bulk_zero_copy_slab();
    true
  }

  /// Validates checked length and capacity bounds for [`Self::push_slab`], returning
  /// `(next_total_len, capacity_delta_to_charge)` or `None` if `slab` exceeds `self.limit`.
  fn plan_push_slab_delta(&self, slab: &Vec<u8>) -> Option<(usize, usize)> {
    let next_len = self.body.total_len.checked_add(slab.len())?;
    let next_cap = self.body.capacity().checked_add(slab.capacity())?;
    if next_len > self.limit || next_cap > self.limit {
      return None;
    }
    Some((next_len, next_cap.saturating_sub(self.charged)))
  }

  /// Allocates a new trailing slab accepting at least `take` bytes within `self.limit`, trying
  /// speculative full-slab sizing only when continuing a filled `extend` stream (`tail_from_extend`
  /// with non-empty `slabs`) so initial and post-`push_slab` tails allocate exact `take` bytes
  /// without evicting live warm entries.
  fn ensure_new_slab_room(&mut self, body_cap: usize, take: usize) -> bool {
    let remaining = self.limit.saturating_sub(body_cap);
    if remaining < take {
      return false;
    }
    if self.tail_from_extend && !self.body.slabs.is_empty() {
      let target = self.body.slab_cap.min(remaining);
      if target > take && self.try_grow_tail_with(target, GrowthMode::Speculative) {
        return true;
      }
    }
    self.try_grow_tail_with(take, GrowthMode::Mandatory)
  }

  /// Grows the existing trailing slab to accept `take` more bytes within `self.limit` and
  /// `self.body.slab_cap`, using actual `sealed_cap` (never `total_len`) and trying speculative
  /// geometric doubling without evicting live warm entries before mandatory exact growth.
  fn ensure_existing_slab_room(&mut self, body_cap: usize, take: usize) -> bool {
    let Some(slab) = self.body.slabs.last() else {
      return false;
    };
    let need_cap = slab.len().saturating_add(take);
    if need_cap <= slab.capacity() {
      return true;
    }
    let sealed_cap = body_cap.saturating_sub(slab.capacity());
    let slab_max = self
      .limit
      .saturating_sub(sealed_cap)
      .min(self.body.slab_cap);
    if need_cap > slab_max {
      return false;
    }
    let target = slab
      .capacity()
      .saturating_mul(BULK_GROWTH_FACTOR)
      .max(need_cap)
      .min(slab_max);
    if target > need_cap && self.try_grow_tail_with(target, GrowthMode::Speculative) {
      return true;
    }
    self.try_grow_tail_with(need_cap, GrowthMode::Mandatory)
  }

  /// Ensures the trailing slab can accept at least `take` more bytes within `self.limit` and
  /// `self.body.slab_cap`, treating zero-copy-pushed slabs as sealed and opening a fresh tail slab
  /// sized at `take` after a push (or speculative `slab_cap` after a full `extend` slab) so
  /// multi-slab payloads perform zero full-payload copies (LR-3).
  fn ensure_tail_room(&mut self, take: usize) -> bool {
    let body_cap = self.body.capacity();
    if self.needs_new_tail_slab() {
      self.ensure_new_slab_room(body_cap, take)
    } else {
      self.ensure_existing_slab_room(body_cap, take)
    }
  }

  /// Bytes to append in the next [`Self::extend`] step: up to `slab_cap` when opening a fresh
  /// tail slab (empty, sealed post-`push_slab`, or full extend slab), or the remaining room in the
  /// current unsealed extend slab.
  fn next_extend_take(&self, remaining_len: usize) -> usize {
    if self.needs_new_tail_slab() {
      return remaining_len.min(self.body.slab_cap);
    }
    let avail = self
      .body
      .slabs
      .last()
      .map_or(0, |slab| self.body.slab_cap.saturating_sub(slab.len()));
    remaining_len.min(avail)
  }

  /// Appends `slice` across slabs while staying within `self.limit` and the shard's live
  /// budget; transitions to [`RecorderState::Aborted`], counts [`HG_BULK_CACHE_REFUSED`], and
  /// returns `false` if refused or if the repository epoch moved.
  pub(crate) fn extend(&mut self, mut slice: &[u8]) -> bool {
    if self.state != RecorderState::Recording {
      return self.abort_extend();
    }
    if slice.is_empty() {
      return true;
    }
    if current_epoch(self.key.repo_id) != self.key.epoch {
      return self.abort_extend();
    }
    let Some(needed) = self.body.total_len.checked_add(slice.len()) else {
      return self.abort_extend();
    };
    if needed > self.limit {
      return self.abort_extend();
    }
    while !slice.is_empty() {
      let take = self.next_extend_take(slice.len());
      if !self.ensure_tail_room(take) {
        return self.abort_extend();
      }
      let Some((head, rest)) = slice.split_at_checked(take) else {
        return self.abort_extend();
      };
      if !self.body.append_to_tail(head) {
        return self.abort_extend();
      }
      self.tail_from_extend = true;
      slice = rest;
    }
    true
  }

  /// Commits the recorded bulk payload into [`HG_BULK_CACHE`] (releasing its active-recorder slot
  /// and reconciling its budget charge); returns whether the payload was cached. Marks
  /// `self.state = RecorderState::Finished` and logs once if `HG_BULK_CACHE` is already borrowed
  /// so failures are counted exactly once without a duplicate `Drop` log/counter increment.
  pub(crate) fn finish(mut self) -> bool {
    let was_aborted = self.state == RecorderState::Aborted;
    let committed = HG_BULK_CACHE.with(|cell| {
      let Ok(mut cache) = cell.try_borrow_mut() else {
        return None;
      };
      self.state = RecorderState::Finished;
      let key = self.key.clone();
      let charges = (self.charged, self.shard_owner, self.shard_charged);
      self.charged = 0;
      self.shard_charged = 0;
      if was_aborted {
        cache.active_recorders.remove(&key);
        cache.release_recording(charges.0, charges.1, charges.2);
        record_bulk_refused();
        return Some(false);
      }
      let meta = (self.policy_version, self.media_type, self.limit);
      let body = core::mem::take(&mut self.body);
      Some(cache.commit_recorder(key, meta, body, charges))
    });
    match committed {
      Some(ok) => ok,
      None => {
        self.state = RecorderState::Finished;
        record_bulk_refused();
        slates_machine::log_line!(
          "slates-server: hg bulk recorder finish skipped because HG_BULK_CACHE is borrowed"
        );
        false
      }
    }
  }
}

impl Drop for BulkRecorder {
  fn drop(&mut self) {
    if self.state == RecorderState::Finished {
      return;
    }
    let released = HG_BULK_CACHE.with(|cell| {
      let Ok(mut cache) = cell.try_borrow_mut() else {
        return false;
      };
      self.state = RecorderState::Finished;
      let charged = self.charged;
      let shard_owner = self.shard_owner;
      let shard_charged = self.shard_charged;
      self.charged = 0;
      self.shard_charged = 0;
      cache.active_recorders.remove(&self.key);
      cache.release_recording(charged, shard_owner, shard_charged);
      true
    });
    if !released {
      record_bulk_refused();
      slates_machine::log_line!(
        "slates-server: hg bulk recorder drop skipped because HG_BULK_CACHE is borrowed"
      );
    }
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
    if offset > self.total_len {
      return Err(BulkLeaseError::OutOfBounds);
    }
    let end = offset.saturating_add(max_bytes).min(self.total_len);
    if offset == end {
      let (next, ()) = self.with_chunk_slice(offset, 0, |_| ())?;
      return Ok(next);
    }
    let mut pos = offset;
    while pos < end {
      let remaining = end.saturating_sub(pos);
      let (next, ()) = self.with_chunk_slice(pos, remaining, |slice| {
        out.extend_from_slice(slice);
      })?;
      if next <= pos {
        return Err(BulkLeaseError::OutOfBounds);
      }
      pos = next;
    }
    Ok(pos)
  }

  /// Borrows one contiguous slab slice starting at `offset` (up to `max_bytes`) directly to `emit`
  /// with zero copies, zero `memset`, and zero `unsafe`, returning `(next_offset, result)` for
  /// direct `writev`/`write_now` streaming on warm `hg_clone_stream` / `hg_clone_u` hits.
  pub(crate) fn with_chunk_slice<R>(
    &self,
    offset: usize,
    max_bytes: usize,
    emit: impl FnOnce(&[u8]) -> R,
  ) -> Result<(usize, R), BulkLeaseError> {
    HG_BULK_CACHE.with(|cell| {
      let Ok(cache) = cell.try_borrow() else {
        return Err(BulkLeaseError::CacheBusy);
      };
      let Some(slot) = cache.slots.get(&self.slot_id) else {
        return Err(BulkLeaseError::MissingSlot);
      };
      slot.body.with_slice(offset, max_bytes, emit)
    })
  }
}

impl Drop for BulkLease {
  fn drop(&mut self) {
    let slot_id = self.slot_id;
    let released = HG_BULK_CACHE.with(|cell| match cell.try_borrow_mut() {
      Ok(mut cache) => {
        cache.release(slot_id);
        true
      }
      Err(_) => false,
    });
    if !released {
      record_bulk_refused();
      slates_machine::log_line!(
        "slates-server: hg bulk lease drop skipped because HG_BULK_CACHE is borrowed"
      );
    }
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

/// Pre-validated handle into `HG_SMALL_CACHE` returned by [`check_small_fast`] for O(1) zero-copy
/// `writev` emission after dropping the request head borrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SmallFastHandle {
  pub(crate) slot: usize,
  pub(crate) repo_id: RepositoryId,
  pub(crate) cmd: WireCmd,
  pub(crate) epoch: u64,
  pub(crate) body_len: usize,
}

/// Outcome of checking a small wire-cache entry inside a single owner/off-owner `ShardState`
/// borrow before emitting the response outside the borrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmallFastCheck {
  /// Entry is fresh, policy-approved, and ready in `HG_SMALL_CACHE` for zero-copy emission.
  Ready {
    /// Pre-validated handle into `HG_SMALL_CACHE`.
    handle: SmallFastHandle,
    /// Whether this `capabilities` hit survived a revlog push on its policy-only epoch.
    post_push_cap_hit: bool,
  },
  /// Entry was stale against live owner state and its repository must be invalidated.
  Invalidate(RepositoryId),
  /// Cache miss, policy refusal, or non-v1 media type (fall back to full `HgSite` path).
  Miss,
}

/// Validates `key` in `HG_SMALL_CACHE` (populating from `SHARED_SMALL` on first off-owner hit)
/// against optional live owner `(repo_id, policy_version)` and cached `Right::Read` policy for
/// `principal`, returning an O(1) [`SmallFastHandle`] with zero heap allocations on steady hits.
pub(crate) fn check_small_fast(
  key: WireKeyRef<'_>,
  cap_bytes: usize,
  owner_live: Option<(RepositoryId, u64)>,
  principal: &Principal,
) -> SmallFastCheck {
  let cmd = key.cmd;
  with_small_fast_slot(key, cap_bytes, |cache, slot| {
    let Some(node) = cache.nodes.get(slot).and_then(Option::as_ref) else {
      return SmallFastCheck::Miss;
    };
    let (repo_id, policy_version, media_type, epoch, data_epoch, body_len) = (
      node.entry.repo_id,
      node.entry.policy_version,
      node.entry.media_type,
      node.entry.epoch,
      node.entry.data_epoch,
      node.entry.body.len(),
    );
    if let Some((live_id, live_policy_ver)) = owner_live
      && (repo_id != live_id || policy_version != live_policy_ver)
    {
      return SmallFastCheck::Invalidate(repo_id);
    }
    if media_type != slates_hg::http::MEDIA_TYPE_V1 {
      return SmallFastCheck::Miss;
    }
    match cache.reaches_read_slot(slot, principal, cap_bytes) {
      Some(true) => SmallFastCheck::Ready {
        handle: SmallFastHandle {
          slot,
          repo_id,
          cmd,
          epoch,
          body_len,
        },
        post_push_cap_hit: cmd == WireCmd::Capabilities && current_epoch(repo_id) != data_epoch,
      },
      _ => SmallFastCheck::Miss,
    }
  })
  .unwrap_or(SmallFastCheck::Miss)
}

/// Borrows the pre-rendered wire body slice of `handle` directly from `HG_SMALL_CACHE` in O(1)
/// (zero hash lookup, zero heap allocations, zero copies).
pub(crate) fn with_small_slot_body<R>(
  handle: SmallFastHandle,
  emit: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
  HG_SMALL_CACHE.with(|cell| {
    let cache = cell.try_borrow().ok()?;
    let node = cache.nodes.get(handle.slot).and_then(Option::as_ref)?;
    if node.entry.repo_id != handle.repo_id
      || node.key.cmd != handle.cmd
      || node.entry.epoch != handle.epoch
      || node.entry.body.len() != handle.body_len
      || epoch_for_cmd(handle.cmd, node.entry.repo_id) != node.entry.epoch
    {
      return None;
    }
    Some(emit(node.entry.body.as_slice()))
  })
}

/// Zero-allocation borrowed lookup into `HG_SMALL_CACHE` (and `SHARED_SMALL` with bounded local
/// caching on off-owner shards): invokes `f(&mut ShardSmallCache, slot)` directly while borrowing
/// the cache in-place, eliminating `WireKey`, `RepositoryRecord`, and payload `Vec<u8>` allocations
/// on warm keep-alive hits while permitting exact byte-cap accounting on verdict inserts. Off-owner
/// cached copies track their `(slot_idx, seqlock_seq)` in `SHARED_SMALL` so shared-set evictions
/// invalidate them immediately.
fn with_small_fast_slot<R>(
  key: WireKeyRef<'_>,
  cap_bytes: usize,
  f: impl FnOnce(&mut ShardSmallCache, usize) -> R,
) -> Option<R> {
  let key_like: &dyn WireKeyLike = &key;
  let mut f = Some(f);
  let local = HG_SMALL_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    if cache.index.is_empty() {
      return None;
    }
    let slot = cache.get_slot_mut(key_like)?;
    f.take().map(|cb| cb(&mut cache, slot))
  });
  if local.is_some() {
    return local;
  }
  let hit = lookup_shared_small_with_origin(key_like)?;
  let owned_key = key.to_owned_key();
  let repo_id = hit.repository.id;
  let mut entry = SmallEntry::new(
    &owned_key,
    repo_id,
    hit.epoch,
    hit.repository,
    hit.media_type,
    hit.body,
  );
  entry.data_epoch = hit.data_epoch;
  HG_SMALL_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    let (stored, _) = cache.insert(
      owned_key,
      entry,
      cap_bytes,
      false,
      Some((hit.slot_idx, hit.seq)),
    );
    if !stored {
      return None;
    }
    let slot = cache.get_slot_mut(key_like)?;
    f.take().map(|cb| cb(&mut cache, slot))
  })
}

/// Restores `key` into [`SHARED_SMALL`] from this owner shard's local [`HG_SMALL_CACHE`] when a
/// share-eligible entry was evicted by set-associative pressure. Zero heap allocations and zero
/// shared writes when the entry is already present in [`SHARED_SMALL`].
pub(crate) fn ensure_shared_small(key: &WireKey) {
  ensure_shared_small_like(key);
}

/// Zero-allocation borrowed-key counterpart to [`ensure_shared_small`].
pub(crate) fn ensure_shared_small_ref(key: WireKeyRef<'_>) {
  ensure_shared_small_like(&key);
}

/// Shared implementation of [`ensure_shared_small`] and [`ensure_shared_small_ref`].
fn ensure_shared_small_like(key: &dyn WireKeyLike) {
  let missing = HG_SMALL_CACHE.with(|cell| {
    let cache = cell.try_borrow().ok()?;
    if cache.index.is_empty() {
      return None;
    }
    cache.missing_shared_entry(key)
  });
  let Some((owned_key, entry)) = missing else {
    return;
  };
  if publish_shared_small(&owned_key, &entry) == SharedPublish::Oversized {
    HG_SMALL_CACHE.with(|cell| {
      if let Ok(mut cache) = cell.try_borrow_mut() {
        cache.mark_unshareable(&owned_key);
      }
    });
  }
}

/// Inserts `(key, entry)` into this shard's small wire cache and, when share-eligible and either
/// newly stored or missing from [`SHARED_SMALL`] (e.g. after set-associative eviction), publishes
/// one copy into [`SHARED_SMALL`] synchronously with zero `Control::Spawn` fan-out.
///
/// For `WireCmd::Capabilities`, verifies `entry.epoch == current_epoch(repo_id)` before
/// re-stamping `entry.epoch` onto [`POLICY_EPOCHS`] (retaining `entry.data_epoch`) so subsequent
/// revlog-only pushes preserve cached `capabilities` across all shards.
///
/// Whether it was stored: not where its epoch moved on since it was made, or the cache has no room.
pub(crate) fn publish_small(
  key: WireKey,
  mut entry: SmallEntry,
  cap_bytes: usize,
  max_shared_bytes: usize,
) -> bool {
  if current_epoch(entry.repo_id) != entry.epoch {
    return false;
  }
  entry.data_epoch = entry.epoch;
  if key.cmd == WireCmd::Capabilities {
    entry.epoch = current_policy_epoch(entry.repo_id);
  }
  let share_eligible =
    entry.bytes <= max_shared_bytes && entry.media_type == slates_hg::http::MEDIA_TYPE_V1;
  let shared_payload = share_eligible.then(|| (key.clone(), entry.clone()));
  let (stored, newly_stored) = HG_SMALL_CACHE.with(|cell| {
    cell.try_borrow_mut().ok().map_or((false, false), |mut c| {
      c.insert(key, entry, cap_bytes, share_eligible, None)
    })
  });
  if !stored {
    return false;
  }
  if let Some((shared_key, shared_entry)) = shared_payload
    && (newly_stored
      || !has_shared_small(
        &shared_key,
        shared_entry.repo_id,
        shared_entry.epoch,
        shared_entry.policy_version,
      ))
    && publish_shared_small(&shared_key, &shared_entry) == SharedPublish::Oversized
  {
    HG_SMALL_CACHE.with(|cell| {
      if let Ok(mut cache) = cell.try_borrow_mut() {
        cache.mark_unshareable(&shared_key);
      }
    });
  }
  true
}

/// Starts a budgeted [`BulkRecorder`] for `key` on this owner shard when no other concurrent
/// stream is already recording `key` (at `key.epoch`) and `cap_bytes > 0`.
pub(crate) fn begin_bulk_recorder(
  key: BulkKey,
  policy_version: u64,
  media_type: &'static [u8],
  cap_bytes: usize,
) -> Option<BulkRecorder> {
  if cap_bytes == 0 || current_epoch(key.repo_id) != key.epoch {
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
    policy_version,
    media_type,
    body: SlabBody::new(bulk_slab_bytes()),
    limit: cap_bytes,
    charged: 0,
    shard_owner: crate::state::current_owner(),
    shard_charged: 0,
    tail_from_extend: false,
    state: RecorderState::Recording,
    _not_send: PhantomData,
  })
}

/// Leases a pinned bulk clone payload matching `(key, policy_version)` on this owner shard.
pub(crate) fn lease_bulk(key: &BulkKey, policy_version: u64) -> Option<BulkLease> {
  HG_BULK_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    let (slot_id, media_type, total_len) = cache.lease(key, policy_version)?;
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
  policy_version: u64,
  media_type: &'static [u8],
  body: Vec<u8>,
  cap_bytes: usize,
) -> bool {
  let ok = HG_BULK_CACHE.with(|cell| {
    cell
      .try_borrow_mut()
      .ok()
      .is_some_and(|mut c| c.insert(key, policy_version, media_type, body, cap_bytes))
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
    c.owner = None;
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
      epoch,
      kind: BulkKind::StreamOut,
      variant: b"v1".to_vec(),
    };
    let payload_a: Vec<u8> = (0..300usize)
      .map(|n| u8::try_from(n % 251).unwrap_or(0))
      .collect();
    assert!(insert_bulk(
      bk1.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      payload_a.clone(),
      bulk_cap,
    ));
    let lease_a = lease_bulk(&bk1, 1).expect("active bulk lease on A");
    invalidate_repo(repo_id);
    let new_epoch = current_epoch(repo_id);
    let bk2 = BulkKey {
      namespace: 0xca9e_u64,
      repo_id,
      epoch: new_epoch,
      kind: BulkKind::FullBundle2,
      variant: b"v2".to_vec(),
    };
    let bk1_new = BulkKey {
      epoch: new_epoch,
      ..bk1.clone()
    };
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
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      vec![b'B'; 300],
      bulk_cap,
    );
    let refused_before = super::hg_bulk_cache_refused();
    let oversized = insert_bulk(
      bk1_new.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      vec![b'Z'; bulk_cap.saturating_add(1)],
      bulk_cap,
    );
    assert_eq!(
      (
        lease_bulk(&bk1, 1).is_none(),
        lease_bulk(&bk1_new, 1).is_none(),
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
    let _ = cache.insert(key, entry, usize::MAX, true, None);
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
    let (inserted_b, _) = cache.insert(key_b.clone(), entry_b, usize::MAX, true, None);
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
    let (heavy_accepted, _) = cache.insert(heavy_key, heavy_entry, tight_cap, true, None);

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
      epoch,
      kind: BulkKind::StreamOut,
      variant: b"err-check".to_vec(),
    };
    let payload = b"0123456789abcdef".to_vec();
    assert!(insert_bulk(
      key.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V1,
      payload.clone(),
      4096,
    ));
    let lease = lease_bulk(&key, 1).expect("lease succeeds");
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
      epoch,
      kind: BulkKind::FullBundle2,
      variant: b"clone".to_vec(),
    };
    let cap = 256;
    set_bulk_cap_for_test(Some(cap));
    let dedup_before = super::hg_bulk_cache_dedup_skipped();
    let refused_before = super::hg_bulk_cache_refused();

    let mut rec1 = super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V1, cap)
      .expect("first recorder claims key");
    let dup_none =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V1, cap).is_none();
    let dedup_moved = super::hg_bulk_cache_dedup_skipped() > dedup_before;
    let first_ok = rec1.extend(&[b'A'; 128]);
    let rec_bytes_mid = super::bulk_recording_bytes_for_test();
    let overflow_ok = rec1.extend(&[b'B'; 200]);
    let refused_moved = super::hg_bulk_cache_refused() > refused_before;
    drop(rec1);
    let rec_bytes_after_drop = super::bulk_recording_bytes_for_test();

    let mut rec2 = super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V1, cap)
      .expect("key unlocked after previous recorder dropped");
    let committed = rec2.extend(b"hello-") && rec2.extend(b"recorded-bundle2") && rec2.finish();
    let rec_bytes_after_commit = super::bulk_recording_bytes_for_test();
    let lease = lease_bulk(&key, 1).expect("committed recorder payload is leaseable");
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

  /// Reads from `stream` until `needle` appears in the buffer and returns all bytes read.
  fn read_until_bytes(stream: &mut TcpStream, needle: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    while !buf.windows(needle.len()).any(|w| w == needle) {
      let n = stream.read(&mut chunk).expect("read from loopback socket");
      assert!(n > 0, "socket closed before {:?}: {:?}", needle, buf);
      buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
    buf
  }

  /// Probes off-owner shard 0's `decide_cached_proven` for `path_and_query` as `(principal, token)`.
  fn probe_off_owner_get(
    daemon: &Daemon,
    name: &str,
    path_and_query: &str,
    principal: Principal,
    token: &str,
  ) -> Option<u16> {
    let name_owned = name.to_owned();
    let req = format!(
      "GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\r\n"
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
        let status = site
          .decide_cached_proven(&parse_head(req.as_bytes()), &proven)
          .map(|decided| match decided.answer {
            Answer::Serve { .. } => 200u16,
            Answer::Refuse { status, .. } | Answer::RefuseWithBody { status, .. } => status.code,
            Answer::Move { .. } => 307u16,
          });
        let _ = tx.send(status);
      })
      .expect("spawn off-owner get probe");
      let _ = slates_rt::futures::detach(task);
    });
    rx.recv_timeout(IO_TIMEOUT)
      .expect("off-owner get probe result")
  }

  /// A-953 R3 (POST `batch` stale-permission-record race): do start a `POST ?cmd=batch` carrying
  /// `Expect: 100-continue` for a cacheable read-only batch (`cmds=heads+;capabilities+`) as a
  /// principal currently granted `Read`, wait for `100 Continue` (proving `answer_with_principal`
  /// snapshotted policy v1), execute live `SetRepositoryPolicy` revoking that principal (advancing
  /// policy to v2 and bumping the repo epoch), then send the POST body to trigger `finish_batch`.
  /// Expect the pre-revoke `RepositoryRecord` NEVER to be published under the post-revoke epoch,
  /// so off-owner shard 0 misses `SHARED_SMALL` and every subsequent HTTP request by the revoked
  /// principal gets `403`.
  #[test]
  fn post_batch_does_not_cache_stale_policy_after_live_revoke() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"acl-race\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    set_repo_policy(
      &daemon,
      &name,
      0,
      vec![stranger_read_rule(
        slates_ipc::protocol::PolicyEffect::Allow,
      )],
    );

    let batch_body = b"cmds=heads+%3Bcapabilities+";
    let mut stream = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
      .expect("connect loopback http edge");
    stream
      .set_read_timeout(Some(IO_TIMEOUT))
      .expect("read timeout");
    stream
      .set_write_timeout(Some(IO_TIMEOUT))
      .expect("write timeout");
    let head = format!(
      "POST /{name}?cmd=batch HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
       Authorization: Bearer {STRANGER_TOKEN}\r\nExpect: 100-continue\r\n\
       Accept: application/mercurial-0.1\r\nX-HgArgs-Post: {}\r\nContent-Length: {}\r\n\r\n",
      batch_body.len(),
      batch_body.len(),
    );
    stream.write_all(head.as_bytes()).expect("write post head");
    let interim = read_until_bytes(&mut stream, b"\r\n\r\n");
    assert!(
      interim.starts_with(b"HTTP/1.1 100 "),
      "expected 100 Continue after decide, got {:?}",
      String::from_utf8_lossy(&interim)
    );

    // Revoke stranger between decide (policy v1 snapshot) and body completion (`finish_batch`).
    set_repo_policy(
      &daemon,
      &name,
      1,
      vec![stranger_read_rule(slates_ipc::protocol::PolicyEffect::Deny)],
    );

    stream.write_all(batch_body).expect("write post batch body");
    let mut post_resp = Vec::new();
    stream
      .read_to_end(&mut post_resp)
      .expect("read post batch response");
    let (post_status, _, _) = parse_http_response(&post_resp);
    assert_eq!(post_status, 200, "in-flight pre-revoke POST finished");

    let get_query = format!("/{name}?cmd=batch&cmds=heads+%3Bcapabilities+");
    let off_owner = probe_off_owner_get(
      &daemon,
      &name,
      &get_query,
      stranger_principal(),
      STRANGER_TOKEN,
    );
    let mut statuses = Vec::new();
    for _ in 0..8u32 {
      statuses.push(hg_get(port, &get_query, Some(STRANGER_TOKEN), &[]).0);
    }
    daemon.stop();
    assert_eq!(
      off_owner, None,
      "stale pre-revoke policy must NEVER be cached under post-revoke epoch (got off-owner {off_owner:?})"
    );
    assert!(
      statuses.iter().all(|&code| code == 403),
      "revoked principal must receive 403 on every subsequent GET batch, got {statuses:?}"
    );
  }

  /// Evicts `target_key` from `SHARED_SMALL` by publishing `SHARED_WAYS` distinct live keys into
  /// its exact 4-way set, without touching any shard's local `HG_SMALL_CACHE`.
  fn evict_key_from_shared_set(target_key: &WireKey, namespace: u64) {
    let sets = super::SHARED_SMALL
      .get()
      .expect("SHARED_SMALL initialized before eviction")
      .sets;
    let set = super::shared_set_start(super::shared_key_hash(target_key), sets);
    let mut evicted = 0usize;
    let mut serial = 0u32;
    while evicted < super::SHARED_WAYS && serial < 2_000_000 {
      serial = serial.saturating_add(1);
      let other_name = format!("r3-evict/other-{serial}");
      let other_key = WireKey {
        namespace,
        repo_name: other_name.clone(),
        cmd: WireCmd::Heads,
        args: Vec::new(),
      };
      if super::shared_set_start(super::shared_key_hash(&other_key), sets) != set {
        continue;
      }
      let mut bytes = [0x7b; 16];
      bytes[12..16].copy_from_slice(&serial.to_be_bytes());
      let other_id = RepositoryId { bytes };
      let other_entry = SmallEntry::new(
        &other_key,
        other_id,
        current_epoch(other_id),
        test_record(other_id, &other_name),
        slates_hg::http::MEDIA_TYPE_V1,
        b"evictor\n".to_vec(),
      );
      let _ = super::publish_shared_small(&other_key, &other_entry);
      evicted = evicted.saturating_add(1);
    }
    assert_eq!(evicted, super::SHARED_WAYS, "filled all ways of target set");
  }

  /// A-953 R3 (evicted `SHARED_SMALL` republish on owner local hit): do warm a repository's
  /// `heads` reply on a two-shard daemon, evict its shared copy from `SHARED_SMALL` via
  /// set-associative pressure while keeping the owner's local `HG_SMALL_CACHE` intact, confirm
  /// off-owner shard 0 misses, serve one owner local hit, and expect `SHARED_SMALL` to be
  /// restored so subsequent off-owner shard 0 requests hit directly without `Answer::Move`.
  #[test]
  fn evicted_shared_small_entry_is_restored_by_owner_local_hit() {
    let (daemon, port, name) = start_daemon();
    let made = history_of(&[("c0", "a.txt", b"shared-restore\n", None, "default")]);
    hg_unbundle_post(port, &name, &history_bundle(&made, &[0]));
    let expected_body = format!("{}\n", crate::verbs::hex_of(&made[0].node)).into_bytes();

    let warm = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!((warm.0, warm.2), (200, expected_body.clone()));
    let _repo_id = wait_off_owner_warm(&daemon, &name);
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      Some(expected_body.clone())
    );

    let ns = crate::daemon::observe_at(&daemon, REPO_PARTITION, |state| {
      super::daemon_namespace(state)
    });
    let key = WireKey {
      namespace: ns,
      repo_name: name.clone(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    evict_key_from_shared_set(&key, ns);
    assert_eq!(
      probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN),
      None,
      "evicted key must miss on off-owner shard 0 before owner local hit"
    );

    let misses_before = daemon_counter_sum(&daemon, super::HG_WIRE_CACHE_MISSES);
    let hits_before = daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS);
    let owner_hit = hg_get(port, &format!("/{name}?cmd=heads"), Some(OWNER_TOKEN), &[]);
    assert_eq!((owner_hit.0, owner_hit.2), (200, expected_body.clone()));
    let misses_after = daemon_counter_sum(&daemon, super::HG_WIRE_CACHE_MISSES);
    let hits_after = daemon_counter_sum(&daemon, HG_WIRE_CACHE_HITS);

    let off_owner_restored = probe_off_owner_heads(&daemon, &name, owner_principal(), OWNER_TOKEN);
    assert_eq!(
      (
        misses_after,
        hits_after > hits_before,
        off_owner_restored == Some(expected_body)
      ),
      (misses_before, true, true),
      "owner GET local hit must restore evicted SHARED_SMALL copy without re-rendering from store"
    );

    assert_post_batch_local_hit_restores_shared(&daemon, port, &name, ns);
    daemon.stop();
  }

  /// Exercises `HgExchange::try_local_small_hit` (via `POST ?cmd=batch`) and `publish_small`
  /// refresh restoration after `SHARED_SMALL` eviction.
  fn assert_post_batch_local_hit_restores_shared(daemon: &Daemon, port: u16, name: &str, ns: u64) {
    let batch_body = b"cmds=heads+%3Bbranchmap+";
    let post_req = format!(
      "POST /{name}?cmd=batch HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
       Authorization: Bearer {OWNER_TOKEN}\r\nAccept: application/mercurial-0.1\r\n\
       X-HgArgs-Post: {}\r\nContent-Length: {}\r\n\r\n{}",
      batch_body.len(),
      batch_body.len(),
      core::str::from_utf8(batch_body).expect("utf8 batch body"),
    );
    let first = http_exchange(port, post_req.as_bytes());
    assert_eq!(first.0, 200);
    let batch_key = WireKey {
      namespace: ns,
      repo_name: name.to_owned(),
      cmd: WireCmd::Batch,
      args: b"heads ;branchmap ".to_vec(),
    };
    let get_query = format!("/{name}?cmd=batch&cmds=heads+%3Bbranchmap+");
    assert_eq!(
      probe_off_owner_get(daemon, name, &get_query, owner_principal(), OWNER_TOKEN),
      Some(200),
      "POST batch must populate SHARED_SMALL initially"
    );
    evict_key_from_shared_set(&batch_key, ns);
    assert_eq!(
      probe_off_owner_get(daemon, name, &get_query, owner_principal(), OWNER_TOKEN),
      None,
      "evicted batch key must miss off-owner before owner POST local hit"
    );
    let second = http_exchange(port, post_req.as_bytes());
    assert_eq!((second.0, second.2), (200, first.2));
    assert_eq!(
      probe_off_owner_get(daemon, name, &get_query, owner_principal(), OWNER_TOKEN),
      Some(200),
      "owner POST batch local hit (try_local_small_hit) must restore evicted SHARED_SMALL copy"
    );
  }

  /// A-953 R3 (`epoch_slot` mixes bytes 12–14 / counter bits 8–31 and host bytes 0–2): do mint
  /// 1,024 `RepositoryId`s on one host and partition whose per-host counters step by 256 (varying
  /// bytes 12–14) and 1,024 ids varying creator-host bytes 0–2. Expect both families to spread
  /// across > 500 of the 1,024 `REPO_EPOCHS` slots (the prior hash collapsed all 1,024 to 1 slot).
  #[test]
  fn epoch_slot_spreads_256_spaced_counters_and_high_host_bytes() {
    let mut counter_slots = std::collections::BTreeSet::new();
    let mut host_slots = std::collections::BTreeSet::new();
    for k in 0..1024u64 {
      let mut bytes = [0u8; 16];
      bytes[..8].copy_from_slice(&2u64.to_be_bytes());
      bytes[8..10].copy_from_slice(&1u16.to_be_bytes());
      let counter = 5u64.saturating_add(k.saturating_mul(256));
      let counter_be = counter.to_be_bytes();
      bytes[10..16].copy_from_slice(&counter_be[2..8]);
      counter_slots.insert(super::epoch_slot(RepositoryId { bytes }));

      let mut host_bytes = [0u8; 16];
      let shifted_host = k << 40;
      host_bytes[..8].copy_from_slice(&shifted_host.to_be_bytes());
      host_bytes[8..].copy_from_slice(&0x0001_0000_0000_0005_u64.to_be_bytes());
      host_slots.insert(super::epoch_slot(RepositoryId { bytes: host_bytes }));
    }
    assert!(
      counter_slots.len() > 500,
      "1,024 256-spaced same-host counters must spread across > 500 slots, got {}",
      counter_slots.len()
    );
    assert!(
      host_slots.len() > 500,
      "1,024 ids varying top host bytes 0..2 must spread across > 500 slots, got {}",
      host_slots.len()
    );
  }

  /// A-953 R3 (`BulkKey` carries repo `epoch` + `BulkRecorder::finish` borrow order): do keep an
  /// active `BulkRecorder` open at pre-push epoch `E1`, invalidate the repository to advance to
  /// `E2`, and immediately start and complete a fresh recorder for the same clone variant at `E2`.
  /// Expect the post-push recorder NOT to be dedup-blocked by the stale `E1` recorder and to serve
  /// exact bytes via `lease_bulk`. Also confirm a busy `HG_BULK_CACHE` borrow during `finish()`
  /// counts a refusal instead of silently claiming success.
  #[test]
  fn bulk_key_epoch_unblocks_post_push_recorder_and_finish_checks_borrow() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x9a; 16] };
    let epoch1 = current_epoch(repo_id);
    let key1 = BulkKey {
      namespace: 0x0e90_c001,
      repo_id,
      epoch: epoch1,
      kind: BulkKind::Stream2,
      variant: b"stream=1".to_vec(),
    };
    let mut rec1 = super::begin_bulk_recorder(key1, 1, slates_hg::http::MEDIA_TYPE_V1, 1024)
      .expect("pre-push recorder starts");
    assert!(rec1.extend(b"old-stream-prefix"));

    // Push advances epoch while `rec1` is still held open by a slow client.
    invalidate_repo(repo_id);
    let epoch2 = current_epoch(repo_id);
    assert_ne!(epoch2, epoch1);
    let key2 = BulkKey {
      namespace: 0x0e90_c001,
      repo_id,
      epoch: epoch2,
      kind: BulkKind::Stream2,
      variant: b"stream=1".to_vec(),
    };
    let mut rec2 =
      super::begin_bulk_recorder(key2.clone(), 1, slates_hg::http::MEDIA_TYPE_V1, 1024)
        .expect("post-push recorder must NOT be blocked by stale pre-push recorder");
    assert!(rec2.extend(b"fresh-after-push") && rec2.finish());

    let lease = lease_bulk(&key2, 1).expect("post-push payload leaseable immediately");
    let mut out = Vec::new();
    assert_eq!(lease.copy_chunk(0, lease.total_len(), &mut out), Ok(16));
    assert_eq!(out, b"fresh-after-push");
    drop(lease);
    // Stale pre-push recorder sees moved epoch on next chunk and rolls back cleanly on drop.
    assert!(!rec1.extend(b"more-old-bytes"));
    drop(rec1);

    // Busy-borrow check on `BulkRecorder::finish`: counts refusal instead of silent drop.
    let key3 = BulkKey {
      namespace: 0x0e90_c001,
      repo_id,
      epoch: epoch2,
      kind: BulkKind::FullBundle2,
      variant: b"busy-finish".to_vec(),
    };
    let rec3 = super::begin_bulk_recorder(key3, 1, slates_hg::http::MEDIA_TYPE_V1, 1024)
      .expect("recorder starts");
    let refused_before = super::hg_bulk_cache_refused();
    let finish_ok = super::HG_BULK_CACHE.with(|cell| {
      let _busy = cell.borrow_mut();
      rec3.finish()
    });
    assert!(!finish_ok);
    assert_eq!(
      super::hg_bulk_cache_refused(),
      refused_before.saturating_add(1),
      "busy borrow on BulkRecorder::finish must be counted exactly once (no Drop double-count)"
    );
    clear_local_for_test();
  }

  /// A-953 R3 (`derive_shared_sets` derived from hardware geometry with zero magic constants): do
  /// evaluate `derive_shared_sets` across constrained container, 4-core CI, 18-core workstation,
  /// and 128-core server profiles. Expect monotonic scaling bounded by effective RAM and
  /// `MAX_SHARDS`.
  #[test]
  fn derived_shared_sets_scales_with_host_cpus_and_bounds_by_effective_memory() {
    let tiny = super::derive_shared_sets(4, 64 << 20);
    let ci = super::derive_shared_sets(4, 7 << 30);
    let m5 = super::derive_shared_sets(18, 128 << 30);
    let big = super::derive_shared_sets(512, 1 << 40);
    assert_eq!(
      (tiny, ci, m5, big),
      (2, 16, 72, slates_rt::registry::MAX_SHARDS)
    );
  }

  /// Builds a synthetic open-read Mercurial `RepositoryRecord` for local cache budget tests.
  fn open_read_record(repo_id: RepositoryId, name: &str) -> RepositoryRecord {
    use slates_db::catalog::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
    RepositoryRecord {
      index_bits: 0,
      id: repo_id,
      name: name.to_owned(),
      tool: VcsTool::Mercurial,
      format: ObjectFormat::Sha1,
      default_branch: None,
      owner: Principal::Uid {
        host: HostId(0),
        uid: OWNER,
      },
      policy: RepositoryPolicy {
        version: 1,
        rules: vec![PolicyRule {
          names: PolicyNames::Branches,
          pattern: "*".to_owned(),
          right: PolicyRight::Read,
          effect: PolicyEffect::Allow,
          who: PolicyWho::Anyone,
        }],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    }
  }

  /// Builds a synthetic Windows `Principal::Sid` carrying `len` repeated digits `digit`.
  fn synthetic_hg_sid(digit: char, len: usize) -> Principal {
    Principal::Sid {
      host: HostId(1),
      sid: format!("S-1-5-21-{}", digit.to_string().repeat(len)),
    }
  }

  /// Publishes two open-read small entries under a tight derived `cap` and returns `(cap, key2_ref)`.
  fn seed_two_small_entries_for_sid_budget(
    ns: u64,
    repo_id: RepositoryId,
  ) -> (usize, super::WireKeyRef<'static>) {
    let epoch = current_epoch(repo_id);
    let key1 = WireKey {
      namespace: ns,
      repo_name: "sid-repo-1".to_owned(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    let key2 = WireKey {
      namespace: ns,
      repo_name: "sid-repo-2".to_owned(),
      cmd: WireCmd::Heads,
      args: Vec::new(),
    };
    let e1 = SmallEntry::new(
      &key1,
      repo_id,
      epoch,
      open_read_record(repo_id, "sid-repo-1"),
      slates_hg::http::MEDIA_TYPE_V1,
      b"0000\n".to_vec(),
    );
    let e2 = SmallEntry::new(
      &key2,
      repo_id,
      epoch,
      open_read_record(repo_id, "sid-repo-2"),
      slates_hg::http::MEDIA_TYPE_V1,
      b"1111\n".to_vec(),
    );
    let cap = e1
      .bytes
      .saturating_add(e2.bytes)
      .saturating_add(core::mem::size_of::<(Principal, bool)>().saturating_mul(2))
      .saturating_add(512);
    publish_small(key1, e1, cap, 0);
    publish_small(key2, e2, cap, 0);
    let key2_ref = super::WireKeyRef {
      namespace: ns,
      repo_name: "sid-repo-2",
      cmd: WireCmd::Heads,
      args: b"",
    };
    (cap, key2_ref)
  }

  /// Asserts `check_small_fast` returns `Ready` and leaves `small_used_bytes_for_test() <= cap`.
  fn assert_small_fast_ready_within_cap(
    key: super::WireKeyRef<'_>,
    cap: usize,
    principal: &Principal,
  ) -> usize {
    assert!(matches!(
      super::check_small_fast(key, cap, None, principal),
      super::SmallFastCheck::Ready { .. }
    ));
    let used = small_used_bytes_for_test();
    assert!(used <= cap, "used_bytes {used} must stay <= cap {cap}");
    used
  }

  /// R1 P3 (`SmallEntry::read_verdicts` byte-budget accounting, including Windows `Principal::Sid`):
  /// Do: insert two small entries under a tight `cap_bytes`, evaluate `check_small_fast` with
  /// Windows `Principal::Sid` strings (medium, eviction-triggering, and oversized `> cap_bytes`),
  /// then invalidate the repository.
  /// Expect: `small_used_bytes_for_test()` grows by `read_verdicts` capacity + `sid.capacity()`,
  /// never exceeds `cap_bytes`, still answers live policy verdicts for oversized SIDs without
  /// caching them, and returns to `0` after repository eviction.
  #[test]
  fn small_read_verdicts_charge_and_bound_shard_cache_bytes_including_windows_sids() {
    clear_local_for_test();
    set_small_cap_for_test(None);
    let repo_id = RepositoryId { bytes: [0x51; 16] };
    let (cap, key2_ref) = seed_two_small_entries_for_sid_budget(0x51d0_cafe_u64, repo_id);
    let used_before = small_used_bytes_for_test();

    let sid1 = synthetic_hg_sid('1', 256);
    let used_after_sid1 = assert_small_fast_ready_within_cap(key2_ref, cap, &sid1);
    assert!(used_after_sid1 >= used_before.saturating_add(256));
    assert_eq!(
      assert_small_fast_ready_within_cap(key2_ref, cap, &sid1),
      used_after_sid1
    );

    let sid2 = synthetic_hg_sid('2', 400);
    let _ = assert_small_fast_ready_within_cap(key2_ref, cap, &sid2);

    let huge_sid = synthetic_hg_sid('9', cap.saturating_add(64));
    let _ = assert_small_fast_ready_within_cap(key2_ref, cap, &huge_sid);

    invalidate_repo(repo_id);
    assert_eq!(small_used_bytes_for_test(), 0);
    clear_local_for_test();
  }

  /// W12-A2 `BulkRecorder::reserve_hint`: Do: start a `BulkRecorder` bounded by `cap`, hint an
  /// oversized value (`> cap`), then hint a valid stream size (`4096`), write the payload, finish,
  /// and verify the leased payload and budget release on invalidation. Expect: oversized hint is
  /// ignored, valid hint pre-sizes `body.capacity() >= 4096` once with exact `charged` accounting,
  /// and invalidation returns `bulk_used_bytes_for_test()` to `0`.
  #[test]
  fn bulk_recorder_reserve_hint_presizes_within_limit_and_budget() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x62; 16] };
    let key = super::BulkKey {
      namespace: 0x6200,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"stream2-hint".to_vec(),
    };
    let cap = 8192usize;
    let mut recorder =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    recorder.reserve_hint(cap.saturating_add(1024));
    assert_eq!(recorder.body.capacity(), 0);
    recorder.reserve_hint(4096);
    assert!(recorder.body.capacity() >= 4096);
    assert_eq!(recorder.charged, recorder.body.capacity());
    let payload = vec![0x5a; 4096];
    assert!(recorder.extend(&payload));
    assert!(recorder.finish());
    let lease = super::lease_bulk(&key, 1).unwrap();
    assert_eq!(lease.total_len(), 4096);
    drop(lease);
    invalidate_repo(repo_id);
    clear_local_for_test();
  }

  /// Asserts `reserve_hint(cap)` on a fresh recorder with non-power-of-two `cap` never leaves
  /// uncharged capacity or skews `recording_bytes`.
  fn assert_reserve_hint_cap_invariant(cap: usize) {
    let repo_id = RepositoryId { bytes: [0x63; 16] };
    let key = super::BulkKey {
      namespace: 0x6300,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: format!("hint-{cap}").into_bytes(),
    };
    let mut recorder =
      super::begin_bulk_recorder(key, 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    recorder.reserve_hint(cap);
    assert!(recorder.body.capacity() <= recorder.charged && recorder.charged <= cap);
    drop(recorder);
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
  }

  /// Asserts allocator rounding past `limit` on an empty `body` drops the oversized allocation and
  /// rolls back `(delta, shard_delta)` cleanly so later `extend` charges exact capacity.
  fn assert_empty_rounding_rollback(repo_id: RepositoryId, cap: usize) {
    let key = super::BulkKey {
      namespace: 0x6400,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"rounding-empty".to_vec(),
    };
    let mut recorder =
      super::begin_bulk_recorder(key, 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    recorder.body.slabs.push(Vec::with_capacity(5000));
    recorder.body.ends.push(0);
    recorder.tail_from_extend = true;
    assert!(!recorder.try_grow_tail(cap));
    assert_eq!(recorder.body.capacity(), 0);
    assert_eq!(recorder.charged, 0);
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
    assert!(recorder.extend(&vec![0xab; 2048]));
    assert!(recorder.body.capacity() <= recorder.charged && recorder.charged <= cap);
    assert_eq!(super::bulk_recording_bytes_for_test(), recorder.charged);
    drop(recorder);
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
  }

  /// Finishes `rec`, verifies the leased byte length, invalidates `repo_id`, and asserts zero
  /// residual `recording_bytes`.
  fn assert_recorder_commits_and_releases(
    rec: super::BulkRecorder,
    key: &super::BulkKey,
    repo_id: RepositoryId,
    expected_len: usize,
  ) {
    assert!(rec.finish());
    let lease = super::lease_bulk(key, 1).unwrap();
    assert_eq!(lease.total_len(), expected_len);
    drop(lease);
    invalidate_repo(repo_id);
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
  }

  /// Asserts allocator rounding past `limit` on a non-empty `body` shrinks back cleanly, preserves
  /// prior prefix bytes, and allows subsequent bounded `extend` + `finish`.
  fn assert_nonempty_rounding_rollback(repo_id: RepositoryId, cap: usize) {
    let key = super::BulkKey {
      namespace: 0x6400,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"rounding-nonempty".to_vec(),
    };
    let mut rec =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    assert!(rec.extend(&vec![0x11; 1024]));
    let prior_charged = rec.charged;
    let mut rounded = Vec::with_capacity(5000);
    rounded.extend_from_slice(&rec.body.slabs[0]);
    rec.body.slabs[0] = rounded;
    assert!(!rec.try_grow_tail(cap));
    assert!(rec.body.capacity() <= rec.charged && rec.charged <= cap);
    assert_eq!(rec.charged, prior_charged);
    assert_eq!(super::bulk_recording_bytes_for_test(), prior_charged);
    assert!(rec.body.equals_bytes(&vec![0x11; 1024]));
    assert!(rec.extend(&vec![0x22; 1024]));
    assert_recorder_commits_and_releases(rec, &key, repo_id, 2048);
  }

  /// Verifies a leased multi-slab slot reads byte-identically across multiple chunk strides and
  /// releases all used bytes on repository invalidation.
  fn assert_cross_slab_lease_strides(key: &super::BulkKey, repo_id: RepositoryId, expected: &[u8]) {
    let lease = super::lease_bulk(key, 1).unwrap();
    assert_eq!(lease.total_len(), expected.len());
    for stride in [1usize, 77, 513, 1024, 1500, 4096] {
      let mut out = Vec::new();
      let mut offset = 0usize;
      while offset < lease.total_len() {
        offset = lease.copy_chunk(offset, stride, &mut out).unwrap();
      }
      assert_eq!(out, expected, "stride={stride}");
    }
    drop(lease);
    invalidate_repo(repo_id);
    assert_eq!(super::bulk_used_bytes_for_test(), 0);
  }

  /// LR-3 (slab-backed `BulkRecorder` + `BulkLease` across slab boundaries):
  /// Do: record a `3500`-byte payload across `4` fixed `1024`-byte slabs in irregular chunks,
  /// verify sealed slab backing pointers never move during later `extend` or `finish` (tail-only
  /// shrink, zero full-payload copy), read back through `BulkLease::copy_chunk` at multiple cross-
  /// slab chunk sizes, and verify mid-recording drop returns `recording_bytes` to `0`.
  /// Expect: byte-exact reads across every stride, sealed slabs untouched, and exact budget release.
  #[test]
  fn lr3_slab_backed_bulk_recorder_zero_copy_sealed_slabs_and_cross_slab_lease() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x67; 16] };
    let key = super::BulkKey {
      namespace: 0x6700,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::FullBundle2,
      variant: b"multi-slab".to_vec(),
    };
    let mut rec =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, 8192).unwrap();
    rec.body = super::SlabBody::new(1024);
    let expected: Vec<u8> = (0..3500usize)
      .map(|i| u8::try_from((i.wrapping_mul(37).wrapping_add(13)) & 0xff).unwrap())
      .collect();
    assert!(rec.extend(&expected[..1200]));
    let slab0_ptr = rec.body.slabs[0].as_ptr();
    assert!(rec.extend(&expected[1200..2600]));
    let slab1_ptr = rec.body.slabs[1].as_ptr();
    assert!(rec.extend(&expected[2600..]));
    assert_eq!((rec.body.slabs.len(), rec.body.len()), (4, expected.len()));
    assert_eq!(
      (rec.body.slabs[0].as_ptr(), rec.body.slabs[1].as_ptr()),
      (slab0_ptr, slab1_ptr)
    );
    assert!(rec.finish());

    assert_cross_slab_lease_strides(&key, repo_id, &expected);

    let key2 = super::BulkKey {
      epoch: super::current_epoch(repo_id),
      variant: b"multi-slab-drop".to_vec(),
      ..key
    };
    let mut rec2 =
      super::begin_bulk_recorder(key2, 1, slates_hg::http::MEDIA_TYPE_V2, 8192).unwrap();
    rec2.body = super::SlabBody::new(1024);
    assert!(rec2.extend(&expected[..2500]));
    assert!(super::bulk_recording_bytes_for_test() >= 2500);
    drop(rec2);
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
    clear_local_for_test();
  }

  /// W12-A2 R1 Blocker #3: Do: test `reserve_hint(cap)` with non-power-of-two caps (`4097`,
  /// `5000`, `limit`) and simulate allocator rounding past `limit` (`actual > charged` when
  /// `reserve_recording(extra, limit)` returns `None`) on both empty and non-empty `body`.
  /// Expect: `body.capacity() <= charged && charged <= cap` always holds, failed growth rolls back
  /// `(delta, shard_delta)` cleanly, and subsequent `extend()` never writes into uncharged
  /// capacity or skews `recording_bytes` / `ShardBudget`.
  #[test]
  fn bulk_recorder_try_grow_and_reserve_hint_never_leak_uncharged_capacity() {
    clear_local_for_test();
    for cap in [4097usize, 5000usize, 8192usize] {
      assert_reserve_hint_cap_invariant(cap);
    }
    let repo_id = RepositoryId { bytes: [0x64; 16] };
    assert_empty_rounding_rollback(repo_id, 4097);
    assert_nonempty_rounding_rollback(repo_id, 4097);
    clear_local_for_test();
  }

  /// W12-A2 R2 P3 #1 (`BulkRecorder::extend` abort state): Do: append a valid prefix, then call
  /// `extend` with an oversized slice (`> limit`), ignore `false`, call `extend` again with a
  /// small tail, and call `finish()`.
  /// Expect: the oversized `extend` transitions `state` to `Aborted`, subsequent `extend` and
  /// `finish()` both return `false`, zero entries are cached (`lease_bulk` is `None`), and all
  /// `recording_bytes` are released cleanly.
  #[test]
  fn bulk_recorder_extend_failure_aborts_and_blocks_truncated_commit() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x65; 16] };
    let key = super::BulkKey {
      namespace: 0x6500,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"abort-on-oversized-extend".to_vec(),
    };
    let cap = 256usize;
    let mut rec =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    assert!(rec.extend(b"valid-prefix"));
    assert!(!rec.extend(&vec![0xfe; cap.saturating_add(1)]));
    assert_eq!(rec.state, super::RecorderState::Aborted);
    assert!(!rec.extend(b"tail-after-gap"));
    assert!(!rec.finish());
    assert!(super::lease_bulk(&key, 1).is_none());
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
    assert_eq!(super::bulk_used_bytes_for_test(), 0);
    clear_local_for_test();
  }

  /// W12-A2 R2 P4 #1 (`rollback_uncharged_growth` partial-shrink trim): Do: create a recorder with
  /// `charged = 4096`, `body.len() = 2048` (`capacity = 2048`), and invoke
  /// `rollback_uncharged_growth(delta = 3072, shard_delta = 0)` so `prior_charged (1024) <
  /// shrunk_cap (2048) <= charged (4096)`.
  /// Expect: the `else` arm trims `rec.charged` and `bulk_recording_bytes_for_test()` down to
  /// `shrunk_cap` (2048) while keeping `RecorderState::Recording` and preserving `body`.
  #[test]
  fn bulk_recorder_rollback_trims_partial_shrink_within_charged() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x66; 16] };
    let key = super::BulkKey {
      namespace: 0x6600,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"rollback-partial-trim".to_vec(),
    };
    let cap = 8192usize;
    let mut rec =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap).unwrap();
    assert!(rec.extend(&vec![0x33; 4096]));
    assert!(rec.charged >= 4096);
    rec.body.slabs[0].truncate(2048);
    rec.body.ends[0] = 2048;
    rec.body.total_len = 2048;
    let delta = rec.charged.saturating_sub(1024);
    rec.rollback_uncharged_growth(delta, 0);
    let shrunk_cap = rec.body.capacity();
    assert!((2048..4096).contains(&shrunk_cap));
    assert_eq!(rec.state, super::RecorderState::Recording);
    assert_eq!(rec.charged, shrunk_cap);
    assert_eq!(super::bulk_recording_bytes_for_test(), shrunk_cap);
    assert_recorder_commits_and_releases(rec, &key, repo_id, 2048);
    clear_local_for_test();
  }

  /// W12-A2 R2 P3 #3 (`ShardBulkCache::charge_shard` distinguishes `StateAccess::Absent` from
  /// `Borrowed`/`Fenced`): Do: call `charge_shard(1024)` off-shard (`Absent`), on a live shard
  /// inside `observe_at` (`Borrowed`), and on a live shard with `consensus_failure` set (`Fenced`).
  /// Expect: `Ok(0)` ONLY on `Absent`, and `Err(())` on `Borrowed` and `Fenced` so uncharged
  /// memory can never slip past `ShardBudget`.
  #[test]
  fn shard_bulk_cache_charge_shard_refuses_borrowed_and_fenced_state() {
    let mut off_shard = super::ShardBulkCache::default();
    assert_eq!(off_shard.charge_shard(1024), Ok(0));

    let (daemon, _port, _name) = start_daemon();
    let (tx, rx) = std::sync::mpsc::channel();
    crate::daemon::observe_at(&daemon, 0, move |_state| {
      let mut nested = super::ShardBulkCache::default();
      let borrowed_res = nested.charge_shard(1024);
      let task = slates_rt::futures::spawn(async move {
        let mut live = super::ShardBulkCache::default();
        let live_res = live.charge_shard(1024);
        if let Ok(charged) = live_res {
          live.queue_shard_release(charged);
          live.flush_shard_releases();
        }
        let prev = crate::state::with_state(|state| {
          state
            .consensus_failure
            .replace(slates_anchor::AnchorError::PublicationInProgress)
        })
        .flatten();
        let fenced_res = live.charge_shard(1024);
        let _ = crate::state::with_state_at_shutdown(|state| {
          state.consensus_failure = prev;
        });
        let _ = tx.send((borrowed_res, live_res, fenced_res));
      })
      .expect("spawn charge_shard probe");
      let _ = slates_rt::futures::detach(task);
    });
    let (borrowed_res, live_res, fenced_res) = rx
      .recv_timeout(IO_TIMEOUT)
      .expect("charge_shard probe result");
    daemon.stop();
    assert_eq!(borrowed_res, Err(()));
    assert_eq!(live_res, Ok(1024));
    assert_eq!(fenced_res, Err(()));
  }

  fn collect_lease_chunks(lease: &super::BulkLease, slab: usize) -> (Vec<u8>, usize) {
    let mut reconstructed = Vec::with_capacity(lease.total_len);
    let mut cursor = 0usize;
    let mut slices_seen = 0usize;
    while cursor < lease.total_len {
      let mut chunk_len = 0usize;
      let (next_cursor, ()) = lease
        .with_chunk_slice(cursor, slab, |slice| {
          chunk_len = slice.len();
          reconstructed.extend_from_slice(slice);
        })
        .expect("valid slab slice");
      assert_eq!(next_cursor, cursor.saturating_add(chunk_len));
      assert!(chunk_len > 0);
      slices_seen = slices_seen.saturating_add(1);
      cursor = next_cursor;
    }
    (reconstructed, slices_seen)
  }

  /// Wave-13 Card 7 (`BulkLease::with_chunk_slice` zero-copy multi-slab streaming + bounds check):
  /// Do: commit a multi-slab (> `SLAB_BYTES`) deterministic payload into `HG_BULK_CACHE`, open a
  /// [`BulkLease`], stream every chunk via `with_chunk_slice`, and also probe out-of-bounds offset.
  /// Expect: `with_chunk_slice` yields byte-exact chunks across slab boundaries without allocating
  /// or copying into an intermediate buffer, and returns `Err(BulkReadError::OutOfBounds)` past
  /// `len()`.
  #[test]
  fn w13_7_hg_bulk_lease_with_chunk_slice_zero_copy_and_bounds() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x73; 16] };
    let key = super::BulkKey {
      namespace: 0x7300,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"w13-7-zero-copy-slabs".to_vec(),
    };
    let slab = super::bulk_slab_bytes();
    let total_len = slab.saturating_mul(2).saturating_add(777);
    let expected: Vec<u8> = (0usize..total_len)
      .map(|idx| u8::try_from((idx.wrapping_mul(37).wrapping_add(11)) & 0xFF).unwrap_or(0))
      .collect();
    let cap = total_len.saturating_mul(4);
    let mut recorder =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap)
        .expect("bulk recorder");
    assert!(recorder.extend(&expected));
    assert!(recorder.finish());

    let lease = super::lease_bulk(&key, 1).expect("committed bulk lease");
    assert_eq!(lease.total_len, total_len);
    let (reconstructed, slices_seen) = collect_lease_chunks(&lease, slab);
    assert!(
      slices_seen >= 3,
      "expected >= 3 slab slices, got {slices_seen}"
    );
    assert_eq!(reconstructed, expected);
    assert_eq!(
      lease.with_chunk_slice(total_len, 64, |_| {}).expect("EOF"),
      (total_len, ())
    );
    assert_eq!(
      lease.with_chunk_slice(total_len.saturating_add(1), 64, |_| {}),
      Err(super::BulkLeaseError::OutOfBounds)
    );
    drop(lease);
    clear_local_for_test();
  }

  /// Wave-13 Card 7 R1 Blocker 1 (Hg `POLICY_EPOCHS` invalidation bypass):
  /// Do: publish a `WireCmd::Capabilities` entry WITHOUT `streamreqs` (simulating a pre-publication
  /// secret-phase capabilities response) into `SHARED_SMALL`, evict it from the owner shard's local
  /// `HG_SMALL_CACHE` so owner L1 has 0 `Capabilities` entries, verify the repo has zero secret
  /// roots, then call `invalidate_repo(repo_id)`.
  /// Expect: `current_policy_epoch(repo_id)` MUST advance (fail-closed when owner L1 lacks a live
  /// matching `Capabilities` entry) and `lookup_small(&cap_key)` MUST return `None`.
  #[test]
  fn w13_7_r1_blocker1_hg_policy_epoch_invalidates_when_owner_l1_has_no_caps() {
    let (daemon, _port, name) = start_daemon();
    let (tx, rx) = std::sync::mpsc::channel();
    let repo_name = name.clone();
    crate::daemon::observe_at(&daemon, REPO_PARTITION, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository_named(&repo_name)
        .expect("hg repo")
        .clone();
      let repo_id = record.id;
      let namespace = super::daemon_namespace(state);
      let small_cap = super::small_cache_cap_bytes(state);
      let max_shared = super::SHARED_SLOT_BYTES;
      let task = slates_rt::futures::spawn(async move {
        let cap_key = WireKey {
          namespace,
          repo_name: repo_name.clone(),
          cmd: WireCmd::Capabilities,
          args: Vec::new(),
        };
        let stale_caps_body =
          b"lookup changegroupsubset branchmap pushkey known getbundle unbundle=HG10GZ".to_vec();
        let entry = SmallEntry::new(
          &cap_key,
          repo_id,
          current_epoch(repo_id),
          record,
          slates_hg::http::MEDIA_TYPE_V1,
          stale_caps_body,
        );
        publish_small(cap_key.clone(), entry, small_cap, max_shared);
        // Evict owner's local HG_SMALL_CACHE so owner L1 has 0 Capabilities entries while
        // SHARED_SMALL still holds the stale entry without `streamreqs`.
        clear_local_for_test();
        assert!(
          lookup_small(&cap_key).is_some(),
          "precondition: stale Capabilities entry must be live in SHARED_SMALL"
        );
        clear_local_for_test();
        let policy_before = super::current_policy_epoch(repo_id);
        invalidate_repo(repo_id);
        let policy_after = super::current_policy_epoch(repo_id);
        let lookup_after = lookup_small(&cap_key);
        let _ = tx.send((policy_before, policy_after, lookup_after.is_some()));
      })
      .expect("spawn blocker1 probe");
      let _ = slates_rt::futures::detach(task);
    });
    let (policy_before, policy_after, stale_still_live) =
      rx.recv_timeout(IO_TIMEOUT).expect("blocker1 probe result");
    daemon.stop();
    assert!(
      policy_after > policy_before,
      "POLICY_EPOCHS must advance when owner L1 has 0 Capabilities entries: {policy_before} -> {policy_after}"
    );
    assert!(
      !stale_still_live,
      "stale Capabilities entry in SHARED_SMALL must be invalidated (lookup_small must return None)"
    );
  }

  /// Where a repository's `capabilities` reply is cached as [`invalidate_repo`] judges it
  /// ([`capabilities_outlive_a_push_only_where_a_live_copy_is_proved`]).
  #[derive(Clone, Copy, Debug)]
  enum Cached {
    /// A reply made now, on the owner shard and in the shared table.
    Everywhere,
    /// The same, the owner shard's copy evicted.
    SharedAlone,
    /// None.
    Nowhere,
    /// A reply made now on the owner shard, and in the shared table one a secret changeset hid `streamreqs` from.
    StaleShared,
    /// [`Cached::Everywhere`], a writer holding the shared slot.
    SharedHeld,
    /// [`Cached::SharedAlone`], a writer holding the slot.
    SharedAloneHeld,
  }

  /// The shared slot holding `key`.
  fn shared_slot_of(key: &WireKey) -> &'static super::SharedSmallSlot {
    let table = super::SHARED_SMALL.get().expect("the shared table");
    let hash = super::shared_key_hash(key);
    let start = super::shared_set_start(hash, table.sets);
    table.slots[start..start + super::SHARED_WAYS]
      .iter()
      .find(|slot| slot.key_hash.load(core::sync::atomic::Ordering::Relaxed) == hash)
      .expect("the key's slot")
  }

  /// R1 blocker 5: a push keeps `capabilities` cached only where what is cached is proved live. Do: cache a repository's
  /// reply as each of [`Cached`] has it, and invalidate it as a push does. Expect: its policy epoch kept, and the reply
  /// still served, where a live copy was found and no other; moved on, and nothing served, where none was found, a copy
  /// was stale, or a writer held its slot; and a reply made before the push is not stored after it. Red for the last four
  /// of [`Cached`]: a slot a writer held read as no copy, no copy was taken for one that was live, and an owner holding a
  /// live copy never looked at the shared table.
  #[test]
  fn capabilities_outlive_a_push_only_where_a_live_copy_is_proved() {
    let judged = crate::test_store::run_on_stored_shard(|| async move {
      let owner = Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let asked = (
        "hg-capabilities-judged",
        slates_ipc::protocol::VcsTool::Mercurial,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "branch:default:0",
      );
      let id = crate::test_store::created(&owner, asked).await.0;
      let (record, namespace) = crate::state::with_state(|state| {
        let record = state.db.partition().repositories().repository(id).cloned();
        (record.expect("the record"), super::daemon_namespace(state))
      })
      .expect("the shard's state");
      let key = WireKey {
        namespace,
        repo_name: record.name.clone(),
        cmd: WireCmd::Capabilities,
        args: Vec::new(),
      };
      let made_at = |epoch: u64, body: &[u8]| {
        let media = slates_hg::http::MEDIA_TYPE_V1;
        SmallEntry::new(&key, id, epoch, record.clone(), media, body.to_vec())
      };
      let cache = |body: &[u8], shared: usize| {
        let entry = made_at(current_epoch(id), body);
        assert!(publish_small(key.clone(), entry, 1 << 20, shared));
      };
      let mut judged = Vec::new();
      for cached in [
        Cached::Everywhere,
        Cached::SharedAlone,
        Cached::Nowhere,
        Cached::StaleShared,
        Cached::SharedHeld,
        Cached::SharedAloneHeld,
      ] {
        super::invalidate_repo_policy(id);
        let live = b"batch getbundle streamreqs=generaldelta".as_slice();
        match cached {
          Cached::Nowhere => {}
          Cached::StaleShared => {
            cache(b"batch getbundle", usize::MAX);
            cache(live, 0);
          }
          _ => cache(live, usize::MAX),
        }
        if matches!(cached, Cached::SharedAlone | Cached::SharedAloneHeld) {
          clear_local_for_test();
        }
        let written = matches!(cached, Cached::SharedHeld | Cached::SharedAloneHeld)
          .then(|| super::try_claim_slot(shared_slot_of(&key)).expect("the slot claimed"));
        let before = super::current_policy_epoch(id);
        invalidate_repo(id);
        drop(written);
        let kept = super::current_policy_epoch(id) == before;
        clear_local_for_test();
        judged.push((format!("{cached:?}"), kept, lookup_small(&key).is_some()));
      }
      let replaced = made_at(current_epoch(id), b"a reply made before a push");
      invalidate_repo(id);
      assert!(!publish_small(key.clone(), replaced, 1 << 20, usize::MAX));
      judged
    });
    let expected = [
      ("Everywhere", true),
      ("SharedAlone", true),
      ("Nowhere", false),
      ("StaleShared", false),
      ("SharedHeld", false),
      ("SharedAloneHeld", false),
    ]
    .map(|(cached, kept)| (cached.to_owned(), kept, kept));
    assert_eq!(judged, expected);
  }

  /// Probes `with_chunk_slice` across arbitrary `(start, max_len)` pairs near slab `boundary`.
  fn assert_boundary_slices(lease: &super::BulkLease, expected: &[u8], boundary: usize) {
    let total_len = expected.len();
    for delta in [0usize, 1] {
      let start = boundary.saturating_sub(delta).min(total_len);
      for max_len in [0usize, 1, 2, 7, 64, 1024, 4096, usize::MAX] {
        let (next, slice_copy) = lease
          .with_chunk_slice(start, max_len, <[u8]>::to_vec)
          .expect("boundary slice read");
        assert_eq!(next, start + slice_copy.len());
        assert!(slice_copy.len() <= max_len);
        assert_eq!(slice_copy.is_empty(), start == total_len || max_len == 0);
        assert_eq!(slice_copy.as_slice(), &expected[start..next]);
      }
    }
  }

  /// Verifies every byte of `lease` via 1-byte `with_chunk_slice` reads matches `expected`.
  fn assert_single_byte_lease_oracle(lease: &super::BulkLease, expected: &[u8]) {
    let total_len = expected.len();
    let mut single_buf = Vec::with_capacity(total_len);
    let mut pos = 0_usize;
    while pos < total_len {
      let (next, byte) = lease
        .with_chunk_slice(pos, 1, |slice| {
          assert_eq!(slice.len(), 1, "single-byte read at {pos}");
          slice[0]
        })
        .expect("single-byte read");
      assert_eq!(next, pos + 1);
      single_buf.push(byte);
      pos = next;
    }
    assert_eq!(single_buf, expected);
  }

  /// Verifies `copy_chunk` across irregular strides matches `expected` byte for byte.
  fn assert_strided_copy_chunk_oracle(lease: &super::BulkLease, expected: &[u8]) {
    let total_len = expected.len();
    for stride in [1usize, 3, 17, 1023, 1024, 1025, 4096, 16384] {
      let mut out = Vec::with_capacity(total_len);
      let mut cursor = 0_usize;
      while cursor < total_len {
        let next = lease
          .copy_chunk(cursor, stride, &mut out)
          .expect("copy_chunk stride");
        assert!(next > cursor);
        cursor = next;
      }
      assert_eq!(out, expected, "copy_chunk stride {stride}");
    }
  }

  /// Helper asserting every byte, boundary, arbitrary `max_len`, single-byte read, and OOB refusal
  /// on `lease` against `expected` across variable-length slabs.
  fn assert_variable_slab_offset_oracle(
    lease: &super::BulkLease,
    expected: &[u8],
    boundaries: &[usize],
  ) {
    let total_len = expected.len();
    assert_eq!(lease.total_len(), total_len);
    assert_single_byte_lease_oracle(lease, expected);
    for &boundary in boundaries {
      assert_boundary_slices(lease, expected, boundary);
    }
    assert_strided_copy_chunk_oracle(lease, expected);
    assert_eq!(
      lease.with_chunk_slice(total_len, 64, <[u8]>::to_vec),
      Ok((total_len, Vec::new()))
    );
    assert_eq!(
      lease.with_chunk_slice(total_len.saturating_add(1), 1, |_| ()),
      Err(super::BulkLeaseError::OutOfBounds)
    );
  }

  /// Mutable oracle state driving variable-length `push_slab` + `extend` pointer-identity tests.
  struct VariableSlabOracle {
    seed: u8,
    expected: Vec<u8>,
    boundaries: Vec<usize>,
    pushed_ptrs: Vec<(usize, *const u8)>,
  }

  impl VariableSlabOracle {
    fn new() -> Self {
      Self {
        seed: 1,
        expected: Vec::new(),
        boundaries: vec![0usize],
        pushed_ptrs: Vec::new(),
      }
    }

    fn next_bytes(&mut self, len: usize) -> Vec<u8> {
      let mut buf = Vec::with_capacity(len);
      for i in 0..len {
        let byte = self.seed.wrapping_add(u8::try_from(i & 0xff).unwrap_or(0));
        buf.push(byte);
      }
      self.seed = self.seed.wrapping_add(19);
      buf
    }

    /// Verifies empty `push_slab` is a no-op, then pushes variable-length slabs zero-copy and
    /// records each slab's pointer identity and cumulative boundary.
    fn push_slabs(&mut self, rec: &mut super::BulkRecorder, push_lens: &[usize]) {
      let zero_copy_before = super::hg_bulk_zero_copy_slabs();
      assert!(rec.push_slab(Vec::new()));
      assert_eq!(super::hg_bulk_zero_copy_slabs(), zero_copy_before);
      for &len in push_lens {
        let slab = self.next_bytes(len);
        let ptr = slab.as_ptr();
        self.expected.extend_from_slice(&slab);
        assert!(rec.push_slab(slab), "push_slab len {len}");
        self.pushed_ptrs.push((rec.body.slabs.len() - 1, ptr));
        self.boundaries.push(self.expected.len());
      }
      assert_eq!(
        super::hg_bulk_zero_copy_slabs(),
        zero_copy_before + u64::try_from(push_lens.len()).unwrap()
      );
    }

    /// Appends `ext_lens` via `extend` and asserts every previously pushed slab kept its pointer.
    fn extend_and_verify_sealed_ptrs(&mut self, rec: &mut super::BulkRecorder, ext_lens: &[usize]) {
      for &ext_len in ext_lens {
        let bytes = self.next_bytes(ext_len);
        self.expected.extend_from_slice(&bytes);
        assert!(rec.extend(&bytes), "extend len {ext_len}");
        self.boundaries.push(self.expected.len());
      }
      for &(idx, ptr) in &self.pushed_ptrs {
        assert_eq!(
          rec.body.slabs[idx].as_ptr(),
          ptr,
          "slab {idx} moved without copying"
        );
      }
    }

    /// Pushes a `< slab_cap` slab followed by a small `extend` trailer and asserts the pushed
    /// slab stays sealed at its exact pointer address while the new tail allocates tightly.
    fn assert_post_push_small_slab_stays_sealed_and_tight(
      &mut self,
      rec: &mut super::BulkRecorder,
    ) {
      let small_slab = self.next_bytes(37);
      let small_ptr = small_slab.as_ptr();
      self.expected.extend_from_slice(&small_slab);
      assert!(rec.push_slab(small_slab), "push_slab < slab_cap");
      let pushed_idx = rec.body.slabs.len() - 1;
      self.pushed_ptrs.push((pushed_idx, small_ptr));
      self.boundaries.push(self.expected.len());

      let trailer = self.next_bytes(11);
      self.expected.extend_from_slice(&trailer);
      assert!(rec.extend(&trailer), "small post-push extend");
      self.boundaries.push(self.expected.len());

      assert_eq!(
        rec.body.slabs[pushed_idx].as_ptr(),
        small_ptr,
        "pushed < slab_cap slab must keep its exact pointer address after subsequent extend"
      );
      assert_eq!(
        rec.body.slabs[pushed_idx].len(),
        37,
        "sealed pushed < slab_cap slab must not be mutated by subsequent extend"
      );
      assert_eq!(
        rec.body.slabs.len(),
        pushed_idx + 2,
        "post-push extend must open a fresh trailing slab"
      );
      assert!(
        rec.body.slabs.last().unwrap().capacity() < rec.body.slab_cap,
        "post-push tail slab must allocate around take, not speculative slab_cap"
      );
    }
  }

  /// Verifies an over-capacity sparse `push_slab` aborts cleanly without poisoning the cache or
  /// leaking `recording_bytes`.
  fn assert_push_slab_over_capacity_aborts(base_key: &super::BulkKey) {
    let key_over = super::BulkKey {
      variant: b"w13-2-b-push-over-cap".to_vec(),
      ..base_key.clone()
    };
    let mut rec_over =
      super::begin_bulk_recorder(key_over.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, 256)
        .expect("recorder over cap");
    let mut sparse = Vec::with_capacity(512);
    sparse.extend_from_slice(b"tiny");
    assert!(!rec_over.push_slab(sparse));
    assert_eq!(rec_over.state, super::RecorderState::Aborted);
    assert!(!rec_over.finish());
    assert!(super::lease_bulk(&key_over, 1).is_none());
    assert_eq!(super::bulk_recording_bytes_for_test(), 0);
  }

  /// W13.2-B Test (c) (variable-length `SlabBody` warm-hit offset oracle + zero-copy
  /// `BulkRecorder::push_slab` + R2 `[P3]` sealed `< slab_cap` pushed slabs): Do: open a
  /// `BulkRecorder` with `slab_cap = 1024`, call `reserve_hint(2048)`, push variable-length owned
  /// `Vec<u8>` slabs (`[1, 7, 13, 1024, 2501, 3, 4097]`, spanning `< slab_cap`, `== slab_cap`,
  /// and `> slab_cap`, plus an empty no-op slab), interleave `extend` calls after a `> slab_cap`
  /// slab, push a `< slab_cap` slab followed by a tiny `extend` trailer, append a synthetic empty
  /// trailing slab before `finish()`, and verify warm `BulkLease` reads across every byte,
  /// boundary, and stride, plus capacity-based `push_slab` refusal.
  /// Expect: zero-copy pointer identity preserved for every pushed slab (including `< slab_cap`
  /// slabs followed by small `extend`, with tight post-push tail sizing), `hg_bulk_zero_copy_slabs`
  /// advances by the exact non-empty `push_slab` count, every warm offset read equals the flat
  /// oracle byte for byte, trailing empty slabs are trimmed cleanly, and over-capacity `push_slab`
  /// aborts without poisoning the cache or leaking `recording_bytes`.
  #[test]
  fn w13_2_b_variable_slab_body_offset_oracle_and_zero_copy_push_slab() {
    clear_local_for_test();
    let repo_id = RepositoryId { bytes: [0x81; 16] };
    let key = super::BulkKey {
      namespace: 0x8100,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: b"w13-2-b-variable-slabs".to_vec(),
    };
    let mut rec =
      super::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, 64 * 1024)
        .expect("recorder");
    rec.body = super::SlabBody::new(1024);
    rec.reserve_hint(2048);

    let mut oracle = VariableSlabOracle::new();
    oracle.push_slabs(&mut rec, &[1, 7, 13, 1024, 2501, 3, 4097]);
    oracle.extend_and_verify_sealed_ptrs(&mut rec, &[19, 1500, 5]);
    oracle.assert_post_push_small_slab_stays_sealed_and_tight(&mut rec);

    // Inject an empty trailing slab and verify `finish()` / `shrink_tail()` trims it cleanly.
    assert!(rec.body.open_empty_slab());
    assert!(rec.finish());

    let lease = super::lease_bulk(&key, 1).expect("committed variable-slab lease");
    assert_variable_slab_offset_oracle(&lease, &oracle.expected, &oracle.boundaries);
    drop(lease);

    assert_push_slab_over_capacity_aborts(&key);
    clear_local_for_test();
  }

  /// Helper building a deterministic `BulkKey` for R1 cache accounting tests.
  fn r1_bulk_key(repo_byte: u8, variant: &[u8]) -> (RepositoryId, super::BulkKey) {
    let repo_id = RepositoryId {
      bytes: [repo_byte; 16],
    };
    let key = super::BulkKey {
      namespace: u64::from(repo_byte) << 8,
      repo_id,
      epoch: super::current_epoch(repo_id),
      kind: super::BulkKind::Stream2,
      variant: variant.to_vec(),
    };
    (repo_id, key)
  }

  /// W13.2-B R1 (`BulkRecorder::push_slab` seals & shrinks preceding `extend` trailing slab):
  /// Do: on a live stored shard, start a `BulkRecorder`, pre-reserve a `1 MiB` (`bulk_slab_bytes`)
  /// hint, append a tiny 110-byte Turn-1 header via `extend`, then push a dense `64 KiB` slab via
  /// `push_slab`, finish, and invalidate.
  /// Expect: `push_slab` shrinks `slabs[0]` from `1 MiB` down to `~110 B` BEFORE appending,
  /// releases the freed `~1 MiB` immediately from both `recording_bytes` and live `ShardBudget`
  /// without underflow, commits tight total RSS (`<= payload + 4 KiB`), and invalidation restores
  /// exact `ShardBudget::committed()`.
  #[test]
  fn w13_2_b_r1_push_slab_shrinks_preceding_extend_tail_and_releases_budget() {
    crate::test_store::run_on_stored_shard(|| async move {
      clear_local_for_test();
      let baseline = crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      let slab_cap = super::bulk_slab_bytes();
      let (repo_id, key) = r1_bulk_key(0x82, b"r1-shrink-slabs0");
      let mut rec = super::begin_bulk_recorder(
        key.clone(),
        1,
        slates_hg::http::MEDIA_TYPE_V2,
        slab_cap.saturating_mul(4),
      )
      .expect("recorder");
      rec.reserve_hint(slab_cap);
      let header = vec![0x48; 110];
      assert!(rec.extend(&header));
      assert!(
        rec.body.slabs[0].capacity() >= slab_cap,
        "precondition: reserve_hint pre-sized slabs[0] to slab_cap ({slab_cap})"
      );
      let before_push_rec = super::bulk_recording_bytes_for_test();
      let payload = vec![0x5a; slates_store::store::PIECE_BYTES];
      assert!(rec.push_slab(payload.clone()));
      assert!(
        rec.body.slabs[0].capacity() < 4096,
        "push_slab must shrink slabs[0] before sealing (cap={})",
        rec.body.slabs[0].capacity()
      );
      let after_push_rec = super::bulk_recording_bytes_for_test();
      assert!(
        after_push_rec < before_push_rec,
        "push_slab must release freed slabs[0] slack immediately ({before_push_rec} -> {after_push_rec})"
      );
      let expected_len = header.len().saturating_add(payload.len());
      assert!(rec.finish());
      let used = bulk_used_bytes_for_test();
      assert!(
        used >= expected_len && used <= expected_len.saturating_add(4096),
        "committed bulk RSS must stay tight without stranded slabs[0] (used={used}, len={expected_len})"
      );
      let lease = lease_bulk(&key, 1).expect("committed lease");
      assert_eq!(lease.total_len(), expected_len);
      drop(lease);
      invalidate_repo(repo_id);
      assert_eq!(bulk_used_bytes_for_test(), 0);
      assert_eq!(super::bulk_recording_bytes_for_test(), 0);
      let after_inv =
        crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      assert_eq!(
        after_inv, baseline,
        "ShardBudget::committed must match exact baseline after shrink + commit + invalidate"
      );
      clear_local_for_test();
    });
  }

  /// Commits `rec` and verifies `warm_key` remains live alongside the newly committed `rec_key`.
  fn assert_committed_alongside_warm(
    rec: super::BulkRecorder,
    warm_key: &super::BulkKey,
    rec_key: &super::BulkKey,
    expected_len: usize,
  ) {
    assert!(
      rec.finish(),
      "recorder must commit cleanly alongside warm repo"
    );
    assert!(
      lease_bulk(warm_key, 1).is_some(),
      "warm cached repo must remain live after recorder commits"
    );
    let rec_lease = lease_bulk(rec_key, 1).expect("committed mixed recorder lease");
    assert_eq!(rec_lease.total_len(), expected_len);
  }

  /// Asserts that recording `slab_cap` / `pushed` + `tail_lens` under `cap` keeps the pushed slab
  /// sealed at its exact pointer address and does not evict `warm_key`.
  fn assert_mixed_push_and_extend_keeps_warm(
    cap: usize,
    slab_cap: usize,
    warm_key: &super::BulkKey,
    rec_key: super::BulkKey,
    (push_len, push_cap, tail_lens): (usize, usize, &[usize]),
  ) {
    let mut rec =
      super::begin_bulk_recorder(rec_key.clone(), 1, slates_hg::http::MEDIA_TYPE_V2, cap)
        .expect("recorder");
    rec.body = super::SlabBody::new(slab_cap);
    let mut slab = Vec::with_capacity(push_cap);
    slab.resize(push_len, 0x33);
    let pushed_ptr = slab.as_ptr();
    assert!(rec.push_slab(slab));
    let mut total_tail = 0usize;
    for &tail_len in tail_lens {
      assert!(
        rec.extend(&vec![0xAB; tail_len]),
        "small tail extend fitting alongside warm repo must succeed"
      );
      total_tail = total_tail.saturating_add(tail_len);
    }
    assert_eq!(
      rec.body.slabs[0].as_ptr(),
      pushed_ptr,
      "pushed slab must remain sealed at its exact pointer address across subsequent extend calls"
    );
    assert!(
      lease_bulk(warm_key, 1).is_some(),
      "warm cached repo fitting alongside mixed push_slab + extend must NOT be evicted"
    );
    assert_committed_alongside_warm(rec, warm_key, &rec_key, push_len.saturating_add(total_tail));
  }

  /// W13.2-B R1/R2 (`ensure_tail_room` capacity accounting, sealed post-push slabs, & no spurious
  /// warm eviction):
  /// Do: (a) seed a warm unpinned repo (56 KiB) under `cap = 128 KiB`, push a sparse slab
  /// (`cap = 60 KiB > len = 32 KiB`, `need_new == true`) plus a 4 KiB tail `extend` (total
  /// `120 KiB <= 128 KiB`); (b) push a `< slab_cap` sparse slab (`slab_cap = 96 KiB`, `len = 20
  /// KiB, cap = 44 KiB`), open a tight post-push tail (`16 KiB`), then grow that unsealed extend
  /// tail (`need_new == false`, `+8 KiB`, speculative `32 KiB` > `128 KiB`, mandatory `24 KiB` ->
  /// total `124 KiB <= 128 KiB`); (c) attempt an impossible `extend` exceeding
  /// `pinned + recording + delta > cap` alongside a warm unpinned repo.
  /// Expect: warm repo stays cached in all three cases (zero spurious LRU eviction) and every
  /// pushed slab keeps its exact pointer address.
  #[test]
  fn w13_2_b_r1_mixed_push_slab_and_small_tail_extend_preserves_warm_repo() {
    clear_local_for_test();
    let cap = 128 * 1024;
    let (_, key_a) = r1_bulk_key(0x83, b"warm-a");
    let (_, key_b) = r1_bulk_key(0x84, b"mixed-new-slab");
    assert!(insert_bulk(
      key_a.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V2,
      vec![0x11; 56 * 1024],
      cap,
    ));
    assert_mixed_push_and_extend_keeps_warm(
      cap,
      32 * 1024,
      &key_a,
      key_b,
      (32 * 1024, 60 * 1024, &[4 * 1024]),
    );

    clear_local_for_test();
    let (_, key_c) = r1_bulk_key(0x85, b"mixed-grow-existing");
    assert!(insert_bulk(
      key_a.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V2,
      vec![0x11; 56 * 1024],
      cap,
    ));
    assert_mixed_push_and_extend_keeps_warm(
      cap,
      96 * 1024,
      &key_a,
      key_c,
      (20 * 1024, 44 * 1024, &[16 * 1024, 8 * 1024]),
    );

    // Impossible growth past `pinned + recording + delta > cap` must fail fast before eviction.
    clear_local_for_test();
    let (_, key_pinned) = r1_bulk_key(0x86, b"pinned-p");
    let (_, key_d) = r1_bulk_key(0x87, b"impossible-d");
    assert!(insert_bulk(
      key_a.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V2,
      vec![0x11; 32 * 1024],
      cap,
    ));
    assert!(insert_bulk(
      key_pinned.clone(),
      1,
      slates_hg::http::MEDIA_TYPE_V2,
      vec![0x22; 64 * 1024],
      cap,
    ));
    let pinned_lease = lease_bulk(&key_pinned, 1).expect("pinned lease");
    let mut rec_d =
      super::begin_bulk_recorder(key_d, 1, slates_hg::http::MEDIA_TYPE_V2, cap).expect("rec_d");
    assert!(!rec_d.extend(&vec![0xEE; 70 * 1024]));
    assert!(
      lease_bulk(&key_a, 1).is_some(),
      "impossible growth past pinned + delta > cap must NOT evict warm unpinned repo"
    );
    drop(rec_d);
    drop(pinned_lease);
    clear_local_for_test();
  }

  /// W13.2-B R2 `[P5]` (`reserve_recording` `Speculative` branch flushes stale shard releases
  /// before returning `None`):
  /// Do: on a live stored shard under `cap = 128 KiB`, cache one `56 KiB` warm entry and one
  /// `48 KiB` entry whose `REPO_EPOCHS` slot then advances remotely, then invoke `reserve_hint(80
  /// KiB)` (`GrowthMode::Speculative`, which evicts the stale `48 KiB` entry yet still cannot fit
  /// alongside the `56 KiB` warm entry).
  /// Expect: `reserve_hint` refuses without evicting the live warm entry AND flushes the stale
  /// slot's `48 KiB` release back to live `ShardBudget::committed()` immediately before returning.
  #[test]
  fn w13_2_b_r2_speculative_reserve_flushes_stale_shard_releases_before_refusing() {
    crate::test_store::run_on_stored_shard(|| async move {
      clear_local_for_test();
      let cap = 128 * 1024;
      let (repo_warm, key_warm) = r1_bulk_key(0x88, b"r2-p5-warm");
      let (repo_stale, key_stale) = r1_bulk_key(0x89, b"r2-p5-stale");
      let (_, key_rec) = r1_bulk_key(0x8a, b"r2-p5-rec");
      assert_ne!(
        super::epoch_slot(repo_warm),
        super::epoch_slot(repo_stale),
        "test setup requires distinct epoch slots"
      );
      assert!(insert_bulk(
        key_warm.clone(),
        1,
        slates_hg::http::MEDIA_TYPE_V2,
        vec![0x11; 56 * 1024],
        cap,
      ));
      let committed_warm_only =
        crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      assert!(insert_bulk(
        key_stale,
        1,
        slates_hg::http::MEDIA_TYPE_V2,
        vec![0x22; 48 * 1024],
        cap,
      ));
      super::REPO_EPOCHS[super::epoch_slot(repo_stale)]
        .0
        .fetch_add(1, core::sync::atomic::Ordering::AcqRel);

      let mut rec =
        super::begin_bulk_recorder(key_rec, 1, slates_hg::http::MEDIA_TYPE_V2, cap).expect("rec");
      rec.reserve_hint(80 * 1024);
      assert_eq!(rec.body.capacity(), 0);
      assert!(lease_bulk(&key_warm, 1).is_some());
      let committed_after =
        crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      assert_eq!(
        committed_after, committed_warm_only,
        "Speculative refusal must flush evicted stale shard releases before returning None"
      );
      drop(rec);
      clear_local_for_test();
    });
  }

  /// W13.2-B R1 (`ShardBulkCache` owner-incarnation binding):
  /// Do: on a live stored shard, inject a stale `ShardBulkCache` owner `(u16::MAX, 999)` holding
  /// `pending_shard_release = 4096` and `shard_charged_bytes = 4096`, probe `bulk_cache_cap_bytes`
  /// and `flush_shard_releases`.
  /// Expect: `bulk_cache_cap_bytes` ignores the dead incarnation's `shard_charged_bytes`,
  /// `flush_shard_releases` clears stale pending bytes without releasing into the active shard's
  /// `ShardBudget`, and `owner` reconciles to `crate::state::current_owner()`.
  #[test]
  fn w13_2_b_r1_shard_bulk_cache_owner_binding_ignores_stale_incarnation_releases() {
    crate::test_store::run_on_stored_shard(|| async move {
      clear_local_for_test();
      let active_owner = crate::state::current_owner().expect("active shard owner");
      let committed_before =
        crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      let cap_clean = crate::state::with_state(|s| super::bulk_cache_cap_bytes(s)).expect("cap");
      super::HG_BULK_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        c.owner = Some((u16::MAX, active_owner.1.wrapping_add(99)));
        c.shard_charged_bytes = 4096;
        c.pending_shard_release = 4096;
      });
      let cap_with_stale =
        crate::state::with_state(|s| super::bulk_cache_cap_bytes(s)).expect("cap");
      assert_eq!(
        cap_with_stale, cap_clean,
        "stale incarnation shard_charged_bytes must not inflate active shard bulk_cache_cap_bytes"
      );
      super::HG_BULK_CACHE.with(|cell| {
        let mut c = cell.borrow_mut();
        c.flush_shard_releases();
        assert_eq!(c.owner, Some(active_owner));
        assert_eq!(c.shard_charged_bytes, 0);
        assert_eq!(c.pending_shard_release, 0);
      });
      let committed_after =
        crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      assert_eq!(
        committed_after, committed_before,
        "stale pending_shard_release must never release into newly installed shard budget"
      );
      clear_local_for_test();
    });
  }
}
