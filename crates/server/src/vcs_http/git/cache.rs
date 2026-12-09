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
use slates_wire::Wire;

use crate::config::DaemonConfig;
use crate::vcs_http::git::cache_wire::{
  CachedRef, LsRefsQuery, PackCacheKey, ParsedPost, RefSnapshot, all_refs_visible, decode_snapshot,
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
/// Counter: pre-rendered canonical `ls-refs` wire cache hits served without re-rendering (non-vacuity, Wave-13 Card 7). Format: counter name.
pub(crate) const EDGE_LS_REFS_WIRE_HITS: &str = "vcs_http.git.ls_refs_wire_hits";
/// Counter: warm cached pack wire bytes streamed directly through `PackReadGuard::with_chunk` without `copy_chunk` zero-fill or `Parts::reply` staging (non-vacuity, Wave-13 Card 2/7). Format: counter name.
pub(crate) const EDGE_PACK_ZERO_COPY_BYTES: &str = "vcs_http.git.pack_zero_copy_bytes";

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
  /// Pre-rendered canonical `ls-refs` wire cache hits served without re-rendering.
  pub(crate) git_ls_refs_wire_hits: u64,
  /// Cached pack wire bytes streamed directly via `PackReadGuard::with_chunk` (zero `copy_chunk`).
  pub(crate) git_pack_zero_copy_bytes: u64,
}

/// Resolved [`RunId`]s for the 7 per-shard cache-line-padded counters.
#[derive(Clone, Copy, Debug)]
struct CounterRuns {
  ls_refs_hits: RunId,
  info_refs_hits: RunId,
  pack_hits: RunId,
  pack_misses: RunId,
  pack_evictions: RunId,
  ls_refs_wire_hits: RunId,
  pack_zero_copy_bytes: RunId,
}

/// Resolved [`RunId`]s for the 8 header words of each ref-snapshot slot.
#[derive(Clone, Copy, Debug)]
struct RefHeaderRuns {
  state: RunId,
  readers: RunId,
  name_hash: RunId,
  owner_partition: RunId,
  owner_part_gen: RunId,
  payload_len: RunId,
  wire_len: RunId,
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

/// Resolved [`RunId`]s for the 7 header words of each shared credential slot.
#[derive(Clone, Copy, Debug)]
struct CredHeaderRuns {
  state: RunId,
  readers: RunId,
  token_hash_lo: RunId,
  cred_partition: RunId,
  cred_part_gen: RunId,
  payload_len: RunId,
  lru: RunId,
}

/// Format: count of 64-bit per-shard cache counter fields in one cache-line record.
const COUNTER_FIELDS: usize = 7;
/// Format: count of 64-bit metadata fields in one ref-snapshot slot header record.
const REF_HEADER_FIELDS: usize = 8;
/// Format: count of 64-bit metadata fields in one pack wire-image slot header record.
const PACK_HEADER_FIELDS: usize = 9;
/// Format: count of 64-bit metadata fields in one shared credential slot header record.
const CRED_HEADER_FIELDS: usize = 7;
/// Format: fixed cache-line count per shared credential payload slot (`4 * 128 = 512` bytes:
/// 32-byte token id + consumer/expiry metadata + wire-encoded `Principal`).
const CRED_SLOT_CACHE_LINES: usize = 4;
/// Format: payload byte capacity of one shared credential slot (`CRED_SLOT_CACHE_LINES * CACHE_LINE_BYTES`).
const CRED_SLOT_BYTES: usize = CRED_SLOT_CACHE_LINES * CACHE_LINE_BYTES;
/// Format: version magic tag at byte 0 of an encoded shared credential payload.
const CRED_RECORD_MAGIC: u8 = 1;

/// Validated byte offsets and declared word runs of one edge's shared [`SparseObject`].
#[derive(Clone, Copy, Debug)]
struct CacheLayout {
  shards: usize,
  ref_slots: usize,
  pack_slots: usize,
  cred_slots: usize,
  ref_slot_bytes: usize,
  pack_slot_bytes: usize,
  cred_data_offset: usize,
  ref_data_offset: usize,
  pack_data_offset: usize,
  total_bytes: usize,
  lru_clock_run: WordRun,
  part_gens_run: WordRun,
  counter_runs: [WordRun; COUNTER_FIELDS],
  ref_header_runs: [WordRun; REF_HEADER_FIELDS],
  pack_header_runs: [WordRun; PACK_HEADER_FIELDS],
  cred_header_runs: [WordRun; CRED_HEADER_FIELDS],
}

/// Advances `offset` by `count * stride` with checked overflow.
fn checked_advance(offset: usize, count: usize, stride: usize) -> Option<usize> {
  offset.checked_add(count.checked_mul(stride)?)
}

/// Byte offsets of the cache-line-aligned atomic header tables inside [`CacheLayout`].
struct HeaderOffsets {
  counters: usize,
  ref_headers: usize,
  pack_headers: usize,
  cred_headers: usize,
  end: usize,
}

impl HeaderOffsets {
  /// Computes non-overlapping header table offsets after the `part_gens` table.
  fn derive(shards: usize, ref_slots: usize, pack_slots: usize, cred_slots: usize) -> Option<Self> {
    let counters = checked_advance(CACHE_LINE_BYTES, shards, CACHE_LINE_BYTES)?;
    let ref_headers = checked_advance(counters, shards, CACHE_LINE_BYTES)?;
    let pack_headers = checked_advance(ref_headers, ref_slots, CACHE_LINE_BYTES)?;
    let cred_headers = checked_advance(pack_headers, pack_slots, CACHE_LINE_BYTES)?;
    let end = checked_advance(cred_headers, cred_slots, CACHE_LINE_BYTES)?;
    Some(Self {
      counters,
      ref_headers,
      pack_headers,
      cred_headers,
      end,
    })
  }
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
    let cred_slots = ref_slots.max(1);
    let ref_slot_bytes = align_up(ref_slot_bytes.max(page), page)?;
    let pack_slot_bytes = align_up(pack_slot_bytes.max(page), page)?;
    let headers = HeaderOffsets::derive(shards, ref_slots, pack_slots, cred_slots)?;

    let cred_data_offset = align_up(headers.end, CACHE_LINE_BYTES)?;
    let cred_data_end = checked_advance(cred_data_offset, cred_slots, CRED_SLOT_BYTES)?;
    let ref_data_offset = align_up(cred_data_end, page)?;
    let pack_data_offset = checked_advance(ref_data_offset, ref_slots, ref_slot_bytes)?;
    let total_bytes = checked_advance(pack_data_offset, pack_slots, pack_slot_bytes)?;

    Some(Self {
      shards,
      ref_slots,
      pack_slots,
      cred_slots,
      ref_slot_bytes,
      pack_slot_bytes,
      cred_data_offset,
      ref_data_offset,
      pack_data_offset,
      total_bytes,
      lru_clock_run: WordRun::one(0, Width::U64),
      part_gens_run: WordRun::strided(CACHE_LINE_BYTES, CACHE_LINE_BYTES, shards, Width::U64),
      counter_runs: strided_fields::<COUNTER_FIELDS>(headers.counters, shards),
      ref_header_runs: strided_fields::<REF_HEADER_FIELDS>(headers.ref_headers, ref_slots),
      pack_header_runs: strided_fields::<PACK_HEADER_FIELDS>(headers.pack_headers, pack_slots),
      cred_header_runs: strided_fields::<CRED_HEADER_FIELDS>(headers.cred_headers, cred_slots),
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
    for run in self.cred_header_runs {
      words = words.with(run);
    }
    words
  }

  /// Byte offset of shared credential slot `slot`'s payload area.
  fn cred_slot_offset(&self, slot: usize) -> Option<usize> {
    if slot >= self.cred_slots {
      return None;
    }
    self
      .cred_data_offset
      .checked_add(slot.checked_mul(CRED_SLOT_BYTES)?)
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
  cred_headers: CredHeaderRuns,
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
      cred_headers: resolve_cred_header_runs(sparse, layout.cred_header_runs)?,
    })
  }
}

/// Resolves the 7 per-shard cache counter runs.
fn resolve_counter_runs(
  sparse: &SparseObject,
  [c0, c1, c2, c3, c4, c5, c6]: [WordRun; COUNTER_FIELDS],
) -> Option<CounterRuns> {
  Some(CounterRuns {
    ls_refs_hits: sparse.resolve(&c0).ok()?,
    info_refs_hits: sparse.resolve(&c1).ok()?,
    pack_hits: sparse.resolve(&c2).ok()?,
    pack_misses: sparse.resolve(&c3).ok()?,
    pack_evictions: sparse.resolve(&c4).ok()?,
    ls_refs_wire_hits: sparse.resolve(&c5).ok()?,
    pack_zero_copy_bytes: sparse.resolve(&c6).ok()?,
  })
}

