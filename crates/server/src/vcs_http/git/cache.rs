//! Lock-free, generation-validated read-anywhere cache for Git HTTP (`info/refs`, `ls-refs`, and
//! pre-framed `fetch` wire packs; §4.17.2, R1–R4, D-7, D-8, Leap G5/S6b/G3).
//!
//! **One shared sparse RAM object per HTTP edge (R1, R2, R3, zero `unsafe`).**
//! At `daemon_edge::start`, the edge allocates one [`slates_mem::SparseObject`] sized from the
//! daemon's derived shard budget (`DaemonConfig::reserve_per_shard` and `RegionGeometry::total_bytes`),
//! opens one shard-local handle per shard, and immediately unlinks the macOS shm name so no kernel
//! name outlives the process. Each shard keeps its own `SparseObject` handle in `Kept<EdgeCache>`
//! on its shard thread — zero `Arc`, zero `Rc`, zero `Mutex`, zero `RwLock`, zero new `unsafe`,
//! zero physical RAM duplication across shards, and automatic OS reclamation on daemon stop.
//!
//! **Generation-validated coherence.**
//! Each partition owns a cache-line-padded (`128`-byte stride) `AtomicU64` generation word in the
//! shared header. Reads perform only `Ordering::Acquire` loads (zero shared writes on read hits).
//! Every DB commit (`verbs::commit_settled` — before `send_reply` on client-ring verbs such as
//! `SetRepositoryPolicy`, `CreateBranch`, and `DestroyRepository` — plus
//! `repository::recorded_after_landing`), direct verb dispatch (`verbs::dispatch`), shard borrow
//! close (`state::try_with_state` — covering pushes, `RequestBody::RevokeCredential`,
//! `RequestBody::Revoke`, and takeover yields), and HTTP push completion synchronously bumps its
//! owner partition's generation (`Ordering::Release`) before any reply leaves so non-owner shards
//! observe zero stale window. A lightweight per-shard runtime poller (`ShardContext::register_poller`) remains as a
//! zero-timer backstop and cleanly unregisters and cancels any prior poller on edge restart.
//!
//! **ABA-free wait-free-read / lock-free-write slot state machine.**
//! Each ref-snapshot slot and pack wire-image slot packs `(epoch << 2) | tag` (`EMPTY = 0`,
//! `WRITING = 1`, `READY = 2`, `RETIRING = 3`) beside a `readers` pin counter. Readers increment
//! `readers` (`SeqCst`) then re-verify the exact `(epoch, READY)` word before touching payload
//! bytes; writers transition `READY -> RETIRING` (`SeqCst`), wait for `readers == 0` (`SeqCst`),
//! and claim `((epoch + 1) << 2) | WRITING`. Both [`PackReadGuard`] and [`PackWriteGuard`] unwind
//! cleanly on drop (cancellation safety by construction).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord};
use slates_git::http::Version;
use slates_mem::words::{RunId, Width, WordRun, Words};
use slates_mem::{SparseObject, unlink_handoff};
use slates_rt::error::RtError;
use slates_rt::shard::Kept;

use crate::config::DaemonConfig;
use crate::vcs_http::git::cache_wire::{
  LsRefsQuery, PackCacheKey, ParsedPost, RefSnapshot, all_refs_visible, decode_snapshot,
  encode_snapshot, hash_128, parse_cacheable_post, render_v2_ls_refs, visible_refs_digest,
};

/// Counter: Git protocol v2 `ls-refs` requests answered from the read-anywhere cache. Format: counter name.
pub(crate) const GIT_LS_REFS_CACHE_HITS: &str = "vcs_http.git.ls_refs_cache_hits";
/// Counter: Git `GET info/refs?service=git-upload-pack` advertisements answered from cache. Format: counter name.
pub(crate) const GIT_INFO_REFS_CACHE_HITS: &str = "vcs_http.git.info_refs_cache_hits";
/// Counter: Git protocol v2 `fetch` requests streamed directly from a cached pre-framed pack. Format: counter name.
pub(crate) const GIT_PACK_CACHE_HITS: &str = "vcs_http.git.pack_cache_hits";
/// Counter: cacheable Git protocol v2 `fetch` requests that missed the pack cache and ran live. Format: counter name.
pub(crate) const GIT_PACK_CACHE_MISSES: &str = "vcs_http.git.pack_cache_misses";
/// Counter: cached pack wire-image slots evicted under deterministic LRU replacement. Format: counter name.
pub(crate) const GIT_PACK_CACHE_EVICTIONS: &str = "vcs_http.git.pack_cache_evictions";

/// Format: cache-line stride in bytes isolating independent atomic words on Apple Silicon / SMP (AGENTS.md §3).
const CACHE_LINE_BYTES: usize = 128;

/// Format: bit shift separating the 62-bit monotonic slot epoch from the 2-bit slot state tag.
const SLOT_EPOCH_SHIFT: u32 = 2;
/// Format: bit mask extracting the 2-bit slot state tag from a packed state word.
const SLOT_TAG_MASK: u64 = 0b11;
/// Format: slot state tag — unoccupied slot with zero readers.
const SLOT_EMPTY: u64 = 0;
/// Format: slot state tag — exclusively owned by one writer populating payload bytes.
const SLOT_WRITING: u64 = 1;
/// Format: slot state tag — immutable published payload readable concurrently by all shards.
const SLOT_READY: u64 = 2;
/// Format: slot state tag — retired for eviction; no new readers admitted until `readers == 0`.
const SLOT_RETIRING: u64 = 3;

/// Format: initial partition generation value (zero is reserved as never-valid).
const INITIAL_PARTITION_GEN: u64 = 1;

/// Format: orthogonal fresh-clone shapes cached per Git repository in `gitprotocol-v2`
/// (`full`, `shallow deepen`, and `filter blob:none`).
const CANONICAL_CLONE_SHAPES: usize = 3;

/// Shape: minimum pack slots per HTTP edge — one slot per canonical Git clone shape plus one
/// replacement slot so an active pinned reader never blocks capturing a new shape.
const MIN_PACK_SLOTS: usize = CANONICAL_CLONE_SHAPES + 1;

/// Shape: upper slot divisor for one shard's shared pack pool — a primary repository's full
/// replacement set (`MIN_PACK_SLOTS`) plus a second concurrent repository's canonical clone shapes
/// (`CANONICAL_CLONE_SHAPES`), preventing high shard counts from fragmenting slots below large
/// repository packs while scaling past a single repository's working set on multi-shard hosts.
const MAX_PACK_SLOTS_PER_RESERVE: usize = MIN_PACK_SLOTS + CANONICAL_CLONE_SHAPES;

/// Format: domain separator hashing repository names into 64-bit directory tags.
const REPO_NAME_DOMAIN: &[u8] = b"slates.git-cache.repo-name.v1";

/// Format: byte stride of one 64-bit atomic word in header slots.
const WORD_BYTES: usize = size_of::<u64>();

/// Monotonic process-local id distinguishing distinct HTTP edges created in the same process
/// (parallel multi-daemon test runs).
static NEXT_EDGE_ID: AtomicU64 = AtomicU64::new(1);

/// Snapshot of non-vacuity cache counters summed across all shards of an HTTP edge.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CacheCounters {
  /// Protocol v2 `ls-refs` cache hits.
  pub(crate) git_ls_refs_cache_hits: u64,
  /// `info/refs` advertisement cache hits.
  pub(crate) git_info_refs_cache_hits: u64,
  /// Cached pre-framed pack wire-image hits.
  pub(crate) git_pack_cache_hits: u64,
  /// Cacheable fresh fetch pack cache misses.
  pub(crate) git_pack_cache_misses: u64,
  /// Pack cache slot evictions.
  pub(crate) git_pack_cache_evictions: u64,
}

/// Resolved [`RunId`]s for the 5 per-shard cache-line-padded counters.
#[derive(Clone, Copy, Debug)]
struct CounterRuns {
  ls_refs_hits: RunId,
  info_refs_hits: RunId,
  pack_hits: RunId,
  pack_misses: RunId,
  pack_evictions: RunId,
}

/// Resolved [`RunId`]s for the 7 header words of each ref-snapshot slot.
#[derive(Clone, Copy, Debug)]
struct RefHeaderRuns {
  state: RunId,
  readers: RunId,
  name_hash: RunId,
  owner_partition: RunId,
  owner_part_gen: RunId,
  payload_len: RunId,
  lru: RunId,
}

/// Resolved [`RunId`]s for the 9 header words of each pack wire-image slot.
#[derive(Clone, Copy, Debug)]
struct PackHeaderRuns {
  state: RunId,
  readers: RunId,
  key_hash_lo: RunId,
  key_hash_hi: RunId,
  owner_partition: RunId,
  owner_part_gen: RunId,
  key_len: RunId,
  wire_len: RunId,
  lru: RunId,
}

/// Format: count of 64-bit per-shard cache counter fields in one cache-line record.
const COUNTER_FIELDS: usize = 5;
/// Format: count of 64-bit metadata fields in one ref-snapshot slot header record.
const REF_HEADER_FIELDS: usize = 7;
/// Format: count of 64-bit metadata fields in one pack wire-image slot header record.
const PACK_HEADER_FIELDS: usize = 9;

/// Validated byte offsets and declared word runs of one edge's shared [`SparseObject`].
#[derive(Clone, Copy, Debug)]
struct CacheLayout {
  shards: usize,
  ref_slots: usize,
  pack_slots: usize,
  ref_slot_bytes: usize,
  pack_slot_bytes: usize,
  ref_data_offset: usize,
  pack_data_offset: usize,
  total_bytes: usize,
  lru_clock_run: WordRun,
  part_gens_run: WordRun,
  counter_runs: [WordRun; COUNTER_FIELDS],
  ref_header_runs: [WordRun; REF_HEADER_FIELDS],
  pack_header_runs: [WordRun; PACK_HEADER_FIELDS],
}

impl CacheLayout {
  /// Derives the complete page-aligned layout for `shards` shards, `ref_slots`/`pack_slots`, and
  /// per-slot byte capacities rounded up to whole `page`s.
  fn derive(
    shards: usize,
    (ref_slots, ref_slot_bytes): (usize, usize),
    (pack_slots, pack_slot_bytes): (usize, usize),
    page: usize,
  ) -> Option<Self> {
    let shards = shards.max(1);
    let page = page.max(CACHE_LINE_BYTES);
    let ref_slot_bytes = align_up(ref_slot_bytes.max(page), page)?;
    let pack_slot_bytes = align_up(pack_slot_bytes.max(page), page)?;

    let lru_clock_offset = 0usize;
    let part_gens_offset = CACHE_LINE_BYTES;
    let counters_offset = part_gens_offset.checked_add(shards.checked_mul(CACHE_LINE_BYTES)?)?;
    let ref_headers_offset = counters_offset.checked_add(shards.checked_mul(CACHE_LINE_BYTES)?)?;
    let pack_headers_offset =
      ref_headers_offset.checked_add(ref_slots.checked_mul(CACHE_LINE_BYTES)?)?;
    let headers_end = pack_headers_offset.checked_add(pack_slots.checked_mul(CACHE_LINE_BYTES)?)?;

    let ref_data_offset = align_up(headers_end, page)?;
    let pack_data_offset = ref_data_offset.checked_add(ref_slots.checked_mul(ref_slot_bytes)?)?;
    let total_bytes = pack_data_offset.checked_add(pack_slots.checked_mul(pack_slot_bytes)?)?;

    Some(Self {
      shards,
      ref_slots,
      pack_slots,
      ref_slot_bytes,
      pack_slot_bytes,
      ref_data_offset,
      pack_data_offset,
      total_bytes,
      lru_clock_run: WordRun::one(lru_clock_offset, Width::U64),
      part_gens_run: WordRun::strided(part_gens_offset, CACHE_LINE_BYTES, shards, Width::U64),
      counter_runs: strided_fields::<COUNTER_FIELDS>(counters_offset, shards),
      ref_header_runs: strided_fields::<REF_HEADER_FIELDS>(ref_headers_offset, ref_slots),
      pack_header_runs: strided_fields::<PACK_HEADER_FIELDS>(pack_headers_offset, pack_slots),
    })
  }

  /// Builds the [`Words`] declaration covering all atomic header words.
  fn words(&self) -> Words {
    let mut words = Words::new()
      .with(self.lru_clock_run)
      .with(self.part_gens_run);
    for run in self.counter_runs {
      words = words.with(run);
    }
    for run in self.ref_header_runs {
      words = words.with(run);
    }
    for run in self.pack_header_runs {
      words = words.with(run);
    }
    words
  }

