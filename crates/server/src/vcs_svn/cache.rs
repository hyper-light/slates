//! Lock-free, generation-validated shard-local L1 caches for `svn://` repository location and
//! CRAM-MD5 authentication (§4.17.4, R2, R3, Wave-13 Card 8).
//!
//! Eliminates both cross-shard RPC round-trips on warm `svn://` connections (`locate()` repo
//! discovery and `keyed()` CRAM-MD5 credential lookup) while preserving a strict **0 ns stale-auth
//! and stale-catalog window**:
//! - Every shard installs a minimal [`EdgeCache`] (reusing `vcs_http`'s when already present, or
//!   allocating a 1-page shared header when `config.vcs_http.is_none()`) and its generation
//!   poller. Every DB mutation (`EnrollCredential`, `RevokeCredential`, `ConsumerRevoked`,
//!   `CreateRepository`, `DestroyRepository`, `YieldRepository`) synchronously bumps its owner
//!   partition's cache-line-padded `AtomicU64` generation (`Release`) before releasing `ShardState`.
//! - Every cache miss captures `(authoritative_state, owner_part_gen)` atomically inside the owner
//!   shard's single-threaded closure (requiring `cache_here().is_some()` on that owner shard so
//!   `SHARD_OBSERVED` is guaranteed live before any generation is recorded).
//! - Every L1 hit validates `edge_id`, all recorded `partition_gen` words (`Acquire` loads, zero
//!   shared writes), and strict wall-clock expiry (`now_ns < expires_ns`), immediately evicting
//!   any stale or expired entry.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::task::Poll;

use slates_db::catalog::{CredentialKind, Principal};
use slates_svn::find::Found;
use slates_svn::handshake::{CramContexts, CramKey};
use slates_vfs::clock::Clock;

use crate::config::DaemonConfig;
use crate::credentials::Unkeyed;
use crate::vcs_http::git::cache as edge_cache;

use super::{Located, Location, deepest_held};

/// Counter: `svn://` CRAM-MD5 handshakes answered directly from the shard-local generation-validated
/// L1 credential cache without a cross-shard lookup. Format: counter name.
pub(crate) const SVN_L1_CRAM_HITS: &str = "vcs_svn.l1_cram_hits";

/// Counter: `svn://` URL repository discoveries answered directly from the shard-local
/// generation-validated L1 locate cache without cross-shard RPCs. Format: counter name.
pub(crate) const SVN_L1_LOCATE_HITS: &str = "vcs_svn.l1_locate_hits";

/// Format: minimal 1-slot ref/pack spec when `vcs_svn` bootstraps a header-only [`EdgeCache`]
/// without `vcs_http` running.
const MINIMAL_CACHE_SLOTS: usize = 1;
/// Format: BLAKE3 domain tag separating `L1_SVN_LOCATE` length-framed segment digests from all
/// other hashes in the daemon.
const LOCATE_KEY_DOMAIN: &[u8] = b"slates.svn-locate-v1";

/// Positive CRAM-MD5 resolution returned by [`resolve_cram_md5_key`].
pub(crate) struct ResolvedCramKey {
  /// Precomputed HMAC-MD5 pad contexts (never a raw cleartext token).
  pub(crate) key: CramKey,
  /// Proven §4.13 principal.
  pub(crate) principal: Principal,
  /// Canonical principal string (`crate::lfs::owner_name(&principal)`).
  pub(crate) canonical: String,
}

/// One generation-validated shard-local L1 CRAM-MD5 cache entry.
struct L1CramEntry {
  edge_id: u64,
  cred_partition: usize,
  cred_part_gen: u64,
  consumer_partition: Option<(usize, u64)>,
  expires_ns: Option<u64>,
  key: CramKey,
  principal: Principal,
  canonical: String,
  last_use: u64,
}

/// Bounded shard-local L1 cache of live CRAM-MD5 token keys.
#[derive(Default)]
struct L1CramTable {
  clock: u64,
  entries: BTreeMap<[u8; 32], L1CramEntry>,
}