/// Resolves the 8 ref-snapshot slot header runs.
fn resolve_ref_header_runs(
  sparse: &SparseObject,
  [r0, r1, r2, r3, r4, r5, r6, r7]: [WordRun; REF_HEADER_FIELDS],
) -> Option<RefHeaderRuns> {
  Some(RefHeaderRuns {
    state: sparse.resolve(&r0).ok()?,
    readers: sparse.resolve(&r1).ok()?,
    name_hash: sparse.resolve(&r2).ok()?,
    owner_partition: sparse.resolve(&r3).ok()?,
    owner_part_gen: sparse.resolve(&r4).ok()?,
    payload_len: sparse.resolve(&r5).ok()?,
    wire_len: sparse.resolve(&r6).ok()?,
    lru: sparse.resolve(&r7).ok()?,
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

/// Resolves the 7 shared credential slot header runs.
fn resolve_cred_header_runs(
  sparse: &SparseObject,
  [k0, k1, k2, k3, k4, k5, k6]: [WordRun; CRED_HEADER_FIELDS],
) -> Option<CredHeaderRuns> {
  Some(CredHeaderRuns {
    state: sparse.resolve(&k0).ok()?,
    readers: sparse.resolve(&k1).ok()?,
    token_hash_lo: sparse.resolve(&k2).ok()?,
    cred_partition: sparse.resolve(&k3).ok()?,
    cred_part_gen: sparse.resolve(&k4).ok()?,
    payload_len: sparse.resolve(&k5).ok()?,
    lru: sparse.resolve(&k6).ok()?,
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

  /// Increments this shard's cache-line-padded counter by `delta` (`Relaxed`; zero contention).
  fn count_local_by(&self, run: RunId, delta: u64) {
    if delta > 0
      && let Ok(sparse) = self.sparse.try_borrow()
      && let Ok(word) = sparse.run_u64(run, self.shard_index)
    {
      word.fetch_add(delta, Ordering::Relaxed);
    }
  }

  /// Increments this shard's cache-line-padded counter by 1 (`Relaxed`; zero cross-core contention).
  fn count_local(&self, run: RunId) {
    self.count_local_by(run, 1);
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
      git_ls_refs_wire_hits: sum(self.runs.counters.ls_refs_wire_hits),
      git_pack_zero_copy_bytes: sum(self.runs.counters.pack_zero_copy_bytes),
    }
  }

  /// Advances the global LRU clock on cache installation (never called on hits).
  fn next_lru(&self, sparse: &SparseObject) -> u64 {
    sparse.run_u64(self.runs.lru_clock, 0).map_or(1, |word| {
      word.fetch_add(1, Ordering::Relaxed).saturating_add(1)
    })
  }

  /// Publishes `snapshot` for `owner_partition` at `owner_part_gen` into the shared ref directory
  /// together with pre-rendered canonical unrestricted `ls-refs` wire payloads when they fit.
  /// Returns `Some(pre_rendered)` on publish, `None` if serialized bytes exceed the slot ceiling or
  /// all slots are pinned by active readers.
  fn publish_ref_snapshot_with_wire(
    &self,
    owner_partition: usize,
    owner_part_gen: u64,
    snapshot: &RefSnapshot,
  ) -> Option<Vec<(LsRefsQuery, Vec<u8>)>> {
    if owner_part_gen == 0 || owner_part_gen != self.partition_gen(owner_partition) {
      return None;
    }
    let payload = encode_snapshot(snapshot)?;
    if payload.len() > self.layout.ref_slot_bytes {
      return None;
    }
    let wire_room = self.layout.ref_slot_bytes.saturating_sub(payload.len());
    let (pre_rendered, trailer) = pre_render_canonical_wire(snapshot, wire_room);
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, snapshot.record.name.as_bytes());
    let mut sparse = self.sparse.try_borrow_mut().ok()?;
    let (slot, epoch) = self.claim_ref_slot(&sparse, name_hash, owner_partition)?;
    let mut claimed = ClaimedSlotGuard::new(&mut sparse, self.runs.ref_headers.state, slot, epoch);
    let written = write_ref_slot(
      claimed.sparse_mut(),
      &self.layout,
      &self.runs,
      (slot, epoch),
      (name_hash, owner_partition, owner_part_gen),
      (&payload, &trailer),
    );
    if !written || self.partition_gen_inner(claimed.sparse(), owner_partition) != owner_part_gen {
      return None;
    }
    claimed.publish();
    Some(pre_rendered)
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
    self
      .publish_ref_snapshot_with_wire(owner_partition, owner_part_gen, snapshot)
      .is_some()
  }

  /// Loads a fresh [`RefSnapshot`] and any pre-rendered canonical `ls-refs` wire answers matching
  /// `repo_name` from the shared ref directory, checking exact repository name equality and live
  /// `partition_gen[owner_partition]`.
  fn load_ref_snapshot_with_wire(&self, repo_name: &str) -> Option<LoadedRefSnapshot> {
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, repo_name.as_bytes());
    let sparse = self.sparse.try_borrow().ok()?;
    for slot in 0..self.layout.ref_slots {
      let Some((_pin, owner_partition, owner_part_gen, payload_len, wire_len)) =
        self.pin_matching_ref_slot(&sparse, slot, name_hash)
      else {
        continue;
      };
      let decoded = read_ref_payload(&sparse, &self.layout, slot, payload_len)
        .and_then(|bytes| decode_snapshot(&bytes))
        .filter(|snap| snap.record.name == repo_name);
      let pre_rendered = if decoded.is_some() && wire_len > 0 {
        read_ref_wire_trailer(&sparse, &self.layout, slot, payload_len, wire_len)
          .map(|bytes| decode_canonical_wire_trailer(&bytes))
          .unwrap_or_default()
      } else {
        Vec::new()
      };
      if let Some(snapshot) = decoded {
        return Some((owner_partition, owner_part_gen, snapshot, pre_rendered));
      }
    }
    None
  }

  /// Loads a fresh [`RefSnapshot`] matching `repo_name` from the shared ref directory, checking
  /// exact repository name equality and live `partition_gen[owner_partition]`.
  #[cfg(test)]
  pub(crate) fn load_ref_snapshot(&self, repo_name: &str) -> Option<(usize, u64, RefSnapshot)> {
    let (owner_p, owner_gen, snapshot, _) = self.load_ref_snapshot_with_wire(repo_name)?;
    Some((owner_p, owner_gen, snapshot))
  }

  /// Checks whether a live `RefSnapshot` for `repo_name` is present in the shared ref directory.
  fn has_ref_snapshot_in_shared(&self, repo_name: &str) -> bool {
    let (name_hash, _) = hash_128(REPO_NAME_DOMAIN, repo_name.as_bytes());
    let Ok(sparse) = self.sparse.try_borrow() else {
      return false;
    };
    for slot in 0..self.layout.ref_slots {
      let Some((_pin, _, _, payload_len, _)) = self.pin_matching_ref_slot(&sparse, slot, name_hash)
      else {
        continue;
      };
      let matched = read_ref_payload(&sparse, &self.layout, slot, payload_len)
        .and_then(|bytes| decode_snapshot(&bytes))
        .is_some_and(|snap| snap.record.name == repo_name);
      if matched {
        return true;
      }
    }
    false
  }

  /// Pins ref slot `slot` if it is `READY`, matches `name_hash`, and its partition generation is
  /// still live. The returned [`SlotPinGuard`] unpins automatically on drop, preventing leaks on
  /// any `?` early return.
  fn pin_matching_ref_slot<'a>(
    &self,
    sparse: &'a SparseObject,
    slot: usize,
    name_hash: u64,
  ) -> Option<(SlotPinGuard<'a>, usize, u64, usize, usize)> {
    let hdr = self.runs.ref_headers;
    let s0 = load_word(sparse, hdr.state, slot, Ordering::Acquire)?;
    if slot_tag(s0) != SLOT_READY
      || load_word(sparse, hdr.name_hash, slot, Ordering::Relaxed) != Some(name_hash)
    {
      return None;
    }
    let owner_p = usize::try_from(load_word(
      sparse,
      hdr.owner_partition,
      slot,
      Ordering::Relaxed,
    )?)
    .ok()?;
    let owner_gen = load_word(sparse, hdr.owner_part_gen, slot, Ordering::Relaxed)?;
    if owner_gen == 0 || self.partition_gen_inner(sparse, owner_p) != owner_gen {
      return None;
    }
    if !pin_slot_verified(sparse, hdr.state, hdr.readers, slot, s0) {
      return None;
    }
    let pin = SlotPinGuard::new(sparse, hdr.readers, slot);
    if load_word(sparse, hdr.name_hash, slot, Ordering::Acquire) != Some(name_hash)
      || self.partition_gen_inner(sparse, owner_p) != owner_gen
    {
      return None;
    }
    let payload_len =
      usize::try_from(load_word(sparse, hdr.payload_len, slot, Ordering::Acquire)?).ok()?;
    let wire_len =
      usize::try_from(load_word(sparse, hdr.wire_len, slot, Ordering::Acquire)?).ok()?;
    if payload_len.checked_add(wire_len)? > self.layout.ref_slot_bytes {
      return None;
    }
    Some((pin, owner_p, owner_gen, payload_len, wire_len))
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
      let Some((pin, wire_offset, wire_len)) =
        self.pin_matching_pack_slot(&sparse, slot, key, owner_partition, owner_part_gen, key_len)
      else {
        continue;
      };
      pin.disarm();
      return Some(PackReadGuard {
        cache: kept,
        slot,
        wire_offset,
        wire_len,
        zero_copy_bytes: Cell::new(0),
      });
    }
    None
  }

  /// Pins pack slot `slot` if it is `READY`, matches `key` (128-bit hash + exact key bytes), and
  /// matches `(owner_partition, owner_part_gen)`. The returned [`SlotPinGuard`] unpins
  /// automatically on drop unless disarmed for [`PackReadGuard`] handoff.
  fn pin_matching_pack_slot<'a>(
    &self,
    sparse: &'a SparseObject,
    slot: usize,
    key: &PackCacheKey,
    owner_partition: usize,
    owner_part_gen: u64,
    key_len: usize,
  ) -> Option<(SlotPinGuard<'a>, usize, usize)> {
    let hdr = self.runs.pack_headers;
    let s0 = load_word(sparse, hdr.state, slot, Ordering::Acquire)?;
    if slot_tag(s0) != SLOT_READY
      || !pack_header_matches(
        sparse,
        hdr,
        slot,
        key,
        owner_partition,
        owner_part_gen,
        key_len,
      )
    {
      return None;
    }
    if !pin_slot_verified(sparse, hdr.state, hdr.readers, slot, s0) {
      return None;
    }
    let pin = SlotPinGuard::new(sparse, hdr.readers, slot);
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
      return None;
    }
    let base = self.layout.pack_slot_offset(slot)?;
    let mut stored_key = vec![0u8; key_len];
    if sparse.read(base, &mut stored_key).is_err() || stored_key != key.encoded {
      return None;
    }
    let wire_len =
      usize::try_from(load_word(sparse, hdr.wire_len, slot, Ordering::Acquire)?).ok()?;
    let wire_offset = base.checked_add(key_len)?;
    if key_len.checked_add(wire_len)? > self.layout.pack_slot_bytes {
      return None;
    }
    Some((pin, wire_offset, wire_len))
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
    let hdr = self.runs.pack_headers;
    let mut claimed = ClaimedSlotGuard::new(&mut sparse, hdr.state, slot, epoch);
    let base = self.layout.pack_slot_offset(slot)?;
    let wire_base = base.checked_add(key_len)?;
    claimed.sparse_mut().write(base, &key.encoded).ok()?;
    let lru = self.next_lru(claimed.sparse());
    if !store_pack_header(
      claimed.sparse(),
      hdr,
      slot,
      key,
      (owner_partition, owner_part_gen, key_len, lru),
    ) {
      return None;
    }
    if evicted {
      if let Ok(word) = claimed
        .sparse()
        .run_u64(self.runs.counters.pack_evictions, self.shard_index)
      {
        word.fetch_add(1, Ordering::Relaxed);
      }
      let _ = crate::state::with_state(|state| state.count(GIT_PACK_CACHE_EVICTIONS, 1));
    }
    claimed.disarm();
    Some(PackWriteGuard {
      cache: kept,
      slot,
      epoch,
      owner_partition,
      owner_part_gen,
      wire_base,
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

  /// Publishes a proven live credential into the lock-free shared credential directory so sibling
  /// shards hit `try_prepare_fast` on request #1 without re-querying the credential partition.
  /// Every read still re-verifies `partition_gen` (`Acquire`) for both credential and consumer
  /// partitions (zero stale auth window).
  fn publish_credential(
    &self,
    token_id: &[u8; 32],
    (cred_partition, cred_part_gen): (usize, u64),
    consumer_partition: Option<(usize, u64)>,
    principal: &Principal,
    expires_ns: Option<u64>,
  ) {
    if !self.cred_gens_live((cred_partition, cred_part_gen), consumer_partition) {
      return;
    }
    let Some(payload) =
      encode_shared_credential(token_id, consumer_partition, principal, expires_ns)
    else {
      return;
    };
    if payload.len() > CRED_SLOT_BYTES {
      return;
    }
    let token_hash_lo = token_hash_lo(token_id);
    let Ok(mut sparse) = self.sparse.try_borrow_mut() else {
      return;
    };
    let Some((slot, epoch)) = self.claim_cred_slot(&sparse, token_hash_lo, cred_partition) else {
      return;
    };
    let mut claimed = ClaimedSlotGuard::new(&mut sparse, self.runs.cred_headers.state, slot, epoch);
    let written = write_cred_slot(
      claimed.sparse_mut(),
      &self.layout,
      &self.runs,
      slot,
      (token_hash_lo, cred_partition, cred_part_gen),
      &payload,
    );
    let still_live = written
      && self.partition_gen_inner(claimed.sparse(), cred_partition) == cred_part_gen
      && consumer_partition.is_none_or(|(p, gen_v)| {
        gen_v > 0 && self.partition_gen_inner(claimed.sparse(), p) == gen_v
      });
    if still_live {
      claimed.publish();
    }
  }

  /// Loads a generation-validated credential for `token_id` from the shared credential directory,
  /// verifying constant-time 32-byte `token_id` equality and live `partition_gen` (`Acquire`) for
  /// both the credential partition and any consumer partition.
  fn load_credential(&self, token_id: &[u8; 32]) -> Option<SharedCredRecord> {
    let hash_lo = token_hash_lo(token_id);
    let sparse = self.sparse.try_borrow().ok()?;
    for slot in 0..self.layout.cred_slots {
      let Some((_pin, cred_p, cred_gen, payload_len)) =
        self.pin_matching_cred_slot(&sparse, slot, hash_lo)
      else {
        continue;
      };
      let decoded = read_cred_payload(&sparse, &self.layout, slot, payload_len)
        .and_then(|bytes| decode_shared_credential(&bytes))
        .filter(|(stored_id, _, _, _)| crate::landing::constant_time_eq(stored_id, token_id));
      let Some((_, consumer_partition, principal, expires_ns)) = decoded else {
        continue;
      };
      if self.cred_gens_live((cred_p, cred_gen), consumer_partition) {
        return Some(SharedCredRecord {
          cred_partition: cred_p,
          cred_part_gen: cred_gen,
          consumer_partition,
          principal,
          expires_ns,
        });
      }
    }
    None
  }

  /// Checks live `Acquire` partition generations for a credential and its optional consumer.
  fn cred_gens_live(
    &self,
    (cred_partition, cred_part_gen): (usize, u64),
    consumer_partition: Option<(usize, u64)>,
  ) -> bool {
    cred_part_gen > 0
      && self.partition_gen(cred_partition) == cred_part_gen
      && consumer_partition.is_none_or(|(p, gen_v)| gen_v > 0 && self.partition_gen(p) == gen_v)
  }

  /// Pins shared credential slot `slot` if `READY`, matching `token_hash_lo`, and live on
  /// `cred_partition`. The returned [`SlotPinGuard`] unpins automatically on drop, preventing
  /// reader-pin leaks on any `?` early return.
  fn pin_matching_cred_slot<'a>(
    &self,
    sparse: &'a SparseObject,
    slot: usize,
    hash_lo: u64,
  ) -> Option<(SlotPinGuard<'a>, usize, u64, usize)> {
    let hdr = self.runs.cred_headers;
    let s0 = load_word(sparse, hdr.state, slot, Ordering::Acquire)?;
    if slot_tag(s0) != SLOT_READY
      || load_word(sparse, hdr.token_hash_lo, slot, Ordering::Relaxed) != Some(hash_lo)
    {
      return None;
    }
    let cred_p = usize::try_from(load_word(
      sparse,
      hdr.cred_partition,
      slot,
      Ordering::Relaxed,
    )?)
    .ok()?;
    let cred_gen = load_word(sparse, hdr.cred_part_gen, slot, Ordering::Relaxed)?;
    if cred_gen == 0 || self.partition_gen_inner(sparse, cred_p) != cred_gen {
      return None;
    }
    if !pin_slot_verified(sparse, hdr.state, hdr.readers, slot, s0) {
      return None;
    }
    let pin = SlotPinGuard::new(sparse, hdr.readers, slot);
    if load_word(sparse, hdr.token_hash_lo, slot, Ordering::Acquire) != Some(hash_lo)
      || self.partition_gen_inner(sparse, cred_p) != cred_gen
    {
      return None;
    }
    let payload_len =
      usize::try_from(load_word(sparse, hdr.payload_len, slot, Ordering::Acquire)?).ok()?;
    if payload_len > CRED_SLOT_BYTES {
      return None;
    }
    Some((pin, cred_p, cred_gen, payload_len))
  }

  /// Claims a stale or same-token slot first (reusing already-faulted slots without duplicating
  /// entries), then an empty or retired slot, and finally the oldest live LRU victim.
  fn claim_cred_slot(
    &self,
    sparse: &SparseObject,
    hash_lo: u64,
    cred_partition: usize,
  ) -> Option<(usize, u64)> {
    let hdr = self.runs.cred_headers;
    let target_p = u64::try_from(cred_partition).ok()?;
    let mut victim: Option<(usize, u64, u64)> = None;
    for slot in 0..self.layout.cred_slots {
      match self.classify_cred_slot(sparse, slot, hash_lo, target_p) {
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
    if let Some(claimed) =
      claim_empty_or_retired(sparse, hdr.state, hdr.readers, self.layout.cred_slots)
    {
      return Some(claimed);
    }
    let (slot, s0, _) = victim?;
    retire_and_claim(sparse, hdr.state, hdr.readers, slot, s0)
  }

  /// Classifies shared credential slot `slot` as skip, preferred replacement, or live LRU victim.
  fn classify_cred_slot(
    &self,
    sparse: &SparseObject,
    slot: usize,
    hash_lo: u64,
    target_p: u64,
  ) -> SlotCandidate {
    let hdr = self.runs.cred_headers;
    let Some(s0) = load_word(sparse, hdr.state, slot, Ordering::Acquire) else {
      return SlotCandidate::Skip;
    };
    if slot_tag(s0) != SLOT_READY
      || load_word(sparse, hdr.readers, slot, Ordering::Acquire) != Some(0)
    {
      return SlotCandidate::Skip;
    }
    let Some(slot_p) = load_word(sparse, hdr.cred_partition, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let Some(slot_gen) = load_word(sparse, hdr.cred_part_gen, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let Some(slot_hash) = load_word(sparse, hdr.token_hash_lo, slot, Ordering::Relaxed) else {
      return SlotCandidate::Skip;
    };
    let stale = usize::try_from(slot_p)
      .ok()
      .is_none_or(|p| self.partition_gen_inner(sparse, p) != slot_gen);
    if stale || (slot_p == target_p && slot_hash == hash_lo) {
      return SlotCandidate::Prefer(s0);
    }
    let lru = load_word(sparse, hdr.lru, slot, Ordering::Relaxed).unwrap_or(0);
    SlotCandidate::Live { state: s0, lru }
  }

  /// Aborts an unfinished pack write, returning `slot` to `EMPTY`.
  fn abort_pack_write(&self, slot: usize, epoch: u64) {
    if let Ok(sparse) = self.sparse.try_borrow() {
      abort_slot(&sparse, self.runs.pack_headers.state, slot, epoch);
    }
  }
}

/// RAII reader pin over one shared [`EdgeCache`] slot: calls [`release_reader`] automatically on
/// drop unless disarmed for [`PackReadGuard`] handoff, eliminating reader-pin leaks on `?`.
struct SlotPinGuard<'a> {
  sparse: &'a SparseObject,
  readers_run: RunId,
  slot: usize,
  armed: bool,
}

impl<'a> SlotPinGuard<'a> {
  fn new(sparse: &'a SparseObject, readers_run: RunId, slot: usize) -> Self {
    Self {
      sparse,
      readers_run,
      slot,
      armed: true,
    }
  }

  /// Transfers ownership of the reader pin to a longer-lived guard (e.g. [`PackReadGuard`]).
  fn disarm(mut self) {
    self.armed = false;
  }
}

impl Drop for SlotPinGuard<'_> {
  fn drop(&mut self) {
    if self.armed {
      release_reader(self.sparse, self.readers_run, self.slot);
    }
  }
}

/// RAII exclusive writer claim over one shared [`EdgeCache`] slot: calls [`abort_slot`] on drop
/// unless published via [`Self::publish`] or disarmed for [`PackWriteGuard`] handoff, eliminating
/// permanent `SLOT_WRITING` leaks on `?` early returns.
struct ClaimedSlotGuard<'a> {
  sparse: &'a mut SparseObject,
  state_run: RunId,
  slot: usize,
  epoch: u64,
  armed: bool,
}

impl<'a> ClaimedSlotGuard<'a> {
  fn new(sparse: &'a mut SparseObject, state_run: RunId, slot: usize, epoch: u64) -> Self {
    Self {
      sparse,
      state_run,
      slot,
      epoch,
      armed: true,
    }
  }

  fn sparse(&self) -> &SparseObject {
    self.sparse
  }

  fn sparse_mut(&mut self) -> &mut SparseObject {
    self.sparse
  }

  /// Transitions the claimed slot from `SLOT_WRITING` to `SLOT_READY` and disarms abort-on-drop.
  fn publish(mut self) {
    self.armed = false;
    publish_slot(self.sparse, self.state_run, self.slot, self.epoch);
  }

  /// Transfers ownership of the `SLOT_WRITING` claim to [`PackWriteGuard`].
  fn disarm(mut self) {
    self.armed = false;
  }
}

impl Drop for ClaimedSlotGuard<'_> {
  fn drop(&mut self) {
    if self.armed {
      abort_slot(self.sparse, self.state_run, self.slot, self.epoch);
    }
  }
}