  /// Byte offset of ref snapshot slot `slot`'s payload area.
  fn ref_slot_offset(&self, slot: usize) -> Option<usize> {
    if slot >= self.ref_slots {
      return None;
    }
    self
      .ref_data_offset
      .checked_add(slot.checked_mul(self.ref_slot_bytes)?)
  }

  /// Byte offset of pack wire-image slot `slot`'s payload area.
  fn pack_slot_offset(&self, slot: usize) -> Option<usize> {
    if slot >= self.pack_slots {
      return None;
    }
    self
      .pack_data_offset
      .checked_add(slot.checked_mul(self.pack_slot_bytes)?)
  }
}

/// Resolved [`RunId`] handles into a validated [`SparseObject`] layout.
#[derive(Clone, Copy, Debug)]
struct ResolvedRuns {
  lru_clock: RunId,
  part_gens: RunId,
  counters: CounterRuns,
  ref_headers: RefHeaderRuns,
  pack_headers: PackHeaderRuns,
}

impl ResolvedRuns {
  /// Resolves every declared [`WordRun`] against `sparse`.
  fn resolve(sparse: &SparseObject, layout: &CacheLayout) -> Option<Self> {
    Some(Self {
      lru_clock: sparse.resolve(&layout.lru_clock_run).ok()?,
      part_gens: sparse.resolve(&layout.part_gens_run).ok()?,
      counters: resolve_counter_runs(sparse, layout.counter_runs)?,
      ref_headers: resolve_ref_header_runs(sparse, layout.ref_header_runs)?,
      pack_headers: resolve_pack_header_runs(sparse, layout.pack_header_runs)?,
    })
  }
}

/// Resolves the 5 per-shard cache counter runs.
fn resolve_counter_runs(
  sparse: &SparseObject,
  [c0, c1, c2, c3, c4]: [WordRun; COUNTER_FIELDS],
) -> Option<CounterRuns> {
  Some(CounterRuns {
    ls_refs_hits: sparse.resolve(&c0).ok()?,
    info_refs_hits: sparse.resolve(&c1).ok()?,
    pack_hits: sparse.resolve(&c2).ok()?,
    pack_misses: sparse.resolve(&c3).ok()?,
    pack_evictions: sparse.resolve(&c4).ok()?,
  })
}

/// Resolves the 7 ref-snapshot slot header runs.
fn resolve_ref_header_runs(
  sparse: &SparseObject,
  [r0, r1, r2, r3, r4, r5, r6]: [WordRun; REF_HEADER_FIELDS],
) -> Option<RefHeaderRuns> {
  Some(RefHeaderRuns {
    state: sparse.resolve(&r0).ok()?,
    readers: sparse.resolve(&r1).ok()?,
    name_hash: sparse.resolve(&r2).ok()?,
    owner_partition: sparse.resolve(&r3).ok()?,
    owner_part_gen: sparse.resolve(&r4).ok()?,
    payload_len: sparse.resolve(&r5).ok()?,
    lru: sparse.resolve(&r6).ok()?,
  })
}

/// Resolves the 9 pack wire-image slot header runs.
fn resolve_pack_header_runs(
  sparse: &SparseObject,
  [p0, p1, p2, p3, p4, p5, p6, p7, p8]: [WordRun; PACK_HEADER_FIELDS],
) -> Option<PackHeaderRuns> {
  Some(PackHeaderRuns {
    state: sparse.resolve(&p0).ok()?,
    readers: sparse.resolve(&p1).ok()?,
    key_hash_lo: sparse.resolve(&p2).ok()?,
    key_hash_hi: sparse.resolve(&p3).ok()?,
    owner_partition: sparse.resolve(&p4).ok()?,
    owner_part_gen: sparse.resolve(&p5).ok()?,
    key_len: sparse.resolve(&p6).ok()?,
    wire_len: sparse.resolve(&p7).ok()?,
    lru: sparse.resolve(&p8).ok()?,
  })
}

/// Shard-local handle to one HTTP edge's lock-free shared Git read cache. Stored in `Kept` on each
/// shard thread and dropped automatically when the runtime stops.
pub(crate) struct EdgeCache {
  edge_id: u64,
  shard_index: usize,
  cred_cap: usize,
  layout: CacheLayout,
  runs: ResolvedRuns,
  sparse: RefCell<SparseObject>,
}

/// Derives `((ref_slots, ref_slot_bytes), (pack_slots, pack_slot_bytes))` for an HTTP edge from
/// `shards` and `config` (R3, D-11):
/// - `ref_slot_bytes = clamp(min(large_class_bytes, copy_slice_bytes), region_bytes, ..)` so every
///   ref snapshot fits in one shard arena region and one cooperative memcpy slice while always
///   covering at least one client edge region.
/// - `ref_slots = clamp(max(shards, region.slots), 1, min(page / CACHE_LINE_BYTES, clients_per_shard, metadata_class_bytes / ref_slot_bytes))`
///   so ref headers stay inside one base host OS page and one shard's metadata class.
/// - `pack_slots = clamp(max(shards, MIN_PACK_SLOTS), 1, min(reserve_per_shard / pack_slot_floor, page / CACHE_LINE_BYTES, clients_per_shard))`
///   where `pack_slot_floor = max(reserve_per_shard / MAX_PACK_SLOTS_PER_RESERVE, ref_slot_bytes)`,
///   and `pack_slot_bytes = max(reserve_per_shard / pack_slots, region_bytes)` so multi-shard hosts
///   scale concurrent warm packs without fragmenting slots below large repository pack sizes or
///   exceeding one shard's reserve across the shared edge pool.
fn derive_edge_sizing(shards: usize, config: &DaemonConfig) -> ((usize, usize), (usize, usize)) {
  let region_bytes = config.region.total_bytes();
  let copy_slice = usize::try_from(config.copy_slice_bytes()).unwrap_or(region_bytes);
  let arena_region = usize::try_from(config.large_class_bytes).unwrap_or(region_bytes);
  let ref_slot_bytes = arena_region.min(copy_slice).max(region_bytes);

  let metadata_bytes = usize::try_from(config.store.metadata_class_bytes).unwrap_or(ref_slot_bytes);
  let by_metadata = metadata_bytes
    .checked_div(ref_slot_bytes)
    .unwrap_or(1)
    .max(1);
  let header_page_slots = config
    .page
    .checked_div(CACHE_LINE_BYTES)
    .unwrap_or(1)
    .max(1);
  let ring_slots = usize::try_from(config.region.slots).unwrap_or(1).max(1);
  let client_cap = config.clients_per_shard.max(1);
  let ref_slots = shards
    .max(ring_slots)
    .min(header_page_slots)
    .min(client_cap)
    .min(by_metadata)
    .max(1);

  let reserve_bytes = usize::try_from(config.reserve_per_shard).unwrap_or(usize::MAX);
  let pack_slot_floor = reserve_bytes
    .checked_div(MAX_PACK_SLOTS_PER_RESERVE)
    .unwrap_or(ref_slot_bytes)
    .max(ref_slot_bytes);
  let by_pack_floor = reserve_bytes
    .checked_div(pack_slot_floor)
    .unwrap_or(1)
    .max(1);
  let pack_slots = shards
    .max(MIN_PACK_SLOTS)
    .min(by_pack_floor)
    .min(header_page_slots)
    .min(client_cap)
    .max(1);
  let pack_slot_bytes = reserve_bytes
    .checked_div(pack_slots)
    .unwrap_or(region_bytes)
    .max(region_bytes);
  ((ref_slots, ref_slot_bytes), (pack_slots, pack_slot_bytes))
}

impl EdgeCache {
  /// Creates one shared [`SparseObject`] for an HTTP edge serving `shards` shards and opens one
  /// independent [`EdgeCache`] handle per shard, deriving capacities from `config`. Immediately
  /// unlinks any OS shm name on macOS after all shard handles are opened.
  pub(crate) fn create_for_edge(shards: usize, config: &DaemonConfig) -> Option<Vec<Self>> {
    let (ref_spec, pack_spec) = derive_edge_sizing(shards, config);
    Self::create_sized(
      shards,
      ref_spec,
      pack_spec,
      config.page,
      config.clients_per_shard.max(1),
    )
  }

  /// Creates an edge cache with explicit slot counts and capacities (used by [`Self::create_for_edge`]
  /// and deterministic eviction tests).
  pub(crate) fn create_sized(
    shards: usize,
    ref_spec: (usize, usize),
    pack_spec: (usize, usize),
    page: usize,
    cred_cap: usize,
  ) -> Option<Vec<Self>> {
    let shards = shards.max(1);
    let layout = CacheLayout::derive(shards, ref_spec, pack_spec, page)?;
    let words = layout.words();
    let edge_id = NEXT_EDGE_ID.fetch_add(1, Ordering::Relaxed);
    let shm_name = unique_shm_name(edge_id);
    let primary = SparseObject::create(&shm_name, layout.total_bytes, words.clone()).ok()?;
    let handoff = primary.handoff().ok()?;
    let mut handles = Vec::with_capacity(shards);
    handles.push(primary);
    for _ in 1..shards {
      match SparseObject::open(&handoff, layout.total_bytes, words.clone()) {
        Ok(opened) => handles.push(opened),
        Err(_) => {
          let _ = unlink_handoff(&handoff);
          return None;
        }
      }
    }
    let _ = unlink_handoff(&handoff);
    init_header_words(handles.first()?, &layout)?;
    let mut caches = Vec::with_capacity(shards);
    for (shard_index, sparse) in handles.into_iter().enumerate() {
      let runs = ResolvedRuns::resolve(&sparse, &layout)?;
      caches.push(EdgeCache {
        edge_id,
        shard_index,
        cred_cap: cred_cap.max(1),
        layout,
        runs,
        sparse: RefCell::new(sparse),
      });
    }
    Some(caches)
  }

  /// Current monotonic generation of `partition` (`Acquire` load; zero shared writes).
  pub(crate) fn partition_gen(&self, partition: usize) -> u64 {
    if partition >= self.layout.shards {
      return 0;
    }
    self
      .sparse
      .try_borrow()
      .ok()
      .and_then(|sparse| {
        sparse
          .run_u64(self.runs.part_gens, partition)
          .ok()
          .map(|word| word.load(Ordering::Acquire))
      })
      .unwrap_or(0)
  }

  /// Atomically bumps `partition`'s generation (`Release`), immediately invalidating every cached
  /// ref snapshot, pack wire image, and credential entry bound to `partition` on all shards.
  pub(crate) fn bump_partition_gen(&self, partition: usize) -> u64 {
    if partition >= self.layout.shards {
      return 0;
    }
    self
      .sparse
      .try_borrow()
      .ok()
      .and_then(|sparse| {
        sparse
          .run_u64(self.runs.part_gens, partition)
          .ok()
          .map(|word| word.fetch_add(1, Ordering::Release).saturating_add(1))
      })
      .unwrap_or(0)
  }

  /// Increments this shard's cache-line-padded counter (`Relaxed`; zero cross-core contention).
  fn count_local(&self, run: RunId) {
    if let Ok(sparse) = self.sparse.try_borrow()
      && let Ok(word) = sparse.run_u64(run, self.shard_index)
    {
      word.fetch_add(1, Ordering::Relaxed);
    }
  }

  /// Sums all per-shard counters across this edge.
  #[cfg(test)]
  pub(crate) fn counters(&self) -> CacheCounters {
    let Ok(sparse) = self.sparse.try_borrow() else {
      return CacheCounters::default();
    };
    let sum = |run: RunId| -> u64 {
      (0..self.layout.shards).fold(0u64, |acc, idx| {
        let val = sparse
          .run_u64(run, idx)
          .map_or(0, |w| w.load(Ordering::Relaxed));
        acc.saturating_add(val)
      })
    };
    CacheCounters {
      git_ls_refs_cache_hits: sum(self.runs.counters.ls_refs_hits),
      git_info_refs_cache_hits: sum(self.runs.counters.info_refs_hits),
      git_pack_cache_hits: sum(self.runs.counters.pack_hits),
      git_pack_cache_misses: sum(self.runs.counters.pack_misses),
      git_pack_cache_evictions: sum(self.runs.counters.pack_evictions),
    }
  }

  /// Advances the global LRU clock on cache installation (never called on hits).
  fn next_lru(&self, sparse: &SparseObject) -> u64 {
    sparse.run_u64(self.runs.lru_clock, 0).map_or(1, |word| {
      word.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    })
  }