/// One generation-validated shard-local L1 repository-location entry (positive `Found` hits only;
/// `Location::Nowhere` is never cached so unauthenticated nonexistent URL sprays cannot pollute or
/// evict legitimate entries).
struct L1LocateEntry {
  edge_id: u64,
  partitions: Vec<(usize, u64)>,
  located: Located,
  bytes: usize,
  last_use: u64,
}

/// Bounded shard-local L1 cache of `Found` URL path digest -> repository owner location.
#[derive(Default)]
struct L1LocateTable {
  clock: u64,
  total_bytes: usize,
  entries: BTreeMap<[u8; 32], L1LocateEntry>,
}

thread_local! {
  /// Shard-local generation-validated L1 CRAM-MD5 cache (zero shared writes on hits).
  static L1_SVN_CRAM: RefCell<L1CramTable> = RefCell::new(L1CramTable::default());
  /// Shard-local generation-validated L1 SVN repository-location cache.
  static L1_SVN_LOCATE: RefCell<L1LocateTable> = RefCell::new(L1LocateTable::default());
}

/// Creates a minimal 1-page-per-slot [`edge_cache::EdgeCache`] across `shards` partitions when
/// `vcs_http` did not start (and therefore did not install shard [`edge_cache::EdgeCache`]s), so
/// `vcs_svn` still has synchronous cross-shard partition generation invalidation.
pub(crate) fn create_minimal_edge_caches(
  shards: usize,
  config: &DaemonConfig,
  vcs_http_started: bool,
) -> Option<Vec<Option<edge_cache::EdgeCache>>> {
  if vcs_http_started {
    return None;
  }
  edge_cache::EdgeCache::create_sized(
    shards,
    (MINIMAL_CACHE_SLOTS, config.page),
    (MINIMAL_CACHE_SLOTS, config.page),
    config.page,
    config.clients_per_shard.max(1),
  )
  .map(|caches| caches.into_iter().map(Some).collect())
}

/// Installs `edge_cache` and starts its backstop generation poller on this shard iff `vcs_http`
/// did not already install an [`edge_cache::EdgeCache`] here. Also clears any stale SVN L1 tables
/// from a prior daemon run in the same process.
pub(crate) fn install_edge_cache_if_absent(partition: usize, cache: Option<edge_cache::EdgeCache>) {
  clear_local_tables();
  if let Some(edge) = cache
    && edge_cache::cache_here().is_none()
    && edge_cache::keep_cache_here(edge).is_ok()
  {
    edge_cache::spawn_generation_poller(partition);
  }
}

/// Clears shard-local SVN L1 tables on listener startup.
fn clear_local_tables() {
  L1_SVN_CRAM.with(|table| {
    if let Ok(mut guard) = table.try_borrow_mut() {
      guard.entries.clear();
      guard.clock = 0;
    }
  });
  L1_SVN_LOCATE.with(|table| {
    if let Ok(mut guard) = table.try_borrow_mut() {
      guard.entries.clear();
      guard.total_bytes = 0;
      guard.clock = 0;
    }
  });
}

/// Current shard's wall clock in nanoseconds as `u64`.
fn wall_clock_ns() -> Option<u64> {
  crate::state::with_state(|state| state.clock.wall_ns()).and_then(|ns| u64::try_from(ns).ok())
}

/// Current shard's derived L1 entry bound (`clients_per_shard.max(1)`, R3).
fn l1_entry_cap() -> usize {
  crate::state::with_state(|state| state.config.clients_per_shard.max(1)).unwrap_or(1)
}

/// Current shard's derived L1 locate heap byte bound (`region.total_bytes()`, R3).
fn l1_locate_byte_cap() -> usize {
  crate::state::with_state(|state| state.config.region.total_bytes()).unwrap_or(0)
}

/// Returns `(entry_count, total_bytes)` of this shard's `L1_SVN_LOCATE` table for tests.
#[cfg(test)]
pub(crate) fn locate_cache_stats() -> (usize, usize) {
  L1_SVN_LOCATE.with(|table| {
    table
      .try_borrow()
      .map(|guard| (guard.entries.len(), guard.total_bytes))
      .unwrap_or((0, 0))
  })
}