/// Pinned lock-free read guard over one immutable cached pack wire image in [`EdgeCache`].
/// Automatically unpins the slot, flushes accumulated `EDGE_PACK_ZERO_COPY_BYTES` once (avoiding
/// per-chunk `with_state` hook storms), and trims `PACK_READ_SCRATCH` on drop.
pub(crate) struct PackReadGuard {
  cache: Kept<EdgeCache>,
  slot: usize,
  wire_offset: usize,
  wire_len: usize,
  zero_copy_bytes: Cell<u64>,
}

impl PackReadGuard {
  /// Total framed wire bytes in this cached pack response.
  pub(crate) fn len(&self) -> usize {
    self.wire_len
  }

  /// Streams up to `max_bytes` starting at `cursor` directly to `emit` through the shard's
  /// pre-initialized scratch buffer (zero per-chunk zero-fill, zero intermediate `Vec` allocation),
  /// accumulating emitted bytes locally for a single counter flush on drop.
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
    if ok && let Ok(bytes) = u64::try_from(take) {
      self
        .zero_copy_bytes
        .set(self.zero_copy_bytes.get().saturating_add(bytes));
    }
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
    let bytes = self.zero_copy_bytes.get();
    let _ = self.cache.with(|cache| {
      if bytes > 0 {
        cache.count_local_by(cache.runs.counters.pack_zero_copy_bytes, bytes);
      }
      cache.release_pack_reader(slot);
    });
    if bytes > 0 {
      let _ = crate::state::with_state(|state| state.count(EDGE_PACK_ZERO_COPY_BYTES, bytes));
    }
    trim_pack_read_scratch();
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
  /// Last observed `(edge_id, db.next_seq, yielded_repositories_epoch, yielded_repositories.len)`
  /// on this shard thread.
  static SHARD_OBSERVED: Cell<(u64, u64, u64, usize)> = const { Cell::new((0, 0, 0, 0)) };
  /// Pre-initialized shard-local scratch buffer for reading warm pack slices out of `SparseObject`
  /// without per-chunk zero-fill or heap allocation; trimmed to `KEEP_ALIVE_BUF_CAP` on stream end.
  static PACK_READ_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Clears and shrinks this shard's pack-read scratch buffer back to at most `KEEP_ALIVE_BUF_CAP`
/// once a warm pack stream ends or the edge restarts so idle shards never retain multi-MiB scratch.
fn trim_pack_read_scratch() {
  PACK_READ_SCRATCH.with(|cell| {
    if let Ok(mut scratch) = cell.try_borrow_mut() {
      if scratch.capacity() > slates_http_edge::connection::KEEP_ALIVE_BUF_CAP {
        *scratch = Vec::new();
      } else {
        scratch.clear();
      }
    }
  });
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
  trim_pack_read_scratch();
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
  let (seq, epoch, len) = current_shard_fingerprint().unwrap_or((0, 0, 0));
  SHARD_OBSERVED.with(|cell| cell.set((edge_id, seq, epoch, len)));
  Ok(kept)
}

/// Registers a zero-timer backstop runtime poller on this shard that observes `(db.next_seq,
/// yielded_repositories_epoch, yielded_repositories.len)` on every active shard step. Replaces any
/// previous poller cleanly on edge restart so duplicate pollers never accumulate.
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

/// Synchronously checks whether `state`'s DB sequence or yielded-repository state advanced since
/// the last observation on this shard and bumps this partition's shared generation word (`Release`)
/// immediately before any reply leaves. Safe to call while `ShardState` is already borrowed.
#[inline]
pub(crate) fn sync_this_shard_generation_in(state: &crate::state::ShardState) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let next = (
    edge.edge_id,
    state.db.next_seq(),
    state.yielded_repositories_epoch(),
    state.yielded_repositories.len(),
  );
  let prev = SHARD_OBSERVED.with(Cell::get);
  if prev == next {
    return;
  }
  SHARD_OBSERVED.with(|cell| cell.set(next));
  if prev.0 == edge.edge_id {
    let _ = edge
      .kept
      .with(|cache| cache.bump_partition_gen(edge.partition_index));
  }
}