  /// Publishes `snapshot` for `owner_partition` at `owner_part_gen` into the shared ref directory.
  /// Returns `true` if published, `false` if serialized bytes exceed the slot ceiling or all slots
  /// are pinned by active readers.
  pub(crate) fn publish_ref_snapshot(
    &self,
    owner_partition: usize,
    owner_part_gen: u64,
    snapshot: &RefSnapshot,
  ) -> bool {
    if owner_part_gen == 0 || owner_part_gen != self.partition_gen(owner_partition) {
      return false;
    }
    let Some(payload) = encode_snapshot(snapshot) else {
      return false;
    };
    if payload.len() > self.layout.ref_slot_bytes {
      return false;
    }
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, snapshot.record.name.as_bytes());
    let Ok(mut sparse) = self.sparse.try_borrow_mut() else {
      return false;
    };
    let Some((slot, epoch)) = self.claim_ref_slot(&sparse, name_hash, owner_partition) else {
      return false;
    };
    let written = write_ref_slot(
      &mut sparse,
      &self.layout,
      &self.runs,
      (slot, epoch),
      (name_hash, owner_partition, owner_part_gen),
      &payload,
    );
    if !written || self.partition_gen_inner(&sparse, owner_partition) != owner_part_gen {
      abort_slot(&sparse, self.runs.ref_headers.state, slot, epoch);
      return false;
    }
    publish_slot(&sparse, self.runs.ref_headers.state, slot, epoch);
    true
  }

  /// Loads a fresh [`RefSnapshot`] matching `repo_name` from the shared ref directory, checking
  /// exact repository name equality and live `partition_gen[owner_partition]`.
  pub(crate) fn load_ref_snapshot(&self, repo_name: &str) -> Option<(usize, u64, RefSnapshot)> {
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, repo_name.as_bytes());
    let sparse = self.sparse.try_borrow().ok()?;
    for slot in 0..self.layout.ref_slots {
      let Some((owner_partition, owner_part_gen, payload_len)) =
        self.pin_matching_ref_slot(&sparse, slot, name_hash)
      else {
        continue;
      };
      let decoded = read_ref_payload(&sparse, &self.layout, slot, payload_len)
        .and_then(|bytes| decode_snapshot(&bytes))
        .filter(|snap| snap.record.name == repo_name);
      release_reader(&sparse, self.runs.ref_headers.readers, slot);
      if let Some(snapshot) = decoded {
        return Some((owner_partition, owner_part_gen, snapshot));
      }
    }
    None
  }

  /// Checks whether a live `RefSnapshot` for `repo_name` is present in the shared ref directory.
  fn has_ref_snapshot_in_shared(&self, repo_name: &str) -> bool {
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, repo_name.as_bytes());
    let Ok(sparse) = self.sparse.try_borrow() else {
      return false;
    };
    for slot in 0..self.layout.ref_slots {
      let Some((_, _, payload_len)) = self.pin_matching_ref_slot(&sparse, slot, name_hash) else {
        continue;
      };
      let matched = read_ref_payload(&sparse, &self.layout, slot, payload_len)
        .and_then(|bytes| decode_snapshot(&bytes))
        .is_some_and(|snap| snap.record.name == repo_name);
      release_reader(&sparse, self.runs.ref_headers.readers, slot);
      if matched {
        return true;
      }
    }
    false
  }

  /// Pins ref slot `slot` if it is `READY`, matches `name_hash`, and its partition generation is
  /// still live. Caller MUST call [`release_reader`] when returning `Some`.
  fn pin_matching_ref_slot(
    &self,
    sparse: &SparseObject,
    slot: usize,
    name_hash: u64,
  ) -> Option<(usize, u64, usize)> {
    let hdr = self.runs.ref_headers;
    let s0 = sparse
      .run_u64(hdr.state, slot)
      .ok()?
      .load(Ordering::Acquire);
    if slot_tag(s0) != SLOT_READY {
      return None;
    }
    if sparse
      .run_u64(hdr.name_hash, slot)
      .ok()?
      .load(Ordering::Relaxed)
      != name_hash
    {
      return None;
    }
    let owner_p = usize::try_from(
      sparse
        .run_u64(hdr.owner_partition, slot)
        .ok()?
        .load(Ordering::Relaxed),
    )
    .ok()?;
    let owner_gen = sparse
      .run_u64(hdr.owner_part_gen, slot)
      .ok()?
      .load(Ordering::Relaxed);
    if owner_gen == 0 || self.partition_gen_inner(sparse, owner_p) != owner_gen {
      return None;
    }
    if !pin_slot_verified(sparse, hdr.state, hdr.readers, slot, s0) {
      return None;
    }
    if sparse
      .run_u64(hdr.name_hash, slot)
      .ok()?
      .load(Ordering::Acquire)
      != name_hash
      || self.partition_gen_inner(sparse, owner_p) != owner_gen
    {
      release_reader(sparse, hdr.readers, slot);
      return None;
    }
    let payload_len = usize::try_from(
      sparse
        .run_u64(hdr.payload_len, slot)
        .ok()?
        .load(Ordering::Acquire),
    )
    .ok()?;
    Some((owner_p, owner_gen, payload_len))
  }

  /// Claims a free, stale, same-repo, or LRU ref slot for exclusive writing.
  fn claim_ref_slot(
    &self,
    sparse: &SparseObject,
    name_hash: u64,
    owner_partition: usize,
  ) -> Option<(usize, u64)> {
    let hdr = self.runs.ref_headers;
    let target_owner = u64::try_from(owner_partition).ok()?;
    if let Some(claimed) =
      claim_empty_or_retired(sparse, hdr.state, hdr.readers, self.layout.ref_slots)
    {
      return Some(claimed);
    }
    let mut victim: Option<(usize, u64, u64)> = None;
    for slot in 0..self.layout.ref_slots {
      match self.classify_ref_slot(sparse, slot, name_hash, target_owner) {
        SlotCandidate::Skip => {}
        SlotCandidate::Prefer(s0) => {
          if let Some(claimed) = retire_and_claim(sparse, hdr.state, hdr.readers, slot, s0) {
            return Some(claimed);
          }
        }
        SlotCandidate::Live { state: s0, lru } => {
          if victim.is_none_or(|(_, _, best_lru)| lru < best_lru) {
            victim = Some((slot, s0, lru));
          }
        }
      }
    }
    let (slot, s0, _) = victim?;
    retire_and_claim(sparse, hdr.state, hdr.readers, slot, s0)
  }

  /// Classifies ref slot `slot` as skip, preferred replacement (stale/same repo), or live LRU victim.
  fn classify_ref_slot(
    &self,
    sparse: &SparseObject,
    slot: usize,
    name_hash: u64,
    target_owner: u64,
  ) -> SlotCandidate {
    let hdr = self.runs.ref_headers;
    let Some(s0) = load_word(sparse, hdr.state, slot, Ordering::Acquire) else {
      return SlotCandidate::Skip;
    };
    if slot_tag(s0) != SLOT_READY
      || load_word(sparse, hdr.readers, slot, Ordering::Acquire) != Some(0)
    {
      return SlotCandidate::Skip;
    }
    let Some(slot_owner) = load_word(sparse, hdr.owner_partition, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let Some(slot_gen) = load_word(sparse, hdr.owner_part_gen, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let Some(slot_hash) = load_word(sparse, hdr.name_hash, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let stale = usize::try_from(slot_owner)
      .ok()
      .is_none_or(|p| self.partition_gen_inner(sparse, p) != slot_gen);
    if stale || (slot_owner == target_owner && slot_hash == name_hash) {
      return SlotCandidate::Prefer(s0);
    }
    let lru = load_word(sparse, hdr.lru, slot, Ordering::Relaxed).unwrap_or(0);
    SlotCandidate::Live { state: s0, lru }
  }

  /// Opens a pinned read handle to a matching fresh pack wire image in the shared [`SparseObject`].
  fn try_open_pack_inner(
    &self,
    kept: Kept<EdgeCache>,
    key: &PackCacheKey,
    owner_partition: usize,
    owner_part_gen: u64,
  ) -> Option<PackReadGuard> {
    if owner_part_gen == 0 || owner_part_gen != self.partition_gen(owner_partition) {
      return None;
    }
    let sparse = self.sparse.try_borrow().ok()?;
    let key_len = key.encoded.len();
    for slot in 0..self.layout.pack_slots {
      let Some((wire_offset, wire_len)) =
        self.pin_matching_pack_slot(&sparse, slot, key, owner_partition, owner_part_gen, key_len)
      else {
        continue;
      };
      return Some(PackReadGuard {
        cache: kept,
        slot,
        wire_offset,
        wire_len,
      });
    }
    None
  }

  /// Pins pack slot `slot` if it is `READY`, matches `key` (128-bit hash + exact key bytes), and
  /// matches `(owner_partition, owner_part_gen)`.
  fn pin_matching_pack_slot(
    &self,
    sparse: &SparseObject,
    slot: usize,
    key: &PackCacheKey,
    owner_partition: usize,
    owner_part_gen: u64,
    key_len: usize,
  ) -> Option<(usize, usize)> {
    let hdr = self.runs.pack_headers;
    let s0 = sparse
      .run_u64(hdr.state, slot)
      .ok()?
      .load(Ordering::Acquire);
    if slot_tag(s0) != SLOT_READY {
      return None;
    }
    if !pack_header_matches(
      sparse,
      hdr,
      slot,
      key,
      owner_partition,
      owner_part_gen,
      key_len,
    ) {
      return None;
    }
    if !pin_slot_verified(sparse, hdr.state, hdr.readers, slot, s0) {
      return None;
    }
    if !pack_header_matches(
      sparse,
      hdr,
      slot,
      key,
      owner_partition,
      owner_part_gen,
      key_len,
    ) || self.partition_gen_inner(sparse, owner_partition) != owner_part_gen
    {
      release_reader(sparse, hdr.readers, slot);
      return None;
    }
    let base = self.layout.pack_slot_offset(slot)?;
    let mut stored_key = vec![0u8; key_len];
    if sparse.read(base, &mut stored_key).is_err() || stored_key != key.encoded {
      release_reader(sparse, hdr.readers, slot);
      return None;
    }
    let wire_len = usize::try_from(
      sparse
        .run_u64(hdr.wire_len, slot)
        .ok()?
        .load(Ordering::Acquire),
    )
    .ok()?;
    let wire_offset = base.checked_add(key_len)?;
    if key_len.checked_add(wire_len)? > self.layout.pack_slot_bytes {
      release_reader(sparse, hdr.readers, slot);
      return None;
    }
    Some((wire_offset, wire_len))
  }

  /// Begins capturing a cacheable pack wire response into a claimed shared pack slot.
  fn try_begin_pack_inner(
    &self,
    kept: Kept<EdgeCache>,
    key: &PackCacheKey,
    owner_partition: usize,
    owner_part_gen: u64,
  ) -> Option<PackWriteGuard> {
    if owner_part_gen == 0 || owner_part_gen != self.partition_gen(owner_partition) {
      return None;
    }
    let key_len = key.encoded.len();
    if key_len >= self.layout.pack_slot_bytes {
      return None;
    }
    let mut sparse = self.sparse.try_borrow_mut().ok()?;
    let (slot, epoch, evicted) = self.claim_pack_slot(&sparse, key, owner_partition)?;
    let base = self.layout.pack_slot_offset(slot)?;
    if sparse.write(base, &key.encoded).is_err() {
      abort_slot(&sparse, self.runs.pack_headers.state, slot, epoch);
      return None;
    }
    let hdr = self.runs.pack_headers;
    let lru = self.next_lru(&sparse);
    let ok = store_pack_header(
      &sparse,
      hdr,
      slot,
      key,
      (owner_partition, owner_part_gen, key_len, lru),
    );
    if !ok {
      abort_slot(&sparse, hdr.state, slot, epoch);
      return None;
    }
    if evicted {
      if let Ok(word) = sparse.run_u64(self.runs.counters.pack_evictions, self.shard_index) {
        word.fetch_add(1, Ordering::Relaxed);
      }
      let _ = crate::state::with_state(|state| state.count(GIT_PACK_CACHE_EVICTIONS, 1));
    }
    Some(PackWriteGuard {
      cache: kept,
      slot,
      epoch,
      owner_partition,
      owner_part_gen,
      wire_base: base.checked_add(key_len)?,
      wire_cap: self.layout.pack_slot_bytes.saturating_sub(key_len),
      written: 0,
      aborted: false,
      finished: false,
    })
  }

  /// Claims a stale or same-key slot first (reusing already-faulted physical pages), then an empty
  /// or retired slot, and finally the oldest live LRU victim; returns `(slot, new_epoch, evicted)`.
  fn claim_pack_slot(
    &self,
    sparse: &SparseObject,
    key: &PackCacheKey,
    owner_partition: usize,
  ) -> Option<(usize, u64, bool)> {
    let hdr = self.runs.pack_headers;
    let target_owner = u64::try_from(owner_partition).ok()?;
    let mut victim: Option<(usize, u64, u64)> = None;
    for slot in 0..self.layout.pack_slots {
      match self.classify_pack_slot(sparse, slot, key, target_owner) {
        SlotCandidate::Skip => {}
        SlotCandidate::Prefer(s0) => {
          if let Some((claimed, epoch)) = retire_and_claim(sparse, hdr.state, hdr.readers, slot, s0)
          {
            return Some((claimed, epoch, false));
          }
        }
        SlotCandidate::Live { state: s0, lru } => {
          if victim.is_none_or(|(_, _, best_lru)| lru < best_lru) {
            victim = Some((slot, s0, lru));
          }
        }
      }
    }
    if let Some((slot, epoch)) =
      claim_empty_or_retired(sparse, hdr.state, hdr.readers, self.layout.pack_slots)
    {
      return Some((slot, epoch, false));
    }
    let (slot, s0, _) = victim?;
    let (claimed, epoch) = retire_and_claim(sparse, hdr.state, hdr.readers, slot, s0)?;
    Some((claimed, epoch, true))
  }

  /// Classifies pack slot `slot` as skip, preferred replacement (stale/same key), or live LRU victim.
  fn classify_pack_slot(
    &self,
    sparse: &SparseObject,
    slot: usize,
    key: &PackCacheKey,
    target_owner: u64,
  ) -> SlotCandidate {
    let hdr = self.runs.pack_headers;
    let Some(s0) = load_word(sparse, hdr.state, slot, Ordering::Acquire) else {
      return SlotCandidate::Skip;
    };
    if slot_tag(s0) != SLOT_READY
      || load_word(sparse, hdr.readers, slot, Ordering::Acquire) != Some(0)
    {
      return SlotCandidate::Skip;
    }
    let Some(slot_owner) = load_word(sparse, hdr.owner_partition, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let Some(slot_gen) = load_word(sparse, hdr.owner_part_gen, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let stale = usize::try_from(slot_owner)
      .ok()
      .is_none_or(|p| self.partition_gen_inner(sparse, p) != slot_gen);
    let same_key = slot_owner == target_owner
      && load_word(sparse, hdr.key_hash_lo, slot, Ordering::Relaxed) == Some(key.hash_lo)
      && load_word(sparse, hdr.key_hash_hi, slot, Ordering::Relaxed) == Some(key.hash_hi);
    if stale || same_key {
      return SlotCandidate::Prefer(s0);
    }
    let lru = load_word(sparse, hdr.lru, slot, Ordering::Relaxed).unwrap_or(0);
    SlotCandidate::Live { state: s0, lru }
  }

  /// Internal helper reading `partition_gen[partition]` from an already-borrowed `sparse`.
  fn partition_gen_inner(&self, sparse: &SparseObject, partition: usize) -> u64 {
    if partition >= self.layout.shards {
      return 0;
    }
    sparse
      .run_u64(self.runs.part_gens, partition)
      .map_or(0, |word| word.load(Ordering::Acquire))
  }

  /// Reads `len` bytes from `offset` in the shared pack pool into this shard's pre-initialized
  /// scratch buffer (avoiding per-chunk `memset` and heap allocation) and hands the slice to
  /// `emit`.
  fn with_pack_bytes(&self, offset: usize, len: usize, emit: impl FnOnce(&[u8])) -> bool {
    let Ok(sparse) = self.sparse.try_borrow() else {
      return false;
    };
    PACK_READ_SCRATCH.with(|cell| {
      let Ok(mut scratch) = cell.try_borrow_mut() else {
        return false;
      };
      if scratch.len() < len {
        let grow = len.saturating_sub(scratch.len());
        if scratch.try_reserve(grow).is_err() {
          return false;
        }
        scratch.resize(len, 0);
      }
      let Some(dst) = scratch.get_mut(..len) else {
        return false;
      };
      if sparse.read(offset, dst).is_err() {
        return false;
      }
      emit(dst);
      true
    })
  }

  /// Reads `len` bytes from `offset` in the shared pack pool directly into `out`, avoiding any
  /// intermediate scratch copy (used by the cleartext fixed-length `writev` path).
  fn read_pack_into(&self, offset: usize, len: usize, out: &mut Vec<u8>) -> bool {
    let Ok(sparse) = self.sparse.try_borrow() else {
      return false;
    };
    let start = out.len();
    let Some(end) = start.checked_add(len) else {
      return false;
    };
    if out.try_reserve(len).is_err() {
      return false;
    }
    out.resize(end, 0);
    let Some(dst) = out.get_mut(start..end) else {
      out.truncate(start);
      return false;
    };
    if sparse.read(offset, dst).is_err() {
      out.truncate(start);
      return false;
    }
    true
  }

  /// Writes `bytes` into the shared pack pool at `offset`.
  fn write_pack_bytes(&self, offset: usize, bytes: &[u8]) -> bool {
    let Ok(mut sparse) = self.sparse.try_borrow_mut() else {
      return false;
    };
    sparse.write(offset, bytes).is_ok()
  }

  /// Releases a reader pin on pack slot `slot`.
  fn release_pack_reader(&self, slot: usize) {
    if let Ok(sparse) = self.sparse.try_borrow() {
      release_reader(&sparse, self.runs.pack_headers.readers, slot);
    }
  }

  /// Publishes a completed pack capture if `owner_part_gen` is still current.
  fn finish_pack_write(
    &self,
    slot: usize,
    epoch: u64,
    owner_partition: usize,
    owner_part_gen: u64,
    wire_len: usize,
  ) -> bool {
    let Ok(sparse) = self.sparse.try_borrow() else {
      return false;
    };
    let hdr = self.runs.pack_headers;
    if self.partition_gen_inner(&sparse, owner_partition) != owner_part_gen {
      abort_slot(&sparse, hdr.state, slot, epoch);
      return false;
    }
    let Some(len_u64) = u64::try_from(wire_len).ok() else {
      abort_slot(&sparse, hdr.state, slot, epoch);
      return false;
    };
    if let Ok(word) = sparse.run_u64(hdr.wire_len, slot) {
      word.store(len_u64, Ordering::Release);
    } else {
      abort_slot(&sparse, hdr.state, slot, epoch);
      return false;
    }
    publish_slot(&sparse, hdr.state, slot, epoch);
    true
  }

  /// Aborts an unfinished pack write, returning `slot` to `EMPTY`.
  fn abort_pack_write(&self, slot: usize, epoch: u64) {
    if let Ok(sparse) = self.sparse.try_borrow() {
      abort_slot(&sparse, self.runs.pack_headers.state, slot, epoch);
    }
  }
}

/// Pinned lock-free read guard over one immutable cached pack wire image in [`EdgeCache`].
/// Automatically unpins the slot on drop (cancellation safety by construction).
pub(crate) struct PackReadGuard {
  cache: Kept<EdgeCache>,
  slot: usize,
  wire_offset: usize,
  wire_len: usize,
}

impl PackReadGuard {
  /// Total framed wire bytes in this cached pack response.
  pub(crate) fn len(&self) -> usize {
    self.wire_len
  }

  /// Streams up to `max_bytes` starting at `cursor` directly to `emit` through the shard's
  /// pre-initialized scratch buffer (zero per-chunk zero-fill, zero intermediate `Vec` allocation),
  /// returning the number of bytes emitted.
  pub(crate) fn with_chunk(
    &self,
    cursor: usize,
    max_bytes: usize,
    emit: impl FnOnce(&[u8]),
  ) -> Option<usize> {
    if cursor >= self.wire_len {
      return Some(0);
    }
    let take = self.wire_len.saturating_sub(cursor).min(max_bytes);
    let offset = self.wire_offset.checked_add(cursor)?;
    let ok = self
      .cache
      .with(|cache| cache.with_pack_bytes(offset, take, emit))?;
    ok.then_some(take)
  }

  /// Copies up to `max_bytes` starting at `cursor` directly into `out` from the shared pack pool
  /// without an intermediate scratch copy, returning the number of bytes read.
  pub(crate) fn copy_chunk(
    &self,
    cursor: usize,
    max_bytes: usize,
    out: &mut Vec<u8>,
  ) -> Option<usize> {
    if cursor >= self.wire_len {
      return Some(0);
    }
    let take = self.wire_len.saturating_sub(cursor).min(max_bytes);
    let offset = self.wire_offset.checked_add(cursor)?;
    let ok = self
      .cache
      .with(|cache| cache.read_pack_into(offset, take, out))?;
    ok.then_some(take)
  }
}

impl Drop for PackReadGuard {
  fn drop(&mut self) {
    let slot = self.slot;
    let _ = self.cache.with(|cache| cache.release_pack_reader(slot));
  }
}

/// Exclusive lock-free write guard teeing a live upload-pack response into one shared cache slot.
/// Automatically aborts (`WRITING -> EMPTY`) on drop if dropped before [`Self::finish`].
pub(crate) struct PackWriteGuard {
  cache: Kept<EdgeCache>,
  slot: usize,
  epoch: u64,
  owner_partition: usize,
  owner_part_gen: u64,
  wire_base: usize,
  wire_cap: usize,
  written: usize,
  aborted: bool,
  finished: bool,
}

impl PackWriteGuard {
  /// Appends a framed wire chunk to the capture slot; aborts cleanly and releases the slot if the
  /// pack exceeds the slot's derived capacity.
  pub(crate) fn append(&mut self, bytes: &[u8]) {
    if self.aborted || self.finished || bytes.is_empty() {
      return;
    }
    let Some(next_len) = self.written.checked_add(bytes.len()) else {
      self.abort();
      return;
    };
    if next_len > self.wire_cap {
      self.abort();
      return;
    }
    let Some(offset) = self.wire_base.checked_add(self.written) else {
      self.abort();
      return;
    };
    let ok = self
      .cache
      .with(|cache| cache.write_pack_bytes(offset, bytes))
      .unwrap_or(false);
    if ok {
      self.written = next_len;
    } else {
      self.abort();
    }
  }

  /// Aborts the capture immediately, returning the slot to `EMPTY`.
  pub(crate) fn abort(&mut self) {
    if !self.aborted && !self.finished {
      self.aborted = true;
      let (slot, epoch) = (self.slot, self.epoch);
      let _ = self.cache.with(|cache| cache.abort_pack_write(slot, epoch));
    }
  }

  /// Publishes the captured wire image if it remained within budget and the repository's partition
  /// generation did not advance during capture.
  pub(crate) fn finish(mut self) -> bool {
    if self.aborted || self.finished || self.written == 0 {
      self.abort();
      return false;
    }
    self.finished = true;
    let (slot, epoch, owner_p, owner_gen, wire_len) = (
      self.slot,
      self.epoch,
      self.owner_partition,
      self.owner_part_gen,
      self.written,
    );
    self
      .cache
      .with(|cache| cache.finish_pack_write(slot, epoch, owner_p, owner_gen, wire_len))
      .unwrap_or(false)
  }
}

impl Drop for PackWriteGuard {
  fn drop(&mut self) {
    self.abort();
  }
}

/// Format: maximum textual byte length of a Windows SID per MS-DTYP §2.4.2.1
/// (`S-255-281474976710655` = 21 B plus `SID_MAX_SUB_AUTHORITIES` (15) × `-4294967295` (11 B) = 186 B).
const MAX_SID_TEXT_BYTES: usize = 21 + 15 * 11;

/// Derived: geometric growth factor for bounded per-entry policy verdict vectors (CLRS amortized O(N)).
const POLICY_CACHE_GROWTH: usize = 2;

/// Derived: per-entry byte ceiling for [`L1RefEntry::policy_cache`] — enough for `cred_cap`
/// entries carrying full MS-DTYP Windows SIDs, bounded above by `ref_slot_bytes`.
fn policy_cache_byte_cap(cred_cap: usize, ref_slot_bytes: usize) -> usize {
  let per_entry =
    core::mem::size_of::<(Principal, PrincipalPolicy)>().saturating_add(MAX_SID_TEXT_BYTES);
  cred_cap
    .max(1)
    .saturating_mul(per_entry)
    .min(ref_slot_bytes)
}

/// Exact owned heap bytes held by `cache` (`Vec` backing buffer + per-principal heap strings).
fn policy_cache_heap_bytes(cache: &Vec<(Principal, PrincipalPolicy)>) -> usize {
  cache
    .capacity()
    .saturating_mul(core::mem::size_of::<(Principal, PrincipalPolicy)>())
    .saturating_add(cache.iter().fold(0usize, |acc, (principal, _)| {
      acc.saturating_add(crate::vcs_http::hg_cache::principal_heap_bytes(principal))
    }))
}

/// Cached per-principal read and visibility verdicts for one generation-validated [`L1RefEntry`];
/// cleared automatically whenever `owner_part_gen` bumps on push, policy edit, destroy, or yield.
#[derive(Clone, Copy, Debug, Default)]
struct PrincipalPolicy {
  reaches_read: Option<bool>,
  all_refs_visible: Option<bool>,
}

/// One shard-local L1 cached [`RefSnapshot`] with pre-rendered unrestricted `ls-refs` wire answers
/// and bounded per-principal policy verdicts.
/// The rendered query list is bounded in total bytes by the edge's derived `ref_slot_bytes`, and
/// `policy_cache` is bounded by both `cred_cap` entries and [`policy_cache_byte_cap`] heap bytes
/// (including Windows `Principal::Sid` strings).
struct L1RefEntry {
  edge_id: u64,
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
  rendered_ls_refs: Vec<(LsRefsQuery, Vec<u8>)>,
  rendered_ls_refs_bytes: usize,
  policy_cache: Vec<(Principal, PrincipalPolicy)>,
  policy_cache_bytes: usize,
  last_use: u64,
}

impl L1RefEntry {
  /// Returns cached or freshly evaluated `vcs_policy::reaches(..., &[Right::Read])` for
  /// `principal` on this generation-validated snapshot, bounded by `(policy_cap, byte_cap)`
  /// (zero heap allocations on warm hits).
  fn reaches_read(
    &mut self,
    principal: &Principal,
    (policy_cap, byte_cap): (usize, usize),
  ) -> Option<bool> {
    if let Some(cached) = self
      .policy_cache
      .iter()
      .find(|(p, _)| p == principal)
      .and_then(|(_, policy)| policy.reaches_read)
    {
      return Some(cached);
    }
    let allowed = crate::vcs_policy::reaches(
      &self.snapshot.record,
      principal,
      &[crate::vcs_policy::Right::Read],
    )
    .ok()?;
    self.store_policy(principal, (policy_cap, byte_cap), |slot| {
      slot.reaches_read = Some(allowed)
    });
    Some(allowed)
  }

  /// Returns cached or freshly evaluated [`all_refs_visible`] for `principal` on this
  /// generation-validated snapshot, bounded by `(policy_cap, byte_cap)` (eliminates O(refs) policy
  /// scans on warm keep-alive `ls-refs` hits with zero heap allocations).
  fn all_refs_visible(
    &mut self,
    principal: &Principal,
    (policy_cap, byte_cap): (usize, usize),
  ) -> Option<bool> {
    if let Some(cached) = self
      .policy_cache
      .iter()
      .find(|(p, _)| p == principal)
      .and_then(|(_, policy)| policy.all_refs_visible)
    {
      return Some(cached);
    }
    let unrestricted = all_refs_visible(&self.snapshot, principal)?;
    self.store_policy(principal, (policy_cap, byte_cap), |slot| {
      slot.all_refs_visible = Some(unrestricted);
    });
    Some(unrestricted)
  }

  /// Plans whether inserting one principal carrying `sid_bytes` of cloned heap storage fits within
  /// `(policy_cap, byte_cap)`, returning `(should_clear, target_vec_cap)`.
  fn plan_policy_growth(
    &self,
    policy_cap: usize,
    byte_cap: usize,
    sid_bytes: usize,
  ) -> (bool, usize) {
    let elem_size = core::mem::size_of::<(Principal, PrincipalPolicy)>();
    let len = self.policy_cache.len();
    let vec_cap = self.policy_cache.capacity();
    if len >= policy_cap.max(1) {
      return (true, 1);
    }
    let existing_sids = self
      .policy_cache_bytes
      .saturating_sub(vec_cap.saturating_mul(elem_size));
    let desired_cap = if len < vec_cap {
      vec_cap
    } else {
      vec_cap
        .saturating_mul(POLICY_CACHE_GROWTH)
        .clamp(1, policy_cap.max(1))
    };
    let desired_bytes = desired_cap
      .saturating_mul(elem_size)
      .saturating_add(existing_sids)
      .saturating_add(sid_bytes);
    if desired_bytes <= byte_cap {
      return (false, desired_cap);
    }
    let tight_cap = len.saturating_add(1);
    let tight_bytes = tight_cap
      .saturating_mul(elem_size)
      .saturating_add(existing_sids)
      .saturating_add(sid_bytes);
    if tight_bytes <= byte_cap {
      (false, tight_cap)
    } else {
      (true, 1)
    }
  }

  /// Inserts or updates `principal`'s cached policy entry while enforcing both `policy_cap`
  /// entries and `byte_cap` heap bytes (`policy_cache_bytes <= byte_cap`).
  fn store_policy(
    &mut self,
    principal: &Principal,
    (policy_cap, byte_cap): (usize, usize),
    update: impl FnOnce(&mut PrincipalPolicy),
  ) {
    if let Some((_, existing)) = self.policy_cache.iter_mut().find(|(p, _)| p == principal) {
      update(existing);
      return;
    }
    let sid_bytes = crate::vcs_http::hg_cache::principal_cloned_heap_bytes(principal);
    let min_one = core::mem::size_of::<(Principal, PrincipalPolicy)>().saturating_add(sid_bytes);
    if min_one > byte_cap {
      return;
    }
    let (should_clear, target_cap) = self.plan_policy_growth(policy_cap, byte_cap, sid_bytes);
    if should_clear {
      self.policy_cache = Vec::new();
      self.policy_cache_bytes = 0;
    }
    if self.policy_cache.capacity() < target_cap {
      self
        .policy_cache
        .reserve_exact(target_cap.saturating_sub(self.policy_cache.len()));
    }
    let mut entry = PrincipalPolicy::default();
    update(&mut entry);
    self.policy_cache.push((principal.clone(), entry));
    self.policy_cache_bytes = policy_cache_heap_bytes(&self.policy_cache);
    if self.policy_cache_bytes > byte_cap {
      self.policy_cache = Vec::new();
      self.policy_cache_bytes = 0;
    }
  }
}

/// Bounded shard-local L1 cache of deserialized [`RefSnapshot`]s (zero atomic writes on hits).
#[derive(Default)]
struct L1RefTable {
  clock: u64,
  entries: Vec<L1RefEntry>,
}

/// Synchronous invalidation handle for a cached HTTP credential proof: validates in O(1) via
/// `EdgeCache::partition_gen` (`Acquire` load) and live wall-clock expiry so credential
/// revocation, consumer revocation, or expiry takes effect in 0 ns across keep-alive requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CredentialLease {
  /// Edge instance id that recorded the partition generations below.
  pub(crate) edge_id: u64,
  /// Owner partition and live generation of the credential record (`cred_part_gen > 0`).
  pub(crate) cred_partition: usize,
  pub(crate) cred_part_gen: u64,
  /// Optional owner partition and live generation of an enrolled consumer principal.
  pub(crate) consumer_partition: Option<(usize, u64)>,
  /// Optional credential expiry on the Unix wall clock (checked for BOTH Basic and Bearer tokens).
  pub(crate) expires_ns: Option<u64>,
}

/// One shard-local L1 cached positive HTTP credential lookup (never stores raw tokens, only the
/// 32-byte SHA-256 `token_id`, validated by partition generation and live wall clock).
pub(crate) struct CachedCredential {
  /// Proven principal.
  pub(crate) principal: Principal,
  /// Synchronous invalidation lease for connection-local keep-alive reuse (`LastProven`).
  pub(crate) lease: CredentialLease,
}

/// Internal L1 credential entry tagged with the credential and optional consumer partition epochs.
struct L1CredEntry {
  edge_id: u64,
  cred_partition: usize,
  cred_part_gen: u64,
  consumer_partition: Option<(usize, u64)>,
  principal: Principal,
  expires_ns: Option<u64>,
  last_use: u64,
}

/// Bounded shard-local L1 cache of proven HTTP token records.
#[derive(Default)]
struct L1CredTable {
  clock: u64,
  entries: BTreeMap<[u8; 32], L1CredEntry>,
}

/// Shard-local copyable metadata paired with the active [`Kept<EdgeCache>`] handle so hot borrow
/// hooks (`sync_this_shard_generation_in`) and L1 eviction checks avoid borrowing `EdgeCache`.
#[derive(Clone, Copy)]
struct KeptEdge {
  kept: Kept<EdgeCache>,
  edge_id: u64,
  partition_index: usize,
  ref_slots: usize,
  ref_slot_bytes: usize,
  cred_cap: usize,
}

thread_local! {
  /// This shard's kept handle and derived sizing for the active HTTP edge's shared [`EdgeCache`].
  static CACHE_HERE: Cell<Option<KeptEdge>> = const { Cell::new(None) };
  /// Active generation-sync backstop poller task on this shard (unregistered and cancelled on edge
  /// restart so repeated starts in one process never accumulate duplicate pollers).
  static POLLER_TASK: Cell<Option<slates_rt::TaskId>> = const { Cell::new(None) };
  /// This shard's L1 deserialized ref-snapshot cache (zero shared atomic RMWs on hits).
  static L1_REFS: RefCell<L1RefTable> = RefCell::new(L1RefTable::default());
  /// This shard's L1 positive credential cache (validated against partition generations + expiry).
  static L1_CREDS: RefCell<L1CredTable> = RefCell::new(L1CredTable::default());
  /// Last observed `(edge_id, db.next_seq, yielded_repositories.len)` on this shard thread.
  static SHARD_OBSERVED: Cell<(u64, u64, u64)> = const { Cell::new((0, 0, 0)) };
  /// Pre-initialized shard-local scratch buffer for reading warm pack slices out of `SparseObject`
  /// without per-chunk zero-fill or heap allocation.
  static PACK_READ_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Cancels and unregisters any active generation-sync poller previously registered on this shard.
fn clear_generation_poller() {
  if let Some(prev) = POLLER_TASK.with(|cell| cell.replace(None))
    && slates_rt::futures::cancel(prev).is_ok()
  {
    let _ = slates_rt::registry::with_current(|ctx| ctx.unregister_poller(prev));
  }
}

/// Keeps `cache` on this shard for its life and resets any prior shard-local L1 tables and poller.
pub(crate) fn keep_cache_here(cache: EdgeCache) -> Result<Kept<EdgeCache>, RtError> {
  clear_generation_poller();
  let edge_id = cache.edge_id;
  let partition_index = cache.shard_index;
  let ref_slots = cache.layout.ref_slots.max(1);
  let ref_slot_bytes = cache.layout.ref_slot_bytes;
  let cred_cap = cache.cred_cap.max(1);
  let kept = slates_rt::registry::with_current(|context| context.keep(cache))
    .ok_or(RtError::NotOnShardThread)??;
  CACHE_HERE.with(|cell| {
    cell.set(Some(KeptEdge {
      kept,
      edge_id,
      partition_index,
      ref_slots,
      ref_slot_bytes,
      cred_cap,
    }))
  });
  L1_REFS.with(|table| {
    if let Ok(mut guard) = table.try_borrow_mut() {
      guard.entries.clear();
      guard.clock = 0;
    }
  });
  L1_CREDS.with(|table| {
    if let Ok(mut guard) = table.try_borrow_mut() {
      guard.entries.clear();
      guard.clock = 0;
    }
  });
  let (seq, yielded) = current_shard_fingerprint().unwrap_or((0, 0));
  SHARD_OBSERVED.with(|cell| cell.set((edge_id, seq, yielded)));
  Ok(kept)
}

/// Registers a zero-timer backstop runtime poller on this shard that observes `(db.next_seq,
/// yielded_repositories.len)` on every active shard step. Replaces any previous poller cleanly on
/// edge restart so duplicate pollers never accumulate.
pub(crate) fn spawn_generation_poller(partition_index: usize) {
  clear_generation_poller();
  let spawned = slates_rt::futures::spawn(async move {
    if let Some(task) = slates_rt::futures::current_task() {
      let _ = slates_rt::registry::with_current(|ctx| {
        ctx.register_poller(
          task,
          Box::new(move || {
            sync_this_shard_generation(partition_index);
            false
          }),
        )
      });
    }
    slates_rt::futures::idle().await;
  });
  if let Ok(task) = spawned {
    POLLER_TASK.with(|cell| cell.set(Some(task)));
    let _ = slates_rt::futures::detach(task);
  }
}

/// Synchronously checks whether `state`'s DB sequence or yielded-repository count advanced since
/// the last observation on this shard and bumps this partition's shared generation word (`Release`)
/// immediately before any reply leaves. Safe to call while `ShardState` is already borrowed.
#[inline]
pub(crate) fn sync_this_shard_generation_in(state: &crate::state::ShardState) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let seq = state.db.next_seq();
  let yielded = u64::try_from(state.yielded_repositories.len()).unwrap_or(u64::MAX);
  let prev = SHARD_OBSERVED.with(Cell::get);
  if prev == (edge.edge_id, seq, yielded) {
    return;
  }
  SHARD_OBSERVED.with(|cell| cell.set((edge.edge_id, seq, yielded)));
  if prev.0 == edge.edge_id {
    let _ = edge
      .kept
      .with(|cache| cache.bump_partition_gen(edge.partition_index));
  }
}

/// Backstop poller entry point checking whether this shard's DB sequence or yielded-repository
/// count advanced since the last observation; bumps `partition_gen[partition_index]` (`Release`)
/// only when mutated.
pub(crate) fn sync_this_shard_generation(partition_index: usize) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let Some((seq, yielded)) = current_shard_fingerprint() else {
    return;
  };
  let prev = SHARD_OBSERVED.with(Cell::get);
  if prev == (edge.edge_id, seq, yielded) {
    return;
  }
  SHARD_OBSERVED.with(|cell| cell.set((edge.edge_id, seq, yielded)));
  if prev.0 == edge.edge_id {
    let _ = edge
      .kept
      .with(|cache| cache.bump_partition_gen(partition_index));
  }
}

/// Synchronously invalidates the current owner shard's partition generation (called on HTTP
/// `git-receive-pack` completion before flushing the push reply so readers see zero stale window).
pub(crate) fn invalidate_this_partition() {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  if let Some((seq, yielded)) = current_shard_fingerprint() {
    SHARD_OBSERVED.with(|cell| cell.set((edge.edge_id, seq, yielded)));
  }
  let _ = edge
    .kept
    .with(|cache| cache.bump_partition_gen(edge.partition_index));
}

/// Returns this shard's kept [`EdgeCache`] handle, if an HTTP edge initialized one here.
pub(crate) fn cache_here() -> Option<Kept<EdgeCache>> {
  CACHE_HERE.with(Cell::get).map(|edge| edge.kept)
}

/// Returns the current generation of `partition` on the active edge, or `0` when no edge cache is
/// active.
pub(crate) fn partition_gen(partition: usize) -> u64 {
  cache_here()
    .and_then(|kept| kept.with(|cache| cache.partition_gen(partition)))
    .unwrap_or(0)
}

/// Returns summed non-vacuity counters across all shards of the active HTTP edge.
#[cfg(test)]
pub(crate) fn counters_here() -> CacheCounters {
  cache_here()
    .and_then(|kept| kept.with(EdgeCache::counters))
    .unwrap_or_default()
}

/// Returns total protocol v2 `ls-refs` cache hits across all shards of the active HTTP edge.
#[cfg(test)]
pub(crate) fn git_ls_refs_cache_hits() -> u64 {
  counters_here().git_ls_refs_cache_hits
}

/// Returns total pre-framed pack wire-image cache hits across all shards of the active HTTP edge.
#[cfg(test)]
pub(crate) fn git_pack_cache_hits() -> u64 {
  counters_here().git_pack_cache_hits
}

/// Returns total cacheable fresh fetch pack cache misses across all shards of the active HTTP edge.
#[cfg(test)]
pub(crate) fn git_pack_cache_misses() -> u64 {
  counters_here().git_pack_cache_misses
}

/// Records one `ls-refs` cache hit on this shard's padded atomic counter and `ShardState`.
pub(crate) fn record_ls_refs_hit() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.ls_refs_hits));
  }
  let _ = crate::state::with_state(|state| state.count(GIT_LS_REFS_CACHE_HITS, 1));
}