/// Reads the live partition generation for `partition` from this shard's installed [`EdgeCache`],
/// returning `0` if no edge cache is installed on this shard.
fn owner_partition_gen_here(partition: usize) -> u64 {
  edge_cache::cache_here()
    .and_then(|kept| kept.with(|cache| cache.partition_gen(partition)))
    .unwrap_or(0)
}

/// Resolves the CRAM-MD5 key and canonical principal for `user` (a 64-hex-digit token id),
/// consulting this shard's generation-validated L1 cache first and falling back to an atomic
/// owner-shard lookup on miss. Guarantees a 0 ns invalidation window on credential revocation,
/// consumer revocation, or wall-clock expiry.
pub(crate) async fn resolve_cram_md5_key(user: &[u8]) -> Result<ResolvedCramKey, Unkeyed> {
  let id = crate::credentials::id_of_user(user).ok_or(Unkeyed::NotAnId)?;
  if let Some(hit) = lookup_l1_cram(&id) {
    let _ = crate::state::with_state(|state| state.count(SVN_L1_CRAM_HITS, 1));
    return Ok(hit);
  }
  resolve_cram_miss(id).await
}

/// Looks up `id` in `L1_SVN_CRAM`, verifying `edge_id`, `cred_part_gen`, optional
/// `consumer_part_gen`, and live wall-clock expiry; immediately evicts stale or expired entries.
fn lookup_l1_cram(id: &[u8; 32]) -> Option<ResolvedCramKey> {
  let edge_id = edge_cache::edge_id_here()?;
  let kept = edge_cache::cache_here()?;
  L1_SVN_CRAM.with(|table| {
    let mut guard = table.try_borrow_mut().ok()?;
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    let entry = guard.entries.get_mut(id)?;
    let gens_live = entry.edge_id == edge_id
      && entry.cred_part_gen > 0
      && kept
        .with(|cache| {
          cache.partition_gen(entry.cred_partition) == entry.cred_part_gen
            && entry
              .consumer_partition
              .is_none_or(|(p, g)| g > 0 && cache.partition_gen(p) == g)
        })
        .unwrap_or(false);
    let live = gens_live
      && entry
        .expires_ns
        .is_none_or(|exp| wall_clock_ns().is_some_and(|now| now < exp));
    if !live {
      guard.entries.remove(id);
      return None;
    }
    entry.last_use = tick;
    Some(ResolvedCramKey {
      key: entry.key.clone(),
      principal: entry.principal.clone(),
      canonical: entry.canonical.clone(),
    })
  })
}

/// Resolves `id` from its authoritative credential partition (and consumer partition if needed),
/// capturing owner partition generations atomically inside each owner shard's closure and caching
/// live positive results in `L1_SVN_CRAM`.
async fn resolve_cram_miss(id: [u8; 32]) -> Result<ResolvedCramKey, Unkeyed> {
  let (origin, cred_partition, owner_shard) = crate::state::with_state(|state| {
    let partition = crate::credentials::owner_of(&id, state.shards.len());
    let owner = crate::verbs::shard_of_partition(state, partition);
    (state.shard, usize::from(partition), owner)
  })
  .ok_or(Unkeyed::Unanswered)?;
  let owner_shard = owner_shard.ok_or(Unkeyed::Unanswered)?;
  let (record, cred_part_gen) = crate::xshard::call_in_shard_time_given_room(
    origin,
    owner_shard,
    move |state| {
      let part_gen = owner_partition_gen_here(cred_partition);
      let record = state.db.partition().credentials().get(&id).cloned();
      (record, part_gen)
    },
    crate::daemon::LIVENESS_BUDGET_NS,
  )
  .await
  .ok_or(Unkeyed::Unanswered)?;
  let record = record.ok_or(Unkeyed::Unknown)?;
  let CredentialKind::HttpToken { cram_md5_contexts } = &record.kind else {
    return Err(Unkeyed::NotAToken);
  };
  let now_ns = wall_clock_ns().ok_or(Unkeyed::Unanswered)?;
  if !record.live_at(now_ns) {
    return Err(Unkeyed::Expired);
  }
  let consumer_partition = check_consumer_live_with_gen(origin, &record.principal).await?;
  let key = CramKey::from_contexts(CramContexts::from_bytes(cram_md5_contexts));
  let canonical = crate::lfs::owner_name(&record.principal);
  store_l1_cram(
    id,
    (cred_partition, cred_part_gen),
    consumer_partition,
    record.expires_ns,
    (&key, &record.principal, &canonical),
  );
  Ok(ResolvedCramKey {
    key,
    principal: record.principal,
    canonical,
  })
}