/// Backstop poller entry point checking whether this shard's DB sequence or yielded-repository
/// state advanced since the last observation; bumps `partition_gen[partition_index]` (`Release`)
/// only when mutated.
pub(crate) fn sync_this_shard_generation(partition_index: usize) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let Some((seq, epoch, len)) = current_shard_fingerprint() else {
    return;
  };
  let next = (edge.edge_id, seq, epoch, len);
  let prev = SHARD_OBSERVED.with(Cell::get);
  if prev == next {
    return;
  }
  SHARD_OBSERVED.with(|cell| cell.set(next));
  if prev.0 == edge.edge_id {
    let _ = edge
      .kept
      .with(|cache| cache.bump_partition_gen(partition_index));
  }
}

/// Synchronously ensures this owner shard's partition generation advanced for a completed HTTP
/// `git-receive-pack` push (without double-bumping when `sync_this_shard_generation_in` already
/// bumped it on `try_with_state` exit), then eagerly refreshes ONLY `mutated_repo` into
/// `EdgeCache` with pre-rendered canonical `ls-refs` wire payloads so post-push `git ls-remote`
/// and `git fetch` hit `try_prepare_fast` immediately on any shard in O(1) repos.
pub(crate) fn invalidate_this_partition(mutated_repo: Option<RepositoryId>) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let already_bumped = match current_shard_fingerprint() {
    Some((seq, epoch, len)) => {
      let next = (edge.edge_id, seq, epoch, len);
      let prev = SHARD_OBSERVED.with(Cell::get);
      if prev == next {
        mutated_repo.is_some()
      } else {
        SHARD_OBSERVED.with(|cell| cell.set(next));
        false
      }
    }
    None => false,
  };
  let target_gen = if already_bumped {
    edge
      .kept
      .with(|cache| cache.partition_gen(edge.partition_index))
  } else {
    edge
      .kept
      .with(|cache| cache.bump_partition_gen(edge.partition_index))
  };
  let Some(new_gen) = target_gen.filter(|&gen_v| gen_v > 0) else {
    return;
  };
  if let Some(repo_id) = mutated_repo {
    let prev_refs = collect_repo_l1_refs(edge.edge_id, edge.partition_index, repo_id);
    let _ = refresh_repo_snapshot_at_gen(edge, new_gen, repo_id, &prev_refs);
  }
}

/// Incrementally refreshes `repo_id`'s cached [`RefSnapshot`] and pre-rendered canonical `ls-refs`
/// wire image on its owner shard at the current live partition generation (reusing peeled tag OIDs
/// for unchanged refs so let-go tag windows never trigger store reads).
#[cfg(test)]
pub(crate) fn refresh_repo_snapshot_after_push(repo_id: RepositoryId) -> bool {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return false;
  };
  let prev_refs = collect_repo_l1_refs(edge.edge_id, edge.partition_index, repo_id);
  let current_gen = edge
    .kept
    .with(|cache| cache.partition_gen(edge.partition_index))
    .unwrap_or(0);
  if current_gen == 0 {
    return false;
  }
  refresh_repo_snapshot_at_gen(edge, current_gen, repo_id, &prev_refs)
}

/// Collects previously cached refs for one repository in `L1_REFS` owned by `partition`.
fn collect_repo_l1_refs(edge_id: u64, partition: usize, repo_id: RepositoryId) -> Vec<CachedRef> {
  L1_REFS.with(|table| {
    let Ok(guard) = table.try_borrow() else {
      return Vec::new();
    };
    guard
      .entries
      .iter()
      .find(|entry| {
        entry.edge_id == edge_id
          && entry.owner_partition == partition
          && entry.snapshot.record.id == repo_id
      })
      .map(|entry| entry.snapshot.refs.clone())
      .unwrap_or_default()
  })
}

/// Refreshes one repository's [`RefSnapshot`] incrementally at `target_gen` and publishes it
/// (with pre-rendered canonical `ls-refs` wire bytes) into `EdgeCache` and `L1_REFS`.
fn refresh_repo_snapshot_at_gen(
  edge: KeptEdge,
  target_gen: u64,
  repo_id: RepositoryId,
  prev_refs: &[CachedRef],
) -> bool {
  let Some(refreshed) =
    crate::state::with_state(|state| build_incremental_ref_snapshot(state, repo_id, prev_refs))
      .flatten()
  else {
    return false;
  };
  if edge
    .kept
    .with(|cache| cache.partition_gen(edge.partition_index))
    != Some(target_gen)
  {
    return false;
  }
  publish_ref_snapshot(edge.partition_index, target_gen, refreshed);
  true
}

/// Rebuilds `repo_id`'s unfiltered [`RefSnapshot`] on its owner shard while reusing `prev_refs`'s
/// already-peeled tag targets for every ref whose tip OID did not change.
fn build_incremental_ref_snapshot(
  state: &mut crate::state::ShardState,
  repo_id: RepositoryId,
  prev_refs: &[CachedRef],
) -> Option<RefSnapshot> {
  use slates_git::store::{NamedRef, StoreGraph};
  if state.yielded_repositories.contains(&repo_id) {
    return None;
  }
  state.vcs_stores.git_ref(repo_id)?;
  let record = state.db.partition().repositories().repository(repo_id)?;
  let head = crate::git_push::ref_of(record.default_branch.as_deref()?)?;
  let record = record.clone();
  let mut all_refs: Vec<(Vec<u8>, u64)> = state
    .db
    .partition()
    .repositories()
    .branches(repo_id, "")
    .filter_map(|(name, green)| {
      Some((
        crate::git_push::ref_of(name)?,
        crate::vcs_store::green_key(green),
      ))
    })
    .collect();
  all_refs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
  let named: Vec<NamedRef<'_>> = all_refs
    .iter()
    .map(|(name, green)| NamedRef {
      name,
      green: *green,
    })
    .collect();
  let admittable = crate::vcs_store::admittable_room(state);
  crate::vcs_store::within_known_room(state, admittable, |stores| {
    let (content, store) = stores.git_ref(repo_id)?;
    let graph = StoreGraph::new(&store.repository, content, &named);
    let resolved = resolve_incremental_refs(&graph, &all_refs, prev_refs);
    if graph.fault().is_some() {
      return None;
    }
    Some(RefSnapshot {
      record,
      head,
      format: store.repository.format(),
      refs: resolved,
    })
  })
}

/// Resolves each `(name, green)` against `graph`, reusing `prev_refs`'s peeled OID whenever
/// `(name, oid)` is unchanged and peeling only new or updated refs.
fn resolve_incremental_refs(
  graph: &slates_git::store::StoreGraph<'_>,
  all_refs: &[(Vec<u8>, u64)],
  prev_refs: &[CachedRef],
) -> Vec<CachedRef> {
  use slates_git::negotiation::Graph;
  let mut resolved = Vec::with_capacity(all_refs.len());
  for (name, green) in all_refs {
    let Some(node) = graph.head(*green) else {
      continue;
    };
    let oid = graph.id(node);
    let reused_peeled = prev_refs
      .binary_search_by(|known| known.name.as_slice().cmp(name.as_slice()))
      .ok()
      .and_then(|idx| prev_refs.get(idx))
      .filter(|known| known.oid == oid)
      .map(|known| known.peeled);
    let peeled = reused_peeled.unwrap_or_else(|| peel_tag_oid_incremental(graph, node));
    resolved.push(CachedRef {
      name: name.clone(),
      oid,
      peeled,
    });
  }
  resolved
}

/// Recursively peels an annotated tag object in `graph` with Floyd's cycle check (mirroring
/// `slates_git::upload::refs::peeled_node`), returning `None` for non-tags or cycles.
fn peel_tag_oid_incremental(
  graph: &slates_git::store::StoreGraph<'_>,
  node: u64,
) -> Option<slates_git::object_name::ObjectId> {
  use slates_git::negotiation::Graph;
  use slates_git::object_name::Kind;
  let mut slow = node;
  let mut fast = node;
  while graph.kind(fast) == Kind::Tag {
    fast = graph.target(fast)?;
    if graph.kind(fast) != Kind::Tag {
      break;
    }
    fast = graph.target(fast)?;
    slow = graph.target(slow)?;
    if slow == fast {
      return None;
    }
  }
  (fast != node).then(|| graph.id(fast))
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

/// Returns total pre-rendered canonical `ls-refs` wire cache hits across all shards of the active
/// HTTP edge (non-vacuity, Wave-13 Card 7).
#[cfg(test)]
pub(crate) fn edge_ls_refs_wire_hits() -> u64 {
  counters_here().git_ls_refs_wire_hits
}

/// Returns total warm pack wire bytes streamed via `PackReadGuard::with_chunk` across all shards
/// of the active HTTP edge (non-vacuity, Wave-13 Card 2/7).
#[cfg(test)]
pub(crate) fn edge_pack_zero_copy_bytes() -> u64 {
  counters_here().git_pack_zero_copy_bytes
}

/// Records one `ls-refs` cache hit on this shard's padded atomic counter and `ShardState`.
pub(crate) fn record_ls_refs_hit() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.ls_refs_hits));
  }
  let _ = crate::state::with_state(|state| state.count(GIT_LS_REFS_CACHE_HITS, 1));
}