/// Records one `info/refs` cache hit on this shard's padded atomic counter and `ShardState`.
pub(crate) fn record_info_refs_hit() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.info_refs_hits));
  }
  let _ = crate::state::with_state(|state| state.count(GIT_INFO_REFS_CACHE_HITS, 1));
}

/// Records one pack cache hit on this shard's padded atomic counter and `ShardState`.
pub(crate) fn record_pack_hit() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.pack_hits));
  }
  let _ = crate::state::with_state(|state| state.count(GIT_PACK_CACHE_HITS, 1));
}

/// Records one cacheable pack cache miss on this shard's padded atomic counter and `ShardState`.
pub(crate) fn record_pack_miss() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.pack_misses));
  }
  let _ = crate::state::with_state(|state| state.count(GIT_PACK_CACHE_MISSES, 1));
}

/// Publishes `snapshot` from the owner shard into both the shared [`EdgeCache`] and this shard's
/// L1 table.
pub(crate) fn publish_ref_snapshot(
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  if edge
    .kept
    .with(|cache| cache.publish_ref_snapshot(owner_partition, owner_part_gen, &snapshot))
    .is_none()
  {
    return;
  }
  insert_l1_ref(
    edge.edge_id,
    edge.ref_slots,
    owner_partition,
    owner_part_gen,
    snapshot,
  );
}