/// Checks consumer revocation on the consumer's owner partition and atomically captures its live
/// partition generation.
async fn check_consumer_live_with_gen(
  origin: u16,
  principal: &Principal,
) -> Result<Option<(usize, u64)>, Unkeyed> {
  let Principal::Consumer { consumer, .. } = principal else {
    return Ok(None);
  };
  let consumer = *consumer;
  let (partition, owner_shard) = crate::state::with_state(|state| {
    let partition = crate::verbs::owner_of_consumer(consumer);
    (
      usize::from(partition),
      crate::verbs::shard_of_partition(state, partition),
    )
  })
  .ok_or(Unkeyed::Unanswered)?;
  let owner_shard = owner_shard.ok_or(Unkeyed::Unanswered)?;
  let (revoked, part_gen) = crate::xshard::call_in_shard_time_given_room(
    origin,
    owner_shard,
    move |state| {
      let part_gen = owner_partition_gen_here(partition);
      let revoked = state
        .db
        .partition()
        .consumer(consumer)
        .is_none_or(|record| record.revoked);
      (revoked, part_gen)
    },
    crate::daemon::LIVENESS_BUDGET_NS,
  )
  .await
  .ok_or(Unkeyed::Unanswered)?;
  if revoked {
    return Err(Unkeyed::Revoked);
  }
  Ok(Some((partition, part_gen)))
}

/// Inserts a live CRAM-MD5 entry into `L1_SVN_CRAM` when all recorded partition generations are
/// valid (`> 0`).
fn store_l1_cram(
  id: [u8; 32],
  (cred_partition, cred_part_gen): (usize, u64),
  consumer_partition: Option<(usize, u64)>,
  expires_ns: Option<u64>,
  (key, principal, canonical): (&CramKey, &Principal, &str),
) {
  let Some(edge_id) = edge_cache::edge_id_here() else {
    return;
  };
  if cred_part_gen == 0 || consumer_partition.is_some_and(|(_, g)| g == 0) {
    return;
  }
  let cap = l1_entry_cap();
  L1_SVN_CRAM.with(|table| {
    let Ok(mut guard) = table.try_borrow_mut() else {
      return;
    };
    if guard.entries.len() >= cap && !guard.entries.contains_key(&id) {
      evict_oldest_cram(&mut guard);
    }
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    guard.entries.insert(
      id,
      L1CramEntry {
        edge_id,
        cred_partition,
        cred_part_gen,
        consumer_partition,
        expires_ns,
        key: key.clone(),
        principal: principal.clone(),
        canonical: canonical.to_owned(),
        last_use: tick,
      },
    );
  });
}

/// Evicts the least-recently-used entry from `L1_SVN_CRAM`.
fn evict_oldest_cram(table: &mut L1CramTable) {
  if let Some(oldest) = table
    .entries
    .iter()
    .min_by_key(|(_, entry)| entry.last_use)
    .map(|(id, _)| *id)
  {
    table.entries.remove(&oldest);
  }
}

/// Boxed future answering one remote shard's repository candidate lookup plus its live partition
/// generation captured atomically on the owner shard.
pub(super) type LocateGenFuture = std::pin::Pin<
  Box<dyn std::future::Future<Output = (u16, usize, Option<(Option<(usize, String)>, u64)>)>>,
>;

/// Outcome of polling one pending remote locate future.
enum LocateGenPoll {
  Pending,
  Done,
  MaxHit,
}