/// Records one pre-rendered canonical `ls-refs` wire cache hit (no re-render) on this shard.
pub(crate) fn record_ls_refs_wire_hit() {
  if let Some(kept) = cache_here() {
    let _ = kept.with(|cache| cache.count_local(cache.runs.counters.ls_refs_wire_hits));
  }
  let _ = crate::state::with_state(|state| state.count(EDGE_LS_REFS_WIRE_HITS, 1));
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

/// Publishes `snapshot` from the owner shard into both the shared [`EdgeCache`] (with pre-rendered
/// canonical `ls-refs` wire payloads) and this shard's L1 table.
pub(crate) fn publish_ref_snapshot(
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
) {
  let Some(edge) = CACHE_HERE.with(Cell::get) else {
    return;
  };
  let Some(pre_rendered) = edge
    .kept
    .with(|cache| cache.publish_ref_snapshot_with_wire(owner_partition, owner_part_gen, &snapshot))
    .flatten()
  else {
    return;
  };
  insert_l1_ref_with_wire(
    edge.edge_id,
    (edge.ref_slots, edge.ref_slot_bytes),
    owner_partition,
    owner_part_gen,
    snapshot,
    pre_rendered,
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
  let (owner_p, owner_gen, snapshot, pre_rendered) = edge
    .kept
    .with(|cache| cache.load_ref_snapshot_with_wire(repo_name))
    .flatten()?;
  insert_l1_ref_with_wire(
    edge.edge_id,
    (edge.ref_slots, edge.ref_slot_bytes),
    owner_p,
    owner_gen,
    snapshot,
    pre_rendered,
  );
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
/// and counts `git_ls_refs_cache_hits` (plus `edge_ls_refs_wire_hits` when served directly from
/// a pre-rendered wire slot without re-rendering) after releasing the L1 borrow.
pub(crate) fn prepare_fast_ls_refs(
  repo_name: &str,
  principal: &Principal,
  request_bytes: &[u8],
  room: u64,
) -> Option<PreparedLsRefs> {
  let body_len = u64::try_from(request_bytes.len()).ok()?;
  let answer_room = room.checked_sub(body_len)?;
  let (prepared, wire_hit) = with_fresh_ref_snapshot(repo_name, |edge, entry_idx, entry| {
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
      if u64::try_from(cached.len()).is_ok_and(|len| len <= answer_room) {
        return Some((
          PreparedLsRefs {
            entry_idx,
            edge_id: entry.edge_id,
            owner_part_gen: entry.owner_part_gen,
            query_idx,
            body_len: cached.len(),
          },
          true,
        ));
      }
      return None;
    }
    let owned_query = query_ref.to_owned_query();
    let rendered = render_v2_ls_refs(&entry.snapshot, principal, &owned_query, answer_room)?;
    let body_len = rendered.len();
    let query_idx = cache_rendered_ls_refs(entry, owned_query, rendered, edge.ref_slot_bytes)?;
    Some((
      PreparedLsRefs {
        entry_idx,
        edge_id: entry.edge_id,
        owner_part_gen: entry.owner_part_gen,
        query_idx,
        body_len,
      },
      false,
    ))
  })
  .flatten()?;
  record_ls_refs_hit();
  if wire_hit {
    record_ls_refs_wire_hit();
  }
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
/// Returns `(lookup, wire_hit)` where `wire_hit` is `true` when an unrestricted pre-rendered
/// `ls-refs` wire response was served without re-rendering.
fn evaluate_l1_post(
  entry: &mut L1RefEntry,
  principal: &Principal,
  (repository, version, request, room): (RepositoryId, Version, &[u8], u64),
  (rendered_budget_bytes, policy_cap): (usize, usize),
) -> (PostLookup, bool) {
  match parse_cacheable_post(
    repository,
    version,
    entry.snapshot.format,
    request,
    room,
    || visible_refs_digest(&entry.snapshot, principal),
  ) {
    ParsedPost::LsRefs(query) => match render_or_reuse_ls_refs(
      entry,
      principal,
      &query,
      room,
      (rendered_budget_bytes, policy_cap),
    ) {
      Some((bytes, wire_hit)) => (PostLookup::LsRefs(bytes), wire_hit),
      None => (PostLookup::Plain, false),
    },
    ParsedPost::PackKey(key) => (
      PostLookup::PackKey {
        owner_p: entry.owner_partition,
        owner_gen: entry.owner_part_gen,
        key,
      },
      false,
    ),
    ParsedPost::Plain => (PostLookup::Plain, false),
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
) -> Option<(Vec<u8>, bool)> {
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
    && u64::try_from(cached.len()).is_ok_and(|len| len <= room)
  {
    return Some((cached.clone(), true));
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
  Some((rendered, false))
}

/// Inspects a `POST /git-upload-pack` request against the fresh L1/shared [`RefSnapshot`] for
/// `repo_name` with zero snapshot cloning; returns `None` only when no fresh snapshot exists yet.
pub(crate) fn lookup_cached_post(
  repo_name: &str,
  principal: &Principal,
  req: (RepositoryId, Version, &[u8], u64),
) -> Option<PostLookup> {
  let (lookup, wire_hit) = with_fresh_ref_snapshot(repo_name, |edge, _, entry| {
    evaluate_l1_post(entry, principal, req, (edge.ref_slot_bytes, edge.cred_cap))
  })?;
  if wire_hit {
    record_ls_refs_wire_hit();
  }
  Some(lookup)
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

/// Decoded generation-validated credential record loaded from the shared [`EdgeCache`] pool.
struct SharedCredRecord {
  cred_partition: usize,
  cred_part_gen: u64,
  consumer_partition: Option<(usize, u64)>,
  principal: Principal,
  expires_ns: Option<u64>,
}

/// Looks up `token_id` in this shard's L1 credential cache, falling back on L1 miss to the
/// lock-free shared [`EdgeCache`] credential directory (promoting into L1 on hit), verifying
/// live `Acquire` partition generations for both the credential and any owning consumer and
/// checking `now_ns` whenever `expires_ns` is `Some(_)`.
pub(crate) fn lookup_cached_credential(
  token_id: &[u8; 32],
  now_ns: impl FnOnce() -> Option<u64>,
) -> Option<CachedCredential> {
  let edge = CACHE_HERE.with(Cell::get)?;
  let mut now_fn = Some(now_ns);
  let l1_hit = lookup_l1_credential(edge, token_id, &mut now_fn);
  if l1_hit.is_some() {
    return l1_hit;
  }
  let shared = edge
    .kept
    .with(|cache| cache.load_credential(token_id))
    .flatten()?;
  let not_expired = shared
    .expires_ns
    .is_none_or(|exp| now_fn.take().and_then(|f| f()).is_some_and(|now| now < exp));
  if !not_expired {
    return None;
  }
  insert_l1_credential(
    edge.edge_id,
    edge.cred_cap,
    *token_id,
    (shared.cred_partition, shared.cred_part_gen),
    shared.consumer_partition,
    shared.principal.clone(),
    shared.expires_ns,
  );
  Some(CachedCredential {
    principal: shared.principal,
    lease: CredentialLease {
      edge_id: edge.edge_id,
      cred_partition: shared.cred_partition,
      cred_part_gen: shared.cred_part_gen,
      consumer_partition: shared.consumer_partition,
      expires_ns: shared.expires_ns,
    },
  })
}

/// Looks up `token_id` strictly inside this shard's L1 credential map, evicting stale/expired
/// entries immediately.
fn lookup_l1_credential<F: FnOnce() -> Option<u64>>(
  edge: KeptEdge,
  token_id: &[u8; 32],
  now_fn: &mut Option<F>,
) -> Option<CachedCredential> {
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
      && edge
        .kept
        .with(|c| {
          c.cred_gens_live(
            (lease.cred_partition, lease.cred_part_gen),
            lease.consumer_partition,
          )
        })
        .unwrap_or(false);
    let not_expired = gens_live
      && lease
        .expires_ns
        .is_none_or(|exp| now_fn.take().and_then(|f| f()).is_some_and(|now| now < exp));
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

/// Inserts a proven live HTTP token into both this shard's bounded L1 credential cache and the
/// lock-free shared [`EdgeCache`] credential directory so sibling shards authenticate request #1
/// without an async credential-partition hop.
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
  let Some((edge_id, cap)) = kept.with(|cache| {
    cache.publish_credential(
      &token_id,
      (cred_partition, cred_part_gen),
      consumer_partition,
      &principal,
      expires_ns,
    );
    (cache.edge_id, cache.cred_cap)
  }) else {
    return;
  };
  if cred_part_gen == 0 {
    return;
  }
  insert_l1_credential(
    edge_id,
    cap,
    token_id,
    (cred_partition, cred_part_gen),
    consumer_partition,
    principal,
    expires_ns,
  );
}

/// Inserts a validated credential into this shard's bounded L1 credential table.
fn insert_l1_credential(
  edge_id: u64,
  cap: usize,
  token_id: [u8; 32],
  (cred_partition, cred_part_gen): (usize, u64),
  consumer_partition: Option<(usize, u64)>,
  principal: Principal,
  expires_ns: Option<u64>,
) {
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

/// Inserts `snapshot` into this shard's bounded L1 ref table without pre-rendered wire entries
/// (kept for direct L1 unit tests).
#[cfg(test)]
fn insert_l1_ref(
  edge_id: u64,
  ref_slots: usize,
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
) {
  insert_l1_ref_with_wire(
    edge_id,
    (ref_slots, 0),
    owner_partition,
    owner_part_gen,
    snapshot,
    Vec::new(),
  );
}

/// Inserts `snapshot` and any pre-rendered canonical `ls-refs` wire responses into this shard's
/// bounded L1 ref table, evicting the oldest entry at `ref_slots` (derived from
/// [`CacheLayout::ref_slots`]) and keeping `rendered_ls_refs_bytes <= ref_slot_bytes`.
fn insert_l1_ref_with_wire(
  edge_id: u64,
  (ref_slots, ref_slot_bytes): (usize, usize),
  owner_partition: usize,
  owner_part_gen: u64,
  snapshot: RefSnapshot,
  pre_rendered: Vec<(LsRefsQuery, Vec<u8>)>,
) {
  let mut rendered_ls_refs = Vec::with_capacity(pre_rendered.len());
  let mut rendered_ls_refs_bytes = 0usize;
  for (query, bytes) in pre_rendered {
    let projected = rendered_ls_refs_bytes.saturating_add(bytes.len());
    if projected <= ref_slot_bytes {
      rendered_ls_refs_bytes = projected;
      rendered_ls_refs.push((query, bytes));
    }
  }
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
      rendered_ls_refs,
      rendered_ls_refs_bytes,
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

/// Reads `(db.next_seq, yielded_repositories_epoch, yielded_repositories.len)` from the current
/// shard's state.
fn current_shard_fingerprint() -> Option<(u64, u64, usize)> {
  crate::state::with_state(|state| {
    (
      state.db.next_seq(),
      state.yielded_repositories_epoch(),
      state.yielded_repositories.len(),
    )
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

/// Format: 4-byte magic prefix for pre-rendered canonical `ls-refs` wire trailers in shared ref
/// slots (`SLWR` = Slates `ls-refs` wire).
const CANONICAL_WIRE_MAGIC: [u8; 4] = *b"SLWR";

/// Format: 4-byte magic plus 1-byte entry count at the start of a canonical wire trailer.
const CANONICAL_WIRE_HEADER_BYTES: usize = 5;

/// Format: 1-byte canonical query kind plus 4-byte little-endian body length per trailer entry.
const CANONICAL_WIRE_ENTRY_HEADER_BYTES: usize = 5;

/// Format: canonical `git ls-remote` / mirror protocol v2 query (`peel`, `symrefs`, `unborn`,
/// prefix `""`).
const CANONICAL_KIND_LS_REMOTE_UNBORN: u8 = 0;

/// Format: canonical `git fetch` / `git clone` protocol v2 query (`peel`, `symrefs`, `unborn`,
/// prefixes `HEAD`, `refs/heads/`, `refs/tags/`).
const CANONICAL_KIND_FETCH_UNBORN: u8 = 1;

/// Format: canonical `ls-refs` protocol v2 query without `unborn` (`peel`, `symrefs`, prefix `""`).
const CANONICAL_KIND_LS_REMOTE_PLAIN: u8 = 2;

/// Format: canonical `git ls-remote --heads --tags` protocol v2 query (`peel`, `symrefs`, `unborn`,
/// prefixes `refs/heads/`, `refs/tags/`).
const CANONICAL_KIND_LS_REMOTE_HEADS_TAGS: u8 = 3;

/// Format: ordered canonical `ls-refs` query kinds pre-rendered on publish into the shared ref slot.
const CANONICAL_WIRE_KINDS: [u8; 4] = [
  CANONICAL_KIND_LS_REMOTE_UNBORN,
  CANONICAL_KIND_LS_REMOTE_HEADS_TAGS,
  CANONICAL_KIND_FETCH_UNBORN,
  CANONICAL_KIND_LS_REMOTE_PLAIN,
];

/// Maps a canonical wire trailer kind byte to its normalized [`LsRefsQuery`].
fn canonical_ls_refs_query(kind: u8) -> Option<LsRefsQuery> {
  match kind {
    CANONICAL_KIND_LS_REMOTE_UNBORN => Some(LsRefsQuery {
      peel: true,
      symrefs: true,
      unborn: true,
      prefixes: vec![Vec::new()],
    }),
    CANONICAL_KIND_FETCH_UNBORN => Some(LsRefsQuery {
      peel: true,
      symrefs: true,
      unborn: true,
      prefixes: vec![
        b"HEAD".to_vec(),
        b"refs/heads/".to_vec(),
        b"refs/tags/".to_vec(),
      ],
    }),
    CANONICAL_KIND_LS_REMOTE_PLAIN => Some(LsRefsQuery {
      peel: true,
      symrefs: true,
      unborn: false,
      prefixes: vec![Vec::new()],
    }),
    CANONICAL_KIND_LS_REMOTE_HEADS_TAGS => Some(LsRefsQuery {
      peel: true,
      symrefs: true,
      unborn: true,
      prefixes: vec![b"refs/heads/".to_vec(), b"refs/tags/".to_vec()],
    }),
    _ => None,
  }
}

/// Pre-renders unrestricted canonical protocol v2 `ls-refs` wire answers for `snapshot` when its
/// owner sees every ref and the serialized trailer fits within `wire_room`. Returns both the
/// decoded `(LsRefsQuery, Vec<u8>)` table for the publisher's `L1_REFS` and the compact shared
/// trailer bytes written right after `RefSnapshot` in the shared ref slot.
fn pre_render_canonical_wire(
  snapshot: &RefSnapshot,
  wire_room: usize,
) -> (Vec<(LsRefsQuery, Vec<u8>)>, Vec<u8>) {
  if snapshot.record.tool != slates_db::catalog::VcsTool::Git
    || wire_room <= CANONICAL_WIRE_HEADER_BYTES
    || all_refs_visible(snapshot, &snapshot.record.owner) != Some(true)
  {
    return (Vec::new(), Vec::new());
  }
  let mut entries = Vec::with_capacity(CANONICAL_WIRE_KINDS.len());
  let mut used = CANONICAL_WIRE_HEADER_BYTES;
  for kind in CANONICAL_WIRE_KINDS {
    if let Some((query, rendered, needed)) = render_one_canonical_wire(snapshot, kind)
      && used.saturating_add(needed) <= wire_room
    {
      used = used.saturating_add(needed);
      entries.push((kind, query, rendered));
    }
  }
  encode_canonical_wire_trailer(entries, used)
}

/// Renders one canonical `ls-refs` wire response for `kind` and returns `(query, bytes,
/// entry_bytes)` when it encodes cleanly within 32-bit framing.
fn render_one_canonical_wire(
  snapshot: &RefSnapshot,
  kind: u8,
) -> Option<(LsRefsQuery, Vec<u8>, usize)> {
  let query = canonical_ls_refs_query(kind)?;
  let rendered = render_v2_ls_refs(snapshot, &snapshot.record.owner, &query, u64::MAX)?;
  u32::try_from(rendered.len()).ok()?;
  let needed = CANONICAL_WIRE_ENTRY_HEADER_BYTES.saturating_add(rendered.len());
  Some((query, rendered, needed))
}

/// Packs rendered canonical `(kind, query, bytes)` entries into the compact shared trailer buffer.
fn encode_canonical_wire_trailer(
  entries: Vec<(u8, LsRefsQuery, Vec<u8>)>,
  capacity: usize,
) -> (Vec<(LsRefsQuery, Vec<u8>)>, Vec<u8>) {
  let Ok(count) = u8::try_from(entries.len()) else {
    return (Vec::new(), Vec::new());
  };
  if count == 0 {
    return (Vec::new(), Vec::new());
  }
  let mut trailer = Vec::with_capacity(capacity);
  trailer.extend_from_slice(&CANONICAL_WIRE_MAGIC);
  trailer.push(count);
  let mut table = Vec::with_capacity(entries.len());
  for (kind, query, rendered) in entries {
    if let Ok(len_u32) = u32::try_from(rendered.len()) {
      trailer.push(kind);
      trailer.extend_from_slice(&len_u32.to_le_bytes());
      trailer.extend_from_slice(&rendered);
      table.push((query, rendered));
    }
  }
  (table, trailer)
}

/// Decodes and validates one canonical `ls-refs` trailer entry at `cursor`, rejecting unknown or
/// duplicate canonical kinds via the 4-bit `seen_mask`.
fn decode_unique_canonical_entry(
  bytes: &[u8],
  cursor: usize,
  seen_mask: &mut u8,
) -> Option<(LsRefsQuery, Vec<u8>, usize)> {
  let (kind, body, next_cursor) = decode_canonical_wire_entry(bytes, cursor)?;
  let query = canonical_ls_refs_query(kind)?;
  let bit = 1u8.checked_shl(u32::from(kind))?;
  if (*seen_mask & bit) != 0 {
    return None;
  }
  *seen_mask |= bit;
  Some((query, body.to_vec(), next_cursor))
}

/// Decodes a canonical `ls-refs` wire trailer read from a shared ref slot; fails closed to an
/// empty table on invalid count (`0` or `> CANONICAL_WIRE_KINDS.len()`), unknown or duplicate
/// canonical kind bytes, truncated framing, or trailing bytes past the last entry.
fn decode_canonical_wire_trailer(bytes: &[u8]) -> Vec<(LsRefsQuery, Vec<u8>)> {
  if bytes.len() < CANONICAL_WIRE_HEADER_BYTES
    || bytes.get(..CANONICAL_WIRE_MAGIC.len()) != Some(CANONICAL_WIRE_MAGIC.as_slice())
  {
    return Vec::new();
  }
  let count_usize = bytes
    .get(CANONICAL_WIRE_MAGIC.len())
    .map_or(0, |&c| usize::from(c));
  if count_usize == 0 || count_usize > CANONICAL_WIRE_KINDS.len() {
    return Vec::new();
  }
  let mut cursor = CANONICAL_WIRE_HEADER_BYTES;
  let mut seen_mask = 0u8;
  let mut out = Vec::with_capacity(count_usize);
  for _ in 0..count_usize {
    let Some((query, body, next_cursor)) =
      decode_unique_canonical_entry(bytes, cursor, &mut seen_mask)
    else {
      return Vec::new();
    };
    cursor = next_cursor;
    out.push((query, body));
  }
  if cursor != bytes.len() {
    return Vec::new();
  }
  out
}

/// Decodes one `(kind, body, next_cursor)` entry from `bytes` starting at `cursor`.
fn decode_canonical_wire_entry(bytes: &[u8], cursor: usize) -> Option<(u8, &[u8], usize)> {
  let &kind = bytes.get(cursor)?;
  let len_start = cursor.checked_add(1)?;
  let body_start = cursor.checked_add(CANONICAL_WIRE_ENTRY_HEADER_BYTES)?;
  let len_slice = bytes.get(len_start..body_start)?;
  let len_bytes: [u8; 4] = len_slice.try_into().ok()?;
  let body_len = usize::try_from(u32::from_le_bytes(len_bytes)).ok()?;
  let next_cursor = body_start.checked_add(body_len)?;
  let body = bytes.get(body_start..next_cursor)?;
  Some((kind, body, next_cursor))
}

/// Writes a ref snapshot's bytes, optional canonical `ls-refs` wire trailer, and header fields
/// into claimed `slot`.
fn write_ref_slot(
  sparse: &mut SparseObject,
  layout: &CacheLayout,
  runs: &ResolvedRuns,
  (slot, _epoch): (usize, u64),
  (name_hash, owner_partition, owner_part_gen): (u64, usize, u64),
  (payload, trailer): (&[u8], &[u8]),
) -> bool {
  let Some(total_len) = payload.len().checked_add(trailer.len()) else {
    return false;
  };
  if total_len > layout.ref_slot_bytes {
    return false;
  }
  let Some(offset) = layout.ref_slot_offset(slot) else {
    return false;
  };
  if sparse.write(offset, payload).is_err() {
    return false;
  }
  if !trailer.is_empty() {
    let Some(wire_offset) = offset.checked_add(payload.len()) else {
      return false;
    };
    if sparse.write(wire_offset, trailer).is_err() {
      return false;
    }
  }
  let (Some(owner_u64), Some(len_u64), Some(wire_len_u64)) = (
    u64::try_from(owner_partition).ok(),
    u64::try_from(payload.len()).ok(),
    u64::try_from(trailer.len()).ok(),
  ) else {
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
    (hdr.wire_len, wire_len_u64),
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

/// Extracts the low 64-bit directory tag from a 32-byte SHA-256 token id.
fn token_hash_lo(token_id: &[u8; 32]) -> u64 {
  let bytes: [u8; WORD_BYTES] = token_id
    .get(..WORD_BYTES)
    .and_then(|slice| slice.try_into().ok())
    .unwrap_or([0u8; WORD_BYTES]);
  u64::from_le_bytes(bytes)
}

/// Encodes a proven credential record for the lock-free shared [`EdgeCache`] credential pool.
fn encode_shared_credential(
  token_id: &[u8; 32],
  consumer_partition: Option<(usize, u64)>,
  principal: &Principal,
  expires_ns: Option<u64>,
) -> Option<Vec<u8>> {
  let mut out = Vec::with_capacity(CACHE_LINE_BYTES);
  out.push(CRED_RECORD_MAGIC);
  out.extend_from_slice(token_id);
  match consumer_partition {
    Some((p, gen_v)) => {
      out.push(1);
      out.extend_from_slice(&u32::try_from(p).ok()?.to_le_bytes());
      out.extend_from_slice(&gen_v.to_le_bytes());
    }
    None => out.push(0),
  }
  match expires_ns {
    Some(exp) => {
      out.push(1);
      out.extend_from_slice(&exp.to_le_bytes());
    }
    None => out.push(0),
  }
  principal.encode(&mut out);
  Some(out)
}

/// Format: byte width of one SHA-256 token digest stored in a shared credential slot.
const CRED_TOKEN_ID_BYTES: usize = 32;
/// Format: byte width of an encoded partition index inside a shared credential slot.
const CRED_PARTITION_BYTES: usize = size_of::<u32>();
/// Format: byte width of a consumer `(partition: u32, gen: u64)` pair inside a shared cred slot.
const CRED_CONSUMER_BYTES: usize = CRED_PARTITION_BYTES + WORD_BYTES;

/// Pre-rendered canonical `ls-refs` wire answers stored alongside a shared [`RefSnapshot`].
type PreRenderedLsRefs = Vec<(LsRefsQuery, Vec<u8>)>;
/// Shared ref-snapshot load result: `(owner_partition, owner_part_gen, snapshot, pre_rendered)`.
type LoadedRefSnapshot = (usize, u64, RefSnapshot, PreRenderedLsRefs);
/// Decoded shared credential slot: `(token_id, consumer_partition_gen, principal, expires_ns)`.
type DecodedSharedCredential = ([u8; 32], Option<(usize, u64)>, Principal, Option<u64>);

/// Decodes a shared credential record written by [`encode_shared_credential`], rejecting any
/// truncated, trailing, or malformed payload cleanly with `None`.
fn decode_shared_credential(bytes: &[u8]) -> Option<DecodedSharedCredential> {
  let (&magic, rest) = bytes.split_first()?;
  if magic != CRED_RECORD_MAGIC || rest.len() < CRED_TOKEN_ID_BYTES {
    return None;
  }
  let (id_slice, mut rest) = rest.split_at(CRED_TOKEN_ID_BYTES);
  let token_id: [u8; 32] = id_slice.try_into().ok()?;
  let consumer_partition = decode_optional_consumer(&mut rest)?;
  let expires_ns = decode_optional_u64(&mut rest)?;
  let principal = Principal::decode(&mut rest).ok()?;
  if !rest.is_empty() {
    return None;
  }
  Some((token_id, consumer_partition, principal, expires_ns))
}

/// Decodes an optional `(consumer_partition, consumer_part_gen)` flag + payload prefix.
fn decode_optional_consumer(rest: &mut &[u8]) -> Option<Option<(usize, u64)>> {
  let (&flag, tail) = rest.split_first()?;
  *rest = tail;
  match flag {
    0 => Some(None),
    1 => {
      let part_bytes: [u8; 4] = rest.get(..CRED_PARTITION_BYTES)?.try_into().ok()?;
      let gen_bytes: [u8; WORD_BYTES] = rest
        .get(CRED_PARTITION_BYTES..CRED_CONSUMER_BYTES)?
        .try_into()
        .ok()?;
      *rest = rest.get(CRED_CONSUMER_BYTES..)?;
      Some(Some((
        usize::try_from(u32::from_le_bytes(part_bytes)).ok()?,
        u64::from_le_bytes(gen_bytes),
      )))
    }
    _ => None,
  }
}

/// Decodes an optional little-endian `u64` flag + value prefix.
fn decode_optional_u64(rest: &mut &[u8]) -> Option<Option<u64>> {
  let (&flag, tail) = rest.split_first()?;
  *rest = tail;
  match flag {
    0 => Some(None),
    1 => {
      let val_bytes: [u8; WORD_BYTES] = rest.get(..WORD_BYTES)?.try_into().ok()?;
      *rest = rest.get(WORD_BYTES..)?;
      Some(Some(u64::from_le_bytes(val_bytes)))
    }
    _ => None,
  }
}

/// Writes an encoded credential payload and header words into claimed shared credential `slot`.
fn write_cred_slot(
  sparse: &mut SparseObject,
  layout: &CacheLayout,
  runs: &ResolvedRuns,
  slot: usize,
  (hash_lo, cred_partition, cred_part_gen): (u64, usize, u64),
  payload: &[u8],
) -> bool {
  if payload.len() > CRED_SLOT_BYTES {
    return false;
  }
  let Some(offset) = layout.cred_slot_offset(slot) else {
    return false;
  };
  if sparse.write(offset, payload).is_err() {
    return false;
  }
  let (Some(part_u64), Some(len_u64)) = (
    u64::try_from(cred_partition).ok(),
    u64::try_from(payload.len()).ok(),
  ) else {
    return false;
  };
  let lru = sparse
    .run_u64(runs.lru_clock, 0)
    .map_or(1, |w| w.fetch_add(1, Ordering::Relaxed).saturating_add(1));
  let hdr = runs.cred_headers;
  let pairs = [
    (hdr.token_hash_lo, hash_lo),
    (hdr.cred_partition, part_u64),
    (hdr.cred_part_gen, cred_part_gen),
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

/// Reads `payload_len` bytes from shared credential slot `slot`.
fn read_cred_payload(
  sparse: &SparseObject,
  layout: &CacheLayout,
  slot: usize,
  payload_len: usize,
) -> Option<Vec<u8>> {
  if payload_len > CRED_SLOT_BYTES {
    return None;
  }
  let offset = layout.cred_slot_offset(slot)?;
  let mut buf = vec![0u8; payload_len];
  sparse.read(offset, &mut buf).ok()?;
  Some(buf)
}

/// Reads `wire_len` canonical wire trailer bytes stored immediately after `payload_len` in `slot`.
fn read_ref_wire_trailer(
  sparse: &SparseObject,
  layout: &CacheLayout,
  slot: usize,
  payload_len: usize,
  wire_len: usize,
) -> Option<Vec<u8>> {
  if payload_len.checked_add(wire_len)? > layout.ref_slot_bytes {
    return None;
  }
  let offset = layout.ref_slot_offset(slot)?.checked_add(payload_len)?;
  let mut buf = vec![0u8; wire_len];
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

#[cfg(test)]
mod w13_7_stress_tests {
  use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
  use std::time::Duration;

  use slates_db::catalog::{Principal, RepositoryId};
  use slates_git::object_name::{Hasher, Kind, ObjectFormat as GitFormat};
  use slates_git::pktline::{self, Packet};

  use super::{
    EdgeCache, PackCacheKey, decode_canonical_wire_trailer, decode_shared_credential,
    encode_shared_credential,
  };
  use crate::vcs_http::git::cache_wire::ALL_REFS_VISIBLE;

  fn stress_pack_key(repo_id: RepositoryId, seed: u8) -> PackCacheKey {
    let oid = Hasher::raw(GitFormat::Sha1)
      .name(Kind::Blob, &[seed, seed.wrapping_mul(17)])
      .expect("blob oid");
    let mut req = Vec::new();
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req).expect("cmd");
    pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).expect("fmt");
    pktline::write(Packet::Delim, &mut req).expect("delim");
    pktline::write(Packet::Data(format!("want {oid}\n").as_bytes()), &mut req).expect("want");
    pktline::write(Packet::Data(b"deepen 1\n"), &mut req).expect("deepen");
    pktline::write(Packet::Data(b"done\n"), &mut req).expect("done");
    pktline::write(Packet::Flush, &mut req).expect("flush");
    PackCacheKey::parse(
      repo_id,
      slates_git::http::Version::V2,
      GitFormat::Sha1,
      ALL_REFS_VISIBLE,
      &req,
      64 * 1024,
    )
    .expect("cacheable pack key")
  }

  fn deterministic_pack_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
      .map(|idx| seed.wrapping_add(u8::try_from(idx % 251).unwrap_or(0)))
      .collect()
  }

  /// Wave-13 Card 7 (concurrent eviction vs active [`PackReadGuard`] stress + pinned fallback):
  /// Do: start a 4-shard runtime over a 2-slot shared [`EdgeCache`]: first pin BOTH pack slots on
  /// two reader shards simultaneously and verify a writer trying to allocate a 3rd key cleanly
  /// receives `None` (no eviction of `readers > 0` slots); then release and run concurrent
  /// multi-shard readers calling [`PackReadGuard::with_chunk`] while two writers churn 24 distinct
  /// keys forcing continuous evictions.
  /// Expect: zero data corruption across all verified chunks, `edge_pack_zero_copy_bytes() > 0`,
  /// `git_pack_cache_evictions > 0`, clean `None` fallback while all slots are pinned, and clean
  /// slot reuse once all read guards drop.
  #[test]
  fn w13_7_concurrent_pack_eviction_vs_active_read_guards_never_corrupts() {
    let pack_len = 8192usize;
    let caches = EdgeCache::create_sized(4, (4, 8192), (2, 16384), 4096, 8).expect("edge cache");
    let mut iter = caches.into_iter();
    let c0 = iter.next().expect("c0");
    let c1 = iter.next().expect("c1");
    let c2 = iter.next().expect("c2");
    let c3 = iter.next().expect("c3");
    let gen0 = c0.partition_gen(0);
    let repo_id = RepositoryId { bytes: [0x5A; 16] };

    let keys: Vec<PackCacheKey> = (0u8..24u8).map(|s| stress_pack_key(repo_id, s)).collect();
    let payloads: Vec<Vec<u8>> = (0u8..24u8)
      .map(|s| deterministic_pack_bytes(s, pack_len))
      .collect();

    let profile = crate::daemon::test_profile();
    let mut rt_config =
      slates_rt::RuntimeConfig::from_profile(&profile, 32, 32, crate::daemon::LIVENESS_BUDGET_NS);
    rt_config.shards = 4;
    let rt = slates_rt::Runtime::start(&rt_config).expect("runtime");
    let shards = rt.shard_ids().to_vec();

    let (tx_seeded, rx_seeded) = std::sync::mpsc::channel();
    let (tx_pinned, rx_pinned) = std::sync::mpsc::channel();
    let (tx_unpin, rx_unpin) = std::sync::mpsc::channel();
    let (tx_churn, rx_churn) = std::sync::mpsc::channel();
    let (tx_done, rx_done) = std::sync::mpsc::channel();
    let stop_readers: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let verified_chunks: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    let corruptions: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
    let pinned_fallbacks: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));

    // Shard 0: seed keys 0 and 1, verify all-pinned fallback returns None, then churn even keys.
    let keys_s0 = keys.clone();
    let payloads_s0 = payloads.clone();
    let tx_done_s0 = tx_done.clone();
    rt.spawn_on(shards[0], async move {
      let _ = super::keep_cache_here(c0);
      for idx in 0..2 {
        let mut w = super::try_begin_pack(&keys_s0[idx], 0, gen0).expect("seed slot");
        w.append(&payloads_s0[idx]);
        assert!(w.finish());
      }
      tx_seeded.send(()).expect("seeded");
      let _ = rx_pinned.recv();
      // Both slots have readers > 0: claiming a 3rd key MUST return None cleanly.
      assert!(
        super::try_begin_pack(&keys_s0[2], 0, gen0).is_none(),
        "writer must fall back to None while all pack slots have active PackReadGuards"
      );
      pinned_fallbacks.fetch_add(1, Ordering::Relaxed);
      tx_unpin.send(()).expect("unpin");
      tx_churn.send(()).expect("start shard 3 churn");
      for round in 0..8usize {
        for idx in (0..keys_s0.len()).step_by(2) {
          if let Some(mut w) = super::try_begin_pack(&keys_s0[idx], 0, gen0) {
            w.append(&payloads_s0[idx]);
            let _ = w.finish();
          } else {
            pinned_fallbacks.fetch_add(1, Ordering::Relaxed);
          }
          if (idx + round) % 4 == 0 {
            slates_rt::futures::yield_now().await;
          }
        }
      }
      let _ = tx_done_s0.send(0u8);
    })
    .expect("spawn s0");

    // Shard 1: pin both seeded slots during phase 1, then stress-read with_chunk concurrently.
    let keys_s1 = keys.clone();
    let payloads_s1 = payloads.clone();
    let tx_done_s1 = tx_done.clone();
    rt.spawn_on(shards[1], async move {
      let _ = super::keep_cache_here(c1);
      let _ = rx_seeded.recv();
      let g0 = super::try_open_pack(&keys_s1[0], 0, gen0).expect("pin slot 0");
      let g1 = super::try_open_pack(&keys_s1[1], 0, gen0).expect("pin slot 1");
      tx_pinned.send(()).expect("pinned both");
      let _ = rx_unpin.recv();
      // Verify both pinned guards stayed 100% intact across the blocked writer attempt.
      for (guard, expected) in [(&g0, &payloads_s1[0]), (&g1, &payloads_s1[1])] {
        let mut got = Vec::with_capacity(expected.len());
        let mut cursor = 0usize;
        while cursor < guard.len() {
          let taken = guard
            .with_chunk(cursor, 2048, |slice| got.extend_from_slice(slice))
            .expect("pinned with_chunk");
          cursor = cursor.saturating_add(taken);
          verified_chunks.fetch_add(1, Ordering::Relaxed);
        }
        if got != *expected {
          corruptions.fetch_add(1, Ordering::Relaxed);
        }
      }
      drop(g0);
      drop(g1);
      while !stop_readers.load(Ordering::Acquire) {
        for (idx, key) in keys_s1.iter().enumerate() {
          if let Some(guard) = super::try_open_pack(key, 0, gen0) {
            let mut got = Vec::with_capacity(guard.len());
            let mut cursor = 0usize;
            while cursor < guard.len() {
              if let Some(taken) =
                guard.with_chunk(cursor, 2048, |slice| got.extend_from_slice(slice))
              {
                cursor = cursor.saturating_add(taken);
                verified_chunks.fetch_add(1, Ordering::Relaxed);
              } else {
                break;
              }
            }
            if got != payloads_s1[idx] {
              corruptions.fetch_add(1, Ordering::Relaxed);
            }
          }
        }
        slates_rt::futures::yield_now().await;
      }
      let _ = tx_done_s1.send(1u8);
    })
    .expect("spawn s1");

    // Shard 2: second concurrent reader calling PackReadGuard::with_chunk.
    let keys_s2 = keys.clone();
    let payloads_s2 = payloads.clone();
    let tx_done_s2 = tx_done.clone();
    rt.spawn_on(shards[2], async move {
      let _ = super::keep_cache_here(c2);
      while !stop_readers.load(Ordering::Acquire) {
        for (idx, key) in keys_s2.iter().enumerate().rev() {
          if let Some(guard) = super::try_open_pack(key, 0, gen0) {
            let mut got = Vec::with_capacity(guard.len());
            let mut cursor = 0usize;
            while cursor < guard.len() {
              if let Some(taken) =
                guard.with_chunk(cursor, 1500, |slice| got.extend_from_slice(slice))
              {
                cursor = cursor.saturating_add(taken);
                verified_chunks.fetch_add(1, Ordering::Relaxed);
              } else {
                break;
              }
            }
            if got != payloads_s2[idx] {
              corruptions.fetch_add(1, Ordering::Relaxed);
            }
          }
        }
        slates_rt::futures::yield_now().await;
      }
      let _ = tx_done_s2.send(2u8);
    })
    .expect("spawn s2");

    // Shard 3: second concurrent writer churning odd keys + final reuse & counter readout.
    let keys_s3 = keys.clone();
    let payloads_s3 = payloads.clone();
    let tx_done_s3 = tx_done;
    rt.spawn_on(shards[3], async move {
      let _ = super::keep_cache_here(c3);
      let _ = rx_churn.recv();
      for round in 0..8usize {
        for idx in (1..keys_s3.len()).step_by(2) {
          if let Some(mut w) = super::try_begin_pack(&keys_s3[idx], 0, gen0) {
            w.append(&payloads_s3[idx]);
            let _ = w.finish();
          } else {
            pinned_fallbacks.fetch_add(1, Ordering::Relaxed);
          }
          if (idx + round) % 4 == 1 {
            slates_rt::futures::yield_now().await;
          }
        }
      }
      let _ = tx_done_s3.send(3u8);
    })
    .expect("spawn s3");

    // Wait for both writers (0 and 3), then stop readers (1 and 2) and collect final counters.
    let mut writers_done = 0u8;
    while writers_done < 2 {
      let who = rx_done
        .recv_timeout(Duration::from_secs(15))
        .expect("writer finished");
      if who == 0 || who == 3 {
        writers_done = writers_done.saturating_add(1);
      }
    }
    stop_readers.store(true, Ordering::Release);
    let mut readers_done = 0u8;
    while readers_done < 2 {
      let who = rx_done
        .recv_timeout(Duration::from_secs(15))
        .expect("reader finished");
      if who == 1 || who == 2 {
        readers_done = readers_done.saturating_add(1);
      }
    }

    let (tx_final, rx_final) = std::sync::mpsc::channel();
    let final_key = keys[23].clone();
    let final_payload = payloads[23].clone();
    rt.spawn_on(shards[0], async move {
      // After all readers drop, writers MUST cleanly claim and publish again (readers == 0).
      let mut w = super::try_begin_pack(&final_key, 0, gen0).expect("slot free after unpin");
      w.append(&final_payload);
      assert!(w.finish());
      let counters = super::counters_here();
      let _ = tx_final.send(counters);
    })
    .expect("spawn final check");
    let counters = rx_final
      .recv_timeout(Duration::from_secs(10))
      .expect("final counters");
    rt.shutdown().expect("shutdown");

    assert_eq!(
      corruptions.load(Ordering::Relaxed),
      0,
      "zero byte corruptions allowed during concurrent eviction vs active PackReadGuard"
    );
    assert!(
      verified_chunks.load(Ordering::Relaxed) >= 8,
      "non-vacuity: readers must verify chunks via PackReadGuard::with_chunk"
    );
    assert!(
      pinned_fallbacks.load(Ordering::Relaxed) >= 1,
      "non-vacuity: writers must encounter pinned-slot None fallback"
    );
    assert!(
      counters.git_pack_cache_evictions >= 1,
      "non-vacuity: churn must trigger pack evictions, got {}",
      counters.git_pack_cache_evictions
    );
    assert!(
      counters.git_pack_zero_copy_bytes >= u64::try_from(pack_len * 2).unwrap_or(0),
      "non-vacuity: EDGE_PACK_ZERO_COPY_BYTES must advance, got {}",
      counters.git_pack_zero_copy_bytes
    );
  }

  fn assert_hostile_wire_trailer_cases() {
    assert!(decode_canonical_wire_trailer(&[]).is_empty());
    assert!(decode_canonical_wire_trailer(b"BAD!").is_empty());
    // Zero entries or count > 4 rejected fail-closed.
    assert!(decode_canonical_wire_trailer(b"SLWR\x00").is_empty());
    assert!(decode_canonical_wire_trailer(b"SLWR\x05").is_empty());
    // Claim 1 entry of length u32::MAX with zero trailing bytes.
    assert!(decode_canonical_wire_trailer(b"SLWR\x01\x00\xff\xff\xff\xff").is_empty());
    // Unknown kind byte 0xFE fails closed even when paired with a valid entry.
    assert!(decode_canonical_wire_trailer(b"SLWR\x01\xfe\x02\x00\x00\x00ok").is_empty());
    assert!(
      decode_canonical_wire_trailer(b"SLWR\x02\x00\x02\x00\x00\x00ok\xfe\x02\x00\x00\x00no")
        .is_empty()
    );
    // Duplicate kind byte fails closed.
    assert!(
      decode_canonical_wire_trailer(b"SLWR\x02\x00\x02\x00\x00\x00ok\x00\x02\x00\x00\x00ok")
        .is_empty()
    );
    // Trailing garbage byte past final entry fails closed.
    assert!(decode_canonical_wire_trailer(b"SLWR\x01\x00\x02\x00\x00\x00ok\xff").is_empty());
    // Clean single canonical entry decodes.
    assert_eq!(
      decode_canonical_wire_trailer(b"SLWR\x01\x00\x02\x00\x00\x00ok").len(),
      1
    );
  }

  fn assert_truncated_cred_fails(encoded: &[u8]) {
    for cut in 0..encoded.len() {
      assert!(
        decode_shared_credential(&encoded[..cut]).is_none(),
        "truncated cred at {cut} must fail cleanly"
      );
    }
  }

  /// Hostile-input decoder tests for the new canonical `ls-refs` wire trailer and shared
  /// credential record parsers (`AGENTS.md §4`).
  #[test]
  fn w13_7_hostile_wire_trailer_and_shared_cred_decoders_never_panic() {
    assert_hostile_wire_trailer_cases();
    assert!(decode_shared_credential(&[]).is_none());
    assert!(decode_shared_credential(&[99u8; 64]).is_none());
    assert!(decode_shared_credential(&[1u8; 20]).is_none());
    let token_id = [0xABu8; 32];
    let principal = Principal::Uid {
      host: slates_db::HostId(0),
      uid: 42,
    };
    let encoded =
      encode_shared_credential(&token_id, Some((2, 7)), &principal, Some(99_999)).expect("encode");
    let decoded = decode_shared_credential(&encoded).expect("roundtrip");
    assert_eq!(decoded, (token_id, Some((2, 7)), principal, Some(99_999)));
    assert_truncated_cred_fails(&encoded);
    let mut with_tail = encoded;
    with_tail.push(0xFF);
    assert!(decode_shared_credential(&with_tail).is_none());
  }

  /// Wave-13 Card 7 R1 Blocker 4: do corrupt `SLOT_READY` headers in `EdgeCache`'s pack, ref, and
  /// credential pools (`wire_len`/`payload_len = u64::MAX`), invoke `try_open_pack_inner`,
  /// `load_ref_snapshot_with_wire`, and `load_credential`, and then attempt to reclaim each slot.
  /// Expect: every reader-pin count returns to `0` on early return and every corrupted slot stays
  /// reclaimable instead of leaking `readers >= 1` permanently.
  #[test]
  fn w13_7_r1_blocker4_edge_cache_corrupt_header_never_leaks_reader_pin() {
    let caches = EdgeCache::create_sized(1, (1, 4096), (1, 4096), 4096, 1).expect("edge cache");
    let cache = caches.into_iter().next().expect("single shard cache");
    let gen0 = cache.partition_gen(0);
    let repo_id = RepositoryId { bytes: [0x44; 16] };

    // 1. Corrupt pack slot `wire_len = u64::MAX` -> `key_len.checked_add(wire_len)?` returns None.
    let profile = crate::daemon::test_profile();
    let mut rt_config =
      slates_rt::RuntimeConfig::from_profile(&profile, 16, 16, crate::daemon::LIVENESS_BUDGET_NS);
    rt_config.shards = 1;
    let rt = slates_rt::Runtime::start(&rt_config).expect("runtime");
    let shard = rt.shard_ids()[0];
    let (tx, rx) = std::sync::mpsc::channel();
    rt.spawn_on(shard, async move {
      let kept = super::keep_cache_here(cache).expect("keep cache");
      let key1 = stress_pack_key(repo_id, 1);
      let key2 = stress_pack_key(repo_id, 2);
      let mut writer = super::try_begin_pack(&key1, 0, gen0).expect("begin pack 1");
      writer.append(b"PACK-corrupt-test-payload");
      assert!(writer.finish(), "pack 1 publishes");
      kept
        .with(|c| {
          let sparse = c.sparse.borrow();
          sparse
            .run_u64(c.runs.pack_headers.wire_len, 0)
            .expect("pack wire_len")
            .store(u64::MAX, Ordering::Release);
        })
        .expect("corrupt pack wire_len");
      assert!(
        super::try_open_pack(&key1, 0, gen0).is_none(),
        "corrupted pack wire_len must return None"
      );
      let pack_readers = kept
        .with(|c| {
          c.sparse
            .borrow()
            .run_u64(c.runs.pack_headers.readers, 0)
            .expect("pack readers")
            .load(Ordering::Acquire)
        })
        .expect("read pack readers");
      let reclaimed_pack = super::try_begin_pack(&key2, 0, gen0).is_some();

      // 2. Corrupt ref slot `payload_len` and `wire_len` to `u64::MAX`.
      let record = slates_db::catalog::RepositoryRecord {
        id: repo_id,
        name: "r1-blocker4.git".to_owned(),
        tool: slates_db::catalog::VcsTool::Git,
        format: slates_db::catalog::ObjectFormat::Sha1,
        default_branch: Some("main".to_owned()),
        owner: Principal::Uid {
          host: slates_db::HostId(0),
          uid: 1,
        },
        policy: slates_db::catalog::RepositoryPolicy::default(),
        index_bits: 0,
      };
      let snap = super::RefSnapshot {
        record: record.clone(),
        head: b"refs/heads/main".to_vec(),
        format: slates_git::object_name::ObjectFormat::Sha1,
        refs: Vec::new(),
      };
      let ref_published = kept
        .with(|c| c.publish_ref_snapshot(0, gen0, &snap))
        .unwrap_or(false);
      assert!(ref_published, "ref publishes");
      kept
        .with(|c| {
          let sparse = c.sparse.borrow();
          sparse
            .run_u64(c.runs.ref_headers.payload_len, 0)
            .expect("ref payload_len")
            .store(u64::MAX, Ordering::Release);
          sparse
            .run_u64(c.runs.ref_headers.wire_len, 0)
            .expect("ref wire_len")
            .store(u64::MAX, Ordering::Release);
        })
        .expect("corrupt ref header");
      let ref_loaded = kept
        .with(|c| c.load_ref_snapshot_with_wire(&record.name).is_some())
        .unwrap_or(true);
      let ref_readers = kept
        .with(|c| {
          c.sparse
            .borrow()
            .run_u64(c.runs.ref_headers.readers, 0)
            .expect("ref readers")
            .load(Ordering::Acquire)
        })
        .expect("read ref readers");
      let reclaimed_ref = kept
        .with(|c| c.publish_ref_snapshot(0, gen0, &snap))
        .unwrap_or(false);

      // 3. Corrupt cred slot `payload_len` to `u64::MAX`.
      let token_id = [0x44u8; 32];
      kept
        .with(|c| c.publish_credential(&token_id, (0, gen0), None, &record.owner, None))
        .expect("publish cred");
      kept
        .with(|c| {
          c.sparse
            .borrow()
            .run_u64(c.runs.cred_headers.payload_len, 0)
            .expect("cred payload_len")
            .store(u64::MAX, Ordering::Release);
        })
        .expect("corrupt cred payload_len");
      let cred_loaded = kept
        .with(|c| c.load_credential(&token_id).is_some())
        .unwrap_or(true);
      let cred_readers = kept
        .with(|c| {
          c.sparse
            .borrow()
            .run_u64(c.runs.cred_headers.readers, 0)
            .expect("cred readers")
            .load(Ordering::Acquire)
        })
        .expect("read cred readers");
      kept
        .with(|c| c.publish_credential(&token_id, (0, gen0), None, &record.owner, None))
        .expect("reclaim cred");
      let reclaimed_cred = kept
        .with(|c| c.load_credential(&token_id).is_some())
        .unwrap_or(false);

      let _ = tx.send((
        pack_readers,
        reclaimed_pack,
        ref_loaded,
        ref_readers,
        reclaimed_ref,
        cred_loaded,
        cred_readers,
        reclaimed_cred,
      ));
    })
    .expect("spawn blocker4");
    let (
      pack_readers,
      reclaimed_pack,
      ref_loaded,
      ref_readers,
      reclaimed_ref,
      cred_loaded,
      cred_readers,
      reclaimed_cred,
    ) = rx
      .recv_timeout(Duration::from_secs(10))
      .expect("blocker4 result");
    rt.shutdown().expect("shutdown");
    assert_eq!(pack_readers, 0, "corrupted pack slot leaked reader pin");
    assert!(reclaimed_pack, "corrupted pack slot must stay reclaimable");
    assert!(!ref_loaded, "corrupted ref slot must return None");
    assert_eq!(ref_readers, 0, "corrupted ref slot leaked reader pin");
    assert!(reclaimed_ref, "corrupted ref slot must stay reclaimable");
    assert!(!cred_loaded, "corrupted cred slot must return None");
    assert_eq!(cred_readers, 0, "corrupted cred slot leaked reader pin");
    assert!(reclaimed_cred, "corrupted cred slot must stay reclaimable");
  }
}