/// Whether a generation-validated [`RefSnapshot`] for `repo_name` is available for read-anywhere
/// serving on this shard.
pub(crate) fn has_fresh_ref_snapshot(repo_name: &str) -> bool {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return false;
  };
  if l1_ref_is_fresh(edge.kept, edge.edge_id, repo_name) {
    return true;
  }
  edge
    .kept
    .with(|cache| cache.has_ref_snapshot_in_shared(repo_name))
    .unwrap_or(false)
}

/// Returns the cached [`RepositoryRecord`] for `repo_name` if a fresh snapshot exists.
pub(crate) fn cached_record(repo_name: &str) -> Option<RepositoryRecord> {
  with_fresh_ref_snapshot(repo_name, |_, _, entry| entry.snapshot.record.clone())
}

/// Runs `f` with a fresh L1 [`RefSnapshot`] entry and its index for `repo_name`, performing a
/// single L1 lookup on warm hits and loading from the shared [`EdgeCache`] only on L1 misses.
fn with_fresh_ref_snapshot<R>(
  repo_name: &str,
  f: impl FnOnce(KeptEdge, usize, &mut L1RefEntry) -> R,
) -> Option<R> {
  let edge = CACHE_HERE.with(Cell::get)?;
  let mut cb = Some(f);
  let fast = L1_REFS.with(|table| {
    let mut guard = table.try_borrow_mut().ok()?;
    let idx = guard
      .entries
      .iter()
      .position(|entry| entry.snapshot.record.name == repo_name)?;
    let entry = guard.entries.get(idx)?;
    let fresh = entry.edge_id == edge.edge_id
      && entry.owner_part_gen > 0
      && edge.kept.with(|c| c.partition_gen(entry.owner_partition)) == Some(entry.owner_part_gen);
    if !fresh {
      return None;
    }
    guard.clock = guard.clock.saturating_add(1);
    let now = guard.clock;
    let entry = guard.entries.get_mut(idx)?;
    entry.last_use = now;
    cb.take().map(|run| run(edge, idx, entry))
  });
  if fast.is_some() {
    return fast;
  }
  let (owner_p, owner_gen, snapshot) = edge
    .kept
    .with(|cache| cache.load_ref_snapshot(repo_name))
    .flatten()?;
  insert_l1_ref(edge.edge_id, edge.ref_slots, owner_p, owner_gen, snapshot);
  L1_REFS.with(|table| {
    let mut guard = table.try_borrow_mut().ok()?;
    let idx = guard
      .entries
      .iter()
      .position(|entry| entry.snapshot.record.name == repo_name)?;
    guard.clock = guard.clock.saturating_add(1);
    let now = guard.clock;
    let entry = guard.entries.get_mut(idx)?;
    if entry.edge_id != edge.edge_id
      || edge.kept.with(|c| c.partition_gen(entry.owner_partition)) != Some(entry.owner_part_gen)
    {
      return None;
    }
    entry.last_use = now;
    cb.take().map(|run| run(edge, idx, entry))
  })
}