/// Locates the repository for `found`, consulting this shard's generation-validated
/// `L1_SVN_LOCATE` table first and falling back to concurrent cross-shard lookup on miss.
pub(crate) async fn locate_cached(found: &Found) -> Location {
  let path_key = locate_key(found);
  if let Some(hit) = lookup_l1_locate(&path_key) {
    let _ = crate::state::with_state(|state| state.count(SVN_L1_LOCATE_HITS, 1));
    return hit;
  }
  locate_miss(found, path_key).await
}

/// Domain-separated, length-framed 32-byte BLAKE3 digest of `found.segments` (zero heap
/// allocation, collision-resistant across arbitrary segment boundaries and sizes).
fn locate_key(found: &Found) -> [u8; 32] {
  let mut hasher = blake3::Hasher::new();
  hasher.update(LOCATE_KEY_DOMAIN);
  let count = u64::try_from(found.segments.len()).unwrap_or(u64::MAX);
  hasher.update(&count.to_le_bytes());
  for seg in &found.segments {
    let len = u64::try_from(seg.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(seg);
  }
  *hasher.finalize().as_bytes()
}

/// Looks up `path_key` in `L1_SVN_LOCATE`, verifying `edge_id` and every recorded candidate
/// partition generation (`Acquire`).
fn lookup_l1_locate(path_key: &[u8; 32]) -> Option<Location> {
  let edge_id = edge_cache::edge_id_here()?;
  let kept = edge_cache::cache_here()?;
  L1_SVN_LOCATE.with(|table| {
    let mut guard = table.try_borrow_mut().ok()?;
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    let fresh = {
      let entry = guard.entries.get(path_key)?;
      entry.edge_id == edge_id
        && !entry.partitions.is_empty()
        && kept
          .with(|cache| {
            entry
              .partitions
              .iter()
              .all(|&(p, g)| g > 0 && cache.partition_gen(p) == g)
          })
          .unwrap_or(false)
    };
    if !fresh {
      if let Some(removed) = guard.entries.remove(path_key) {
        guard.total_bytes = guard.total_bytes.saturating_sub(removed.bytes);
      }
      return None;
    }
    let entry = guard.entries.get_mut(path_key)?;
    entry.last_use = tick;
    Some(Location::Found(entry.located.clone()))
  })
}

/// Plans candidate partitions for `found`, checks the local shard synchronously, and queries any
/// remaining deeper candidate shards concurrently while capturing owner partition generations.
async fn locate_miss(found: &Found, path_key: [u8; 32]) -> Location {
  let Some(plan) = crate::state::with_state(|state| plan_locate_in(state, found)) else {
    return Location::Unanswered;
  };
  let mut partitions = Vec::new();
  if let Some((local_p, local_gen)) = plan.local_gen {
    partitions.push((local_p, local_gen));
  }
  let deepest = plan.local_hit.map(|(depth, name)| Located {
    shard: plan.origin,
    name,
    depth,
  });
  if deepest
    .as_ref()
    .is_some_and(|hit| hit.depth >= plan.max_depth)
    || plan.asked.is_empty()
  {
    let location = deepest.map_or(Location::Nowhere, Location::Found);
    store_l1_locate(path_key, partitions, &location);
    return location;
  }
  let min_needed = deepest.as_ref().map_or(0, |hit| hit.depth);
  let mut asked = plan.asked;
  asked.retain(|_, (_, names)| names.iter().any(|(depth, _)| *depth > min_needed));
  if asked.is_empty() {
    let location = deepest.map_or(Location::Nowhere, Location::Found);
    store_l1_locate(path_key, partitions, &location);
    return location;
  }
  let origin = plan.origin;
  let pending: Vec<Option<LocateGenFuture>> = asked
    .into_iter()
    .map(|(shard, (partition, names))| {
      Some(Box::pin(async move {
        let answer = crate::xshard::call_in_shard_time_given_room(
          origin,
          shard,
          move |state| {
            let part_gen = owner_partition_gen_here(partition);
            (deepest_held(state, &names), part_gen)
          },
          crate::daemon::LIVENESS_BUDGET_NS,
        )
        .await;
        (shard, partition, answer)
      }) as LocateGenFuture)
    })
    .collect();
  let (location, remote_gens) = join_locate_remotes_gen(deepest, plan.max_depth, pending).await;
  if let Some(winning_only) = remote_gens.winning_only {
    store_l1_locate(path_key, vec![winning_only], &location);
  } else {
    partitions.extend(remote_gens.all);
    store_l1_locate(path_key, partitions, &location);
  }
  location
}

/// Local-shard planning result for [`locate_miss`].
struct LocatePlan {
  origin: u16,
  max_depth: usize,
  asked: BTreeMap<u16, (usize, Vec<(usize, String)>)>,
  local_hit: Option<(usize, String)>,
  local_gen: Option<(usize, u64)>,
}

/// Groups `found.candidates()` by owner shard and evaluates any local-shard candidates atomically
/// with the local partition's live generation.
fn plan_locate_in(state: &mut crate::state::ShardState, found: &Found) -> LocatePlan {
  let mut asked: BTreeMap<u16, (usize, Vec<(usize, String)>)> = BTreeMap::new();
  let mut max_depth = 0usize;
  for (depth, name) in found.candidates() {
    max_depth = max_depth.max(depth);
    let partition = crate::verbs::owner_of_name(&name, state.shards.len());
    if let Some(shard) = crate::verbs::shard_of_partition(state, partition) {
      let entry = asked
        .entry(shard)
        .or_insert_with(|| (usize::from(partition), Vec::new()));
      entry.1.push((depth, name));
    }
  }
  let (local_hit, local_gen) = match asked.remove(&state.shard) {
    Some((local_p, names)) => {
      let part_gen = owner_partition_gen_here(local_p);
      let hit = deepest_held(state, &names);
      (hit, Some((local_p, part_gen)))
    }
    None => (None, None),
  };
  LocatePlan {
    origin: state.shard,
    max_depth,
    asked,
    local_hit,
    local_gen,
  }
}

/// Partition generations recorded while joining remote locate RPCs.
pub(super) struct RemoteGens {
  /// Set when a remote shard hit `depth >= max_depth` (only that shard's generation is required).
  pub(super) winning_only: Option<(usize, u64)>,
  /// All queried remote shards' `(partition, gen)` pairs when no short-circuit fired.
  pub(super) all: Vec<(usize, u64)>,
}

/// Polls one remote locate future slot, updating `(deepest, unanswered, gens)`.
fn poll_locate_gen_slot(
  slot: &mut Option<LocateGenFuture>,
  cx: &mut std::task::Context<'_>,
  deepest: &mut Option<Located>,
  max_depth: usize,
  (unanswered, gens): (&mut bool, &mut RemoteGens),
) -> LocateGenPoll {
  let Some(fut) = slot.as_mut() else {
    return LocateGenPoll::Done;
  };
  let Poll::Ready((shard, partition, answer)) = fut.as_mut().poll(cx) else {
    return LocateGenPoll::Pending;
  };
  *slot = None;
  let Some((held, part_gen)) = answer else {
    *unanswered = true;
    return LocateGenPoll::Done;
  };
  gens.all.push((partition, part_gen));
  if let Some((depth, name)) = held
    && deepest.as_ref().is_none_or(|found| depth > found.depth)
  {
    *deepest = Some(Located { shard, name, depth });
    if depth >= max_depth {
      gens.winning_only = Some((partition, part_gen));
      return LocateGenPoll::MaxHit;
    }
  }
  LocateGenPoll::Done
}

/// Joins all pending remote locate RPCs concurrently, short-circuiting on a `max_depth` hit.
pub(super) async fn join_locate_remotes_gen(
  mut deepest: Option<Located>,
  max_depth: usize,
  mut pending: Vec<Option<LocateGenFuture>>,
) -> (Location, RemoteGens) {
  let mut unanswered = false;
  let mut gens = RemoteGens {
    winning_only: None,
    all: Vec::with_capacity(pending.len()),
  };
  std::future::poll_fn(|cx| {
    let mut still_running = false;
    for slot in &mut pending {
      match poll_locate_gen_slot(
        slot,
        cx,
        &mut deepest,
        max_depth,
        (&mut unanswered, &mut gens),
      ) {
        LocateGenPoll::Pending => still_running = true,
        LocateGenPoll::Done => {}
        LocateGenPoll::MaxHit => return Poll::Ready(()),
      }
    }
    if still_running {
      Poll::Pending
    } else {
      Poll::Ready(())
    }
  })
  .await;
  if let Some(best) = deepest
    .as_ref()
    .filter(|hit| hit.depth >= max_depth)
    .cloned()
  {
    return (Location::Found(best), gens);
  }
  if unanswered {
    return (Location::Unanswered, gens);
  }
  (deepest.map_or(Location::Nowhere, Location::Found), gens)
}

/// Byte footprint of one `L1LocateEntry` (fixed struct + `Located::name` + `partitions` slice).
fn locate_entry_bytes(located: &Located, partitions: &[(usize, u64)]) -> usize {
  size_of::<([u8; 32], L1LocateEntry)>()
    .saturating_add(located.name.len())
    .saturating_add(partitions.len().saturating_mul(size_of::<(usize, u64)>()))
}

/// Inserts a validated positive `Location::Found` result into `L1_SVN_LOCATE` when all recorded
/// partition generations are positive (`> 0`) and the entry fits within the shard's derived entry
/// and byte caps. Never caches `Location::Nowhere` or `Location::Unanswered`.
fn store_l1_locate(path_key: [u8; 32], partitions: Vec<(usize, u64)>, location: &Location) {
  let Location::Found(located) = location else {
    return;
  };
  let Some(edge_id) = edge_cache::edge_id_here() else {
    return;
  };
  if partitions.is_empty() || partitions.iter().any(|&(_, g)| g == 0) {
    return;
  }
  let entry_bytes = locate_entry_bytes(located, &partitions);
  let cap = l1_entry_cap();
  let byte_cap = l1_locate_byte_cap();
  if entry_bytes > byte_cap {
    return;
  }
  let located = located.clone();
  L1_SVN_LOCATE.with(|table| {
    let Ok(mut guard) = table.try_borrow_mut() else {
      return;
    };
    insert_l1_locate_entry(
      &mut guard,
      (cap, byte_cap),
      path_key,
      L1LocateEntry {
        edge_id,
        partitions,
        located,
        bytes: entry_bytes,
        last_use: 0,
      },
    );
  });
}

/// Inserts `entry` at `path_key` in `guard`, evicting oldest entries until both `cap` and
/// `byte_cap` hold.
fn insert_l1_locate_entry(
  guard: &mut L1LocateTable,
  (cap, byte_cap): (usize, usize),
  path_key: [u8; 32],
  mut entry: L1LocateEntry,
) {
  if let Some(prev) = guard.entries.remove(&path_key) {
    guard.total_bytes = guard.total_bytes.saturating_sub(prev.bytes);
  }
  while guard.entries.len() >= cap || guard.total_bytes.saturating_add(entry.bytes) > byte_cap {
    if !evict_oldest_locate(guard) {
      break;
    }
  }
  guard.clock = guard.clock.saturating_add(1);
  entry.last_use = guard.clock;
  guard.total_bytes = guard.total_bytes.saturating_add(entry.bytes);
  guard.entries.insert(path_key, entry);
}

/// Evicts the least-recently-used entry from `L1_SVN_LOCATE`, returning whether an entry was
/// removed.
fn evict_oldest_locate(table: &mut L1LocateTable) -> bool {
  let Some(oldest) = table
    .entries
    .iter()
    .min_by_key(|(_, entry)| entry.last_use)
    .map(|(&key, _)| key)
  else {
    return false;
  };
  if let Some(removed) = table.entries.remove(&oldest) {
    table.total_bytes = table.total_bytes.saturating_sub(removed.bytes);
    return true;
  }
  false
}