/// Runs `f` with a borrowed fresh `(owner_partition, owner_part_gen, &RefSnapshot)` for
/// `repo_name` without cloning the snapshot's ref list.
pub(crate) fn with_ref_snapshot<R>(
  repo_name: &str,
  f: impl FnOnce(usize, u64, &RefSnapshot) -> R,
) -> Option<R> {
  with_fresh_ref_snapshot(repo_name, |_, _, entry| {
    f(entry.owner_partition, entry.owner_part_gen, &entry.snapshot)
  })
}

/// Zero-allocation fast path for warm protocol v2 `GET`/`HEAD <repo>/info/refs?service=git-upload-pack`:
/// validates `owner_part_gen`, `tool == VcsTool::Git`, and cached `Right::Read` policy verdict,
/// counts one `git_info_refs_cache_hits` after releasing the L1 borrow, and returns the static
/// pre-rendered v2 advertisement slice.
pub(crate) fn fast_info_refs_bytes(
  repo_name: &str,
  principal: &Principal,
  version: Version,
  room: u64,
) -> Option<&'static [u8]> {
  if version != Version::V2 {
    return None;
  }
  let bytes = with_fresh_ref_snapshot(repo_name, |edge, _, entry| {
    if entry.snapshot.record.tool != slates_db::catalog::VcsTool::Git {
      return None;
    }
    let policy_limits = (
      edge.cred_cap,
      policy_cache_byte_cap(edge.cred_cap, edge.ref_slot_bytes),
    );
    if entry.reaches_read(principal, policy_limits) != Some(true) {
      return None;
    }
    super::cache_wire::v2_advertisement_bytes(entry.snapshot.format, room)
  })
  .flatten()?;
  record_info_refs_hit();
  Some(bytes)
}

/// O(1) pre-validated handle into `L1_REFS` for a cached unrestricted protocol v2 `ls-refs` wire
/// response, allowing `Parts` to drop the request head borrow before `writev`-ing the cached body
/// directly with zero clones and zero heap allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreparedLsRefs {
  pub(crate) entry_idx: usize,
  pub(crate) edge_id: u64,
  pub(crate) owner_part_gen: u64,
  pub(crate) query_idx: usize,
  pub(crate) body_len: usize,
}

/// Inserts a rendered unrestricted `ls-refs` wire response into `entry.rendered_ls_refs`, clearing
/// the list whole whenever adding `rendered` would exceed `rendered_budget_bytes`. Returns its
/// index inside `entry.rendered_ls_refs` when cached.
fn cache_rendered_ls_refs(
  entry: &mut L1RefEntry,
  query: LsRefsQuery,
  rendered: Vec<u8>,
  rendered_budget_bytes: usize,
) -> Option<usize> {
  if rendered.len() > rendered_budget_bytes {
    return None;
  }
  let existing_pos = entry
    .rendered_ls_refs
    .iter()
    .position(|(known, _)| known == &query);
  let existing_len = existing_pos
    .and_then(|pos| entry.rendered_ls_refs.get(pos))
    .map_or(0, |(_, bytes)| bytes.len());
  let projected = entry
    .rendered_ls_refs_bytes
    .saturating_sub(existing_len)
    .saturating_add(rendered.len());
  if projected > rendered_budget_bytes {
    entry.rendered_ls_refs.clear();
    entry.rendered_ls_refs_bytes = 0;
  } else if let Some(pos) = existing_pos {
    entry.rendered_ls_refs_bytes = entry
      .rendered_ls_refs_bytes
      .saturating_sub(existing_len)
      .saturating_add(rendered.len());
    if let Some((_, slot)) = entry.rendered_ls_refs.get_mut(pos) {
      *slot = rendered;
    }
    return Some(pos);
  }
  entry.rendered_ls_refs_bytes = entry.rendered_ls_refs_bytes.saturating_add(rendered.len());
  let idx = entry.rendered_ls_refs.len();
  entry.rendered_ls_refs.push((query, rendered));
  Some(idx)
}

/// Zero-allocation fast path preparing an O(1) [`PreparedLsRefs`] handle for warm protocol v2
/// `POST <repo>/git-upload-pack` (`ls-refs`): validates `owner_part_gen`, `tool == VcsTool::Git`,
/// cached `reaches_read` + `all_refs_visible` verdicts, parses the buffered pkt-line body without
/// heap allocation, locates (or renders + caches once) the pre-rendered wire bytes in `L1_REFS`,
/// and counts `git_ls_refs_cache_hits` after releasing the L1 borrow.
pub(crate) fn prepare_fast_ls_refs(
  repo_name: &str,
  principal: &Principal,
  request_bytes: &[u8],
  room: u64,
) -> Option<PreparedLsRefs> {
  let body_len = u64::try_from(request_bytes.len()).ok()?;
  let answer_room = room.checked_sub(body_len)?;
  let prepared = with_fresh_ref_snapshot(repo_name, |edge, entry_idx, entry| {
    if entry.snapshot.record.tool != slates_db::catalog::VcsTool::Git {
      return None;
    }
    let query_ref = super::cache_wire::parse_v2_ls_refs_borrowed(
      request_bytes,
      entry.snapshot.format,
      answer_room,
    )?;
    let policy_limits = (
      edge.cred_cap,
      policy_cache_byte_cap(edge.cred_cap, edge.ref_slot_bytes),
    );
    if entry.reaches_read(principal, policy_limits) != Some(true)
      || entry.all_refs_visible(principal, policy_limits) != Some(true)
    {
      return None;
    }
    if let Some((query_idx, (_, cached))) = entry
      .rendered_ls_refs
      .iter()
      .enumerate()
      .find(|(_, (owned, _))| query_ref.matches(owned))
    {
      return Some(PreparedLsRefs {
        entry_idx,
        edge_id: entry.edge_id,
        owner_part_gen: entry.owner_part_gen,
        query_idx,
        body_len: cached.len(),
      });
    }
    let owned_query = query_ref.to_owned_query();
    let rendered = render_v2_ls_refs(&entry.snapshot, principal, &owned_query, answer_room)?;
    let body_len = rendered.len();
    let query_idx = cache_rendered_ls_refs(entry, owned_query, rendered, edge.ref_slot_bytes)?;
    Some(PreparedLsRefs {
      entry_idx,
      edge_id: entry.edge_id,
      owner_part_gen: entry.owner_part_gen,
      query_idx,
      body_len,
    })
  })
  .flatten()?;
  record_ls_refs_hit();
  Some(prepared)
}

/// Borrows the pre-rendered `ls-refs` wire body slice of `handle` directly from `L1_REFS` in O(1)
/// (zero clones, zero `LargeMapped` allocations, zero map lookups).
pub(crate) fn with_prepared_ls_refs_body<R>(
  handle: PreparedLsRefs,
  emit: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
  L1_REFS.with(|table| {
    let guard = table.try_borrow().ok()?;
    let entry = guard.entries.get(handle.entry_idx)?;
    if entry.edge_id != handle.edge_id || entry.owner_part_gen != handle.owner_part_gen {
      return None;
    }
    let (_, bytes) = entry.rendered_ls_refs.get(handle.query_idx)?;
    if bytes.len() != handle.body_len {
      return None;
    }
    Some(emit(bytes.as_slice()))
  })
}

/// Outcome of inspecting a `POST /git-upload-pack` request directly against the shard-local L1
/// [`RefSnapshot`] without cloning the ref table.
pub(crate) enum PostLookup {
  /// Served completely from the pre-rendered `ls-refs` cache.
  LsRefs(Vec<u8>),
  /// Cacheable fresh fetch with its canonical pack key and snapshot generation.
  PackKey {
    owner_p: usize,
    owner_gen: u64,
    key: PackCacheKey,
  },
  /// Snapshot was present and fresh, but the request is not eligible for `ls-refs` or pack caching.
  Plain,
}

/// Evaluates `ls-refs` and fresh-fetch [`PackCacheKey`] lookup directly against `entry` in a
/// single wire decode without cloning [`RefSnapshot`]. `PackCacheKey` rejects uncacheable fetches
/// before computing [`visible_refs_digest`] so incremental fetches avoid O(refs) scans and hashing.
fn evaluate_l1_post(
  entry: &mut L1RefEntry,
  principal: &Principal,
  (repository, version, request, room): (RepositoryId, Version, &[u8], u64),
  (rendered_budget_bytes, policy_cap): (usize, usize),
) -> PostLookup {
  match parse_cacheable_post(
    repository,
    version,
    entry.snapshot.format,
    request,
    room,
    || visible_refs_digest(&entry.snapshot, principal),
  ) {
    ParsedPost::LsRefs(query) => render_or_reuse_ls_refs(
      entry,
      principal,
      &query,
      room,
      (rendered_budget_bytes, policy_cap),
    )
    .map_or(PostLookup::Plain, PostLookup::LsRefs),
    ParsedPost::PackKey(key) => PostLookup::PackKey {
      owner_p: entry.owner_partition,
      owner_gen: entry.owner_part_gen,
      key,
    },
    ParsedPost::Plain => PostLookup::Plain,
  }
}

/// Renders or reuses a shard-local pre-rendered `ls-refs` wire response directly from `entry`,
/// caching per-principal `all_refs_visible` verdicts and clearing `entry.rendered_ls_refs` whole
/// whenever caching a new unrestricted answer would exceed `rendered_budget_bytes`.
fn render_or_reuse_ls_refs(
  entry: &mut L1RefEntry,
  principal: &Principal,
  query: &LsRefsQuery,
  room: u64,
  (rendered_budget_bytes, policy_cap): (usize, usize),
) -> Option<Vec<u8>> {
  let policy_limits = (
    policy_cap,
    policy_cache_byte_cap(policy_cap, rendered_budget_bytes),
  );
  let unrestricted = entry.all_refs_visible(principal, policy_limits) == Some(true);
  if unrestricted
    && let Some((_, cached)) = entry
      .rendered_ls_refs
      .iter()
      .find(|(known, _)| known == query)
  {
    return Some(cached.clone());
  }
  let rendered = render_v2_ls_refs(&entry.snapshot, principal, query, room)?;
  if unrestricted && rendered.len() <= rendered_budget_bytes {
    let _ = cache_rendered_ls_refs(
      entry,
      query.clone(),
      rendered.clone(),
      rendered_budget_bytes,
    );
  }
  Some(rendered)
}

/// Inspects a `POST /git-upload-pack` request against the fresh L1/shared [`RefSnapshot`] for
/// `repo_name` with zero snapshot cloning; returns `None` only when no fresh snapshot exists yet.
pub(crate) fn lookup_cached_post(
  repo_name: &str,
  principal: &Principal,
  req: (RepositoryId, Version, &[u8], u64),
) -> Option<PostLookup> {
  with_fresh_ref_snapshot(repo_name, |edge, _, entry| {
    evaluate_l1_post(entry, principal, req, (edge.ref_slot_bytes, edge.cred_cap))
  })
}

/// Looks up a pinned [`PackReadGuard`] for `key` at `(owner_partition, owner_part_gen)`.
pub(crate) fn try_open_pack(
  key: &PackCacheKey,
  owner_partition: usize,
  owner_part_gen: u64,
) -> Option<PackReadGuard> {
  let kept = cache_here()?;
  kept
    .with(|cache| cache.try_open_pack_inner(kept, key, owner_partition, owner_part_gen))
    .flatten()
}

/// Claims a [`PackWriteGuard`] to capture a cacheable pack response for `key`.
pub(crate) fn try_begin_pack(
  key: &PackCacheKey,
  owner_partition: usize,
  owner_part_gen: u64,
) -> Option<PackWriteGuard> {
  let kept = cache_here()?;
  kept
    .with(|cache| cache.try_begin_pack_inner(kept, key, owner_partition, owner_part_gen))
    .flatten()
}

/// Returns this shard's active edge id when an HTTP edge cache is initialized here.
pub(crate) fn edge_id_here() -> Option<u64> {
  CACHE_HERE.with(Cell::get).map(|edge| edge.edge_id)
}

/// Validates a [`CredentialLease`] against this shard's live [`EdgeCache`] partition generations
/// (`Acquire` loads; zero shared writes) and only consults `now_ns` when `lease.expires_ns` is
/// `Some(_)`. Returns `false` immediately on edge restart, credential/consumer revocation, or
/// wall-clock expiry.
pub(crate) fn credential_lease_live(
  lease: &CredentialLease,
  now_ns: impl FnOnce() -> Option<u64>,
) -> bool {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return false;
  };
  if edge.edge_id != lease.edge_id || lease.cred_part_gen == 0 {
    return false;
  }
  let gens_live = edge
    .kept
    .with(|cache| {
      cache.partition_gen(lease.cred_partition) == lease.cred_part_gen
        && lease
          .consumer_partition
          .is_none_or(|(p, part_gen)| part_gen > 0 && cache.partition_gen(p) == part_gen)
    })
    .unwrap_or(false);
  if !gens_live {
    return false;
  }
  lease
    .expires_ns
    .is_none_or(|exp| now_ns().is_some_and(|now| now < exp))
}

/// Looks up `token_id` in this shard's L1 credential cache, verifying live partition generations
/// for both the credential record and any owning consumer, and lazily consulting `now_ns` only
/// when the cached credential carries an expiry timestamp.
pub(crate) fn lookup_cached_credential(
  token_id: &[u8; 32],
  now_ns: impl FnOnce() -> Option<u64>,
) -> Option<CachedCredential> {
  let edge = CACHE_HERE.with(Cell::get)?;
  L1_CREDS.with(|table| {
    let mut guard = table.try_borrow_mut().ok()?;
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    let entry = guard.entries.get_mut(token_id)?;
    let lease = CredentialLease {
      edge_id: entry.edge_id,
      cred_partition: entry.cred_partition,
      cred_part_gen: entry.cred_part_gen,
      consumer_partition: entry.consumer_partition,
      expires_ns: entry.expires_ns,
    };
    let gens_live = lease.edge_id == edge.edge_id
      && lease.cred_part_gen > 0
      && edge
        .kept
        .with(|c| {
          c.partition_gen(lease.cred_partition) == lease.cred_part_gen
            && lease
              .consumer_partition
              .is_none_or(|(p, part_gen)| part_gen > 0 && c.partition_gen(p) == part_gen)
        })
        .unwrap_or(false);
    let not_expired = gens_live
      && lease
        .expires_ns
        .is_none_or(|exp| now_ns().is_some_and(|now| now < exp));
    if !not_expired {
      guard.entries.remove(token_id);
      return None;
    }
    entry.last_use = tick;
    Some(CachedCredential {
      principal: entry.principal.clone(),
      lease,
    })
  })
}

/// Inserts a proven live HTTP token into this shard's bounded L1 credential cache.
pub(crate) fn store_cached_credential(
  token_id: [u8; 32],
  (cred_partition, cred_part_gen): (usize, u64),
  consumer_partition: Option<(usize, u64)>,
  principal: Principal,
  expires_ns: Option<u64>,
) {
  let Some(kept) = cache_here() else {
    return;
  };
  let Some((edge_id, cap)) = kept.with(|cache| (cache.edge_id, cache.cred_cap)) else {
    return;
  };
  if cred_part_gen == 0 {
    return;
  }
  L1_CREDS.with(|table| {
    let Ok(mut guard) = table.try_borrow_mut() else {
      return;
    };
    if guard.entries.len() >= cap && !guard.entries.contains_key(&token_id) {
      evict_oldest_cred(&mut guard);
    }
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    guard.entries.insert(
      token_id,
      L1CredEntry {
        edge_id,
        cred_partition,
        cred_part_gen,
        consumer_partition,
        principal,
        expires_ns,
        last_use: tick,
      },
    );
  });
}

/// Checks whether `repo_name` is already fresh in this shard's L1 table.
fn l1_ref_is_fresh(kept: Kept<EdgeCache>, edge_id: u64, repo_name: &str) -> bool {
  L1_REFS.with(|table| {
    let Ok(guard) = table.try_borrow() else {
      return false;
    };
    let Some(entry) = guard
      .entries
      .iter()
      .find(|entry| entry.snapshot.record.name == repo_name)
    else {
      return false;
    };
    entry.edge_id == edge_id
      && entry.owner_part_gen > 0
      && kept.with(|c| c.partition_gen(entry.owner_partition)) == Some(entry.owner_part_gen)
  })
}

/// Inserts `snapshot` into this shard's bounded L1 ref table, evicting the oldest entry at
/// `ref_slots` (derived from [`CacheLayout::ref_slots`]).
fn insert_l1_ref(
  edge_id: u64,
  ref_slots: usize,
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
) {
  L1_REFS.with(|table| {
    let Ok(mut guard) = table.try_borrow_mut() else {
      return;
    };
    guard.clock = guard.clock.saturating_add(1);
    let tick = guard.clock;
    let entry = L1RefEntry {
      edge_id,
      owner_partition,
      owner_part_gen,
      snapshot,
      rendered_ls_refs: Vec::new(),
      rendered_ls_refs_bytes: 0,
      policy_cache: Vec::new(),
      policy_cache_bytes: 0,
      last_use: tick,
    };
    if let Some(existing) = guard
      .entries
      .iter_mut()
      .find(|known| known.snapshot.record.name == entry.snapshot.record.name)
    {
      *existing = entry;
      return;
    }
    if guard.entries.len() >= ref_slots.max(1)
      && let Some((oldest_idx, _)) = guard
        .entries
        .iter()
        .enumerate()
        .min_by_key(|(_, known)| known.last_use)
      && let Some(slot) = guard.entries.get_mut(oldest_idx)
    {
      *slot = entry;
      return;
    }
    guard.entries.push(entry);
  });
}

/// Evicts the least-recently-used entry from `table`.
fn evict_oldest_cred(table: &mut L1CredTable) {
  if let Some(oldest) = table
    .entries
    .iter()
    .min_by_key(|(_, entry)| entry.last_use)
    .map(|(id, _)| *id)
  {
    table.entries.remove(&oldest);
  }
}

/// Reads `(db.next_seq, yielded_repositories.len)` from the current shard's state.
fn current_shard_fingerprint() -> Option<(u64, u64)> {
  crate::state::with_state(|state| {
    let seq = state.db.next_seq();
    let yielded = u64::try_from(state.yielded_repositories.len()).unwrap_or(u64::MAX);
    (seq, yielded)
  })
}

/// Initializes partition generation words to [`INITIAL_PARTITION_GEN`] on freshly created objects.
fn init_header_words(sparse: &SparseObject, layout: &CacheLayout) -> Option<()> {
  let part_gens = sparse.resolve(&layout.part_gens_run).ok()?;
  for idx in 0..layout.shards {
    sparse
      .run_u64(part_gens, idx)
      .ok()?
      .store(INITIAL_PARTITION_GEN, Ordering::Release);
  }
  Some(())
}

/// Declares `N` consecutive 64-bit fields at 8-byte offsets within `count` `CACHE_LINE_BYTES`-strided
/// header records starting at `base`.
fn strided_fields<const N: usize>(base: usize, count: usize) -> [WordRun; N] {
  core::array::from_fn(|field| {
    WordRun::strided(
      base.saturating_add(field.saturating_mul(WORD_BYTES)),
      CACHE_LINE_BYTES,
      count,
      Width::U64,
    )
  })
}

/// Short per-process unique shared-memory name well under macOS's 31-character `shm_open` limit.
fn unique_shm_name(edge_id: u64) -> String {
  /// Format: low 16 bits of PID and 24 bits of edge id keep name <= 17 ASCII bytes.
  const PID_MASK: u32 = 0xFFFF;
  /// Format: low 24 bits of monotonic edge counter.
  const EDGE_MASK: u64 = 0xFF_FFFF;
  format!(
    "sgc-{:04x}-{:06x}",
    std::process::id() & PID_MASK,
    edge_id & EDGE_MASK
  )
}

/// Rounds `value` up to the next multiple of `align` (non-zero).
fn align_up(value: usize, align: usize) -> Option<usize> {
  value.checked_next_multiple_of(align.max(1))
}

/// Extracts the 2-bit state tag from packed word `word`.
const fn slot_tag(word: u64) -> u64 {
  word & SLOT_TAG_MASK
}

/// Extracts the 62-bit epoch from packed word `word`.
const fn slot_epoch(word: u64) -> u64 {
  word >> SLOT_EPOCH_SHIFT
}

/// Packs `(epoch, tag)` into a state word.
const fn pack_state(epoch: u64, tag: u64) -> u64 {
  (epoch << SLOT_EPOCH_SHIFT) | (tag & SLOT_TAG_MASK)
}

/// Classification of an existing slot during claim/eviction scan.
enum SlotCandidate {
  Skip,
  Prefer(u64),
  Live { state: u64, lru: u64 },
}

/// Loads one 64-bit atomic word at `(run, slot)` with `order`.
fn load_word(sparse: &SparseObject, run: RunId, slot: usize, order: Ordering) -> Option<u64> {
  sparse.run_u64(run, slot).ok().map(|w| w.load(order))
}

/// Atomically pins `slot` (`readers += 1`, `SeqCst`) and re-verifies `state == expected_state`.
fn pin_slot_verified(
  sparse: &SparseObject,
  state_run: RunId,
  readers_run: RunId,
  slot: usize,
  expected_state: u64,
) -> bool {
  let (Ok(state_w), Ok(readers_w)) = (
    sparse.run_u64(state_run, slot),
    sparse.run_u64(readers_run, slot),
  ) else {
    return false;
  };
  readers_w.fetch_add(1, Ordering::SeqCst);
  if state_w.load(Ordering::SeqCst) == expected_state {
    return true;
  }
  readers_w.fetch_sub(1, Ordering::Release);
  false
}

/// Decrements `readers` for `slot` (`Release`).
fn release_reader(sparse: &SparseObject, readers_run: RunId, slot: usize) {
  if let Ok(readers_w) = sparse.run_u64(readers_run, slot) {
    readers_w.fetch_sub(1, Ordering::Release);
  }
}

/// Transitions a `WRITING` slot at `epoch` to `READY` (`Release`).
fn publish_slot(sparse: &SparseObject, state_run: RunId, slot: usize, epoch: u64) {
  if let Ok(state_w) = sparse.run_u64(state_run, slot) {
    state_w.store(pack_state(epoch, SLOT_READY), Ordering::Release);
  }
}

/// Transitions a `WRITING` slot at `epoch` back to `EMPTY` (`Release`).
fn abort_slot(sparse: &SparseObject, state_run: RunId, slot: usize, epoch: u64) {
  if let Ok(state_w) = sparse.run_u64(state_run, slot) {
    state_w.store(pack_state(epoch, SLOT_EMPTY), Ordering::Release);
  }
}

/// Scans `0..count` for an `EMPTY` slot or a `RETIRING` slot with `readers == 0` and claims it
/// exclusively as `WRITING`.
fn claim_empty_or_retired(
  sparse: &SparseObject,
  state_run: RunId,
  readers_run: RunId,
  count: usize,
) -> Option<(usize, u64)> {
  for slot in 0..count {
    let (Ok(state_w), Ok(readers_w)) = (
      sparse.run_u64(state_run, slot),
      sparse.run_u64(readers_run, slot),
    ) else {
      continue;
    };
    let s0 = state_w.load(Ordering::Acquire);
    let tag = slot_tag(s0);
    if (tag == SLOT_EMPTY || tag == SLOT_RETIRING) && readers_w.load(Ordering::SeqCst) == 0 {
      let next_epoch = slot_epoch(s0).wrapping_add(1);
      if state_w
        .compare_exchange(
          s0,
          pack_state(next_epoch, SLOT_WRITING),
          Ordering::SeqCst,
          Ordering::Relaxed,
        )
        .is_ok()
      {
        return Some((slot, next_epoch));
      }
    }
  }
  None
}

/// Retires a `READY` slot (`READY -> RETIRING`) and claims it as `WRITING` if `readers == 0`.
fn retire_and_claim(
  sparse: &SparseObject,
  state_run: RunId,
  readers_run: RunId,
  slot: usize,
  s0: u64,
) -> Option<(usize, u64)> {
  let (Ok(state_w), Ok(readers_w)) = (
    sparse.run_u64(state_run, slot),
    sparse.run_u64(readers_run, slot),
  ) else {
    return None;
  };
  let retiring = pack_state(slot_epoch(s0), SLOT_RETIRING);
  if state_w
    .compare_exchange(s0, retiring, Ordering::SeqCst, Ordering::Relaxed)
    .is_err()
  {
    return None;
  }
  if readers_w.load(Ordering::SeqCst) != 0 {
    return None;
  }
  let next_epoch = slot_epoch(s0).wrapping_add(1);
  state_w
    .compare_exchange(
      retiring,
      pack_state(next_epoch, SLOT_WRITING),
      Ordering::SeqCst,
      Ordering::Relaxed,
    )
    .ok()
    .map(|_| (slot, next_epoch))
}

/// Writes a ref snapshot's bytes and header fields into claimed `slot`.
fn write_ref_slot(
  sparse: &mut SparseObject,
  layout: &CacheLayout,
  runs: &ResolvedRuns,
  (slot, _epoch): (usize, u64),
  (name_hash, owner_partition, owner_part_gen): (u64, usize, u64),
  payload: &[u8],
) -> bool {
  let Some(offset) = layout.ref_slot_offset(slot) else {
    return false;
  };
  if sparse.write(offset, payload).is_err() {
    return false;
  }
  let Some(owner_u64) = u64::try_from(owner_partition).ok() else {
    return false;
  };
  let Some(len_u64) = u64::try_from(payload.len()).ok() else {
    return false;
  };
  let lru = sparse
    .run_u64(runs.lru_clock, 0)
    .map_or(1, |w| w.fetch_add(1, Ordering::Relaxed).saturating_add(1));
  let hdr = runs.ref_headers;
  let pairs = [
    (hdr.name_hash, name_hash),
    (hdr.owner_partition, owner_u64),
    (hdr.owner_part_gen, owner_part_gen),
    (hdr.payload_len, len_u64),
    (hdr.lru, lru),
  ];
  for (run, value) in pairs {
    let Ok(word) = sparse.run_u64(run, slot) else {
      return false;
    };
    word.store(value, Ordering::Release);
  }
  true
}

/// Reads `payload_len` bytes from ref snapshot slot `slot`.
fn read_ref_payload(
  sparse: &SparseObject,
  layout: &CacheLayout,
  slot: usize,
  payload_len: usize,
) -> Option<Vec<u8>> {
  if payload_len > layout.ref_slot_bytes {
    return None;
  }
  let offset = layout.ref_slot_offset(slot)?;
  let mut buf = vec![0u8; payload_len];
  sparse.read(offset, &mut buf).ok()?;
  Some(buf)
}

/// Checks whether pack slot `slot`'s header fields match `key` and `(owner_partition, owner_part_gen)`.
fn pack_header_matches(
  sparse: &SparseObject,
  hdr: PackHeaderRuns,
  slot: usize,
  key: &PackCacheKey,
  owner_partition: usize,
  owner_part_gen: u64,
  key_len: usize,
) -> bool {
  let (Some(owner_u64), Some(key_len_u64)) = (
    u64::try_from(owner_partition).ok(),
    u64::try_from(key_len).ok(),
  ) else {
    return false;
  };
  let checks = [
    (hdr.key_hash_lo, key.hash_lo),
    (hdr.key_hash_hi, key.hash_hi),
    (hdr.owner_partition, owner_u64),
    (hdr.owner_part_gen, owner_part_gen),
    (hdr.key_len, key_len_u64),
  ];
  checks.into_iter().all(|(run, expected)| {
    sparse
      .run_u64(run, slot)
      .is_ok_and(|w| w.load(Ordering::Acquire) == expected)
  })
}

/// Stores metadata header fields into claimed pack slot `slot`.
fn store_pack_header(
  sparse: &SparseObject,
  hdr: PackHeaderRuns,
  slot: usize,
  key: &PackCacheKey,
  (owner_partition, owner_part_gen, key_len, lru): (usize, u64, usize, u64),
) -> bool {
  let (Some(owner_u64), Some(key_len_u64)) = (
    u64::try_from(owner_partition).ok(),
    u64::try_from(key_len).ok(),
  ) else {
    return false;
  };
  let pairs = [
    (hdr.key_hash_lo, key.hash_lo),
    (hdr.key_hash_hi, key.hash_hi),
    (hdr.owner_partition, owner_u64),
    (hdr.owner_part_gen, owner_part_gen),
    (hdr.key_len, key_len_u64),
    (hdr.wire_len, 0),
    (hdr.lru, lru),
  ];
  for (run, value) in pairs {
    let Ok(word) = sparse.run_u64(run, slot) else {
      return false;
    };
    word.store(value, Ordering::Release);
  }
  true
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
