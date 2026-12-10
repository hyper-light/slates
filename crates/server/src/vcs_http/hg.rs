//! Mercurial's site on the HTTP edge (A-650 part 1; §4.17.3 "The wire surface" and "Access"; 7.2's
//! `wireprotoserver.handlewsgirequest` and hgweb's `checkauthz` \[C\]): each request's head routed as hgweb routes a
//! repository's URL, its credentials proved to a principal of §4.13 (git's [`Authenticator`]), its repository found
//! ([`Repositories`]), the principal's reach of it decided by the repository's policy (`crate::vcs_policy::reaches`,
//! A-597, A-622), and its command answered from the repository's store by `slates_hg::serve::http` in the media type
//! the answer decides, named as the reply begins (A-650's edge change).
//!
//! **The order**, each refusal with its status:
//! 1. The route. A path whose escapes are malformed or name a slash or a NUL is `400`; a path, or a query's fields,
//!    past the request's room is `414`, as git's routes answer a target past theirs. A wire request (a `cmd` 7.2's
//!    table holds) by a method other than `GET` or `POST` is `405` with `Allow`.
//! 2. The credentials, judged as git's site judges them (its `prove`, over A-625 part 3's credential record): none, or
//!    none proving a principal (unknown, expired, a revoked consumer's, an SSH key's), is `401` with the edge's
//!    challenges, Basic's first, which stock 7.2 reads (A-686: its urllib reads the first challenge alone, and Basic
//!    with the token as the password is taken on the loopback cleartext edge as over TLS); a repeated or malformed
//!    `Authorization` is `400`; a record that did not answer is `503`.
//! 3. The repository's shard. A repository another shard holds moves the proven request's connection there whole
//!    (`Answer::Move`, A-625 part 3), where it is decided again.
//! 4. The repository. None of that name, or one of another tool, is `404`.
//! 5. The policy. A principal the policy lets read none of the repository is `403`, for every request, as hgweb's
//!    `checkauthz` reads `deny_read` and `allow_read` first. A push (`unbundle`, `pushkey`) also needs `POST` (`405`
//!    with `Allow: POST`, hgweb's "push requires POST request") and a right to submit, rewrite or delete (`403`).
//! 6. The service. An unknown `cmd` (not in 7.2's wire command table or `webcommands.__all__`, e.g.
//!    `?cmd=rt_unknown`) is `400`, matching stock `hgweb_mod._runwsgi` (`method not found`). An empty or bare
//!    `cmd` (`?cmd=`, `?cmd`) is also `400`, a Slates boundary choice rather than stock hgweb's `200` default page.
//!    Stock hgweb browsing views (`?cmd=changelog`, `?cmd=shortlog`, `?cmd=graph`, and the rest of
//!    `webcommands.__all__` not intercepted by the wire protocol, plus direct `HgSite` requests with no `cmd` —
//!    on the daemon edge bare no-query repository URLs are routed by [`super::ToolSites`] rather than `HgSite`)
//!    are `503` until §4.17.3 piece 12 lands, and so is a repository whose served view this shard does not lend
//!    ([`HgStores`]: A-662 keeps each repository's store on its owner shard, and the daemon's lender makes the view
//!    over it, A-680 part 2), carrying a typed `text/plain; charset=utf-8` recovery diagnostic immediately at the head
//!    before `100 Continue` when the repository failed recovery (A-945, [`Answer::RefuseWithBody`]).
//!
//! A served request is `200`: its body is the command's answer and its media type the one the answer names
//! (`application/mercurial-0.1`, `-0.2` or `application/hg-error`), given as the reply begins.
//!
//! **A push** (A-680 part 2b). An `unbundle` the policy admitted has its `heads` argument and its bundle read from the
//! request (`slates_hg::serve::http::unbundle_request`; arguments that cannot be read are answered out of band) and is
//! handed to the lender with the body itself ([`HgStores::push_owned`]; A-997: the changegroup is taken out of it where
//! it lies, so a body as long as a history is never held twice), which lands it on the repository's owner shard
//! (`crate::repository::hg_push::unbundle_owned`); what it came to is framed as 7.2 frames `unbundle`'s answers
//! (`slates_hg::serve::http::pushed`). A repository whose store the shard does not lend is `503`. A `pushkey` (A-758) is
//! landed as a push of one advisory `pushkey` part through the same lender and driver, with the `force` heads argument
//! (`slates_hg::serve::keys`), and answered as that command's string (`slates_hg::serve::http::pushkeyed`).
//!
//! **Names.** A repository is the one whose name is the URL's path, decoded, its slashes at either end dropped as
//! hgwebdir drops them (`req.dispatchpath.strip(b'/')`): a client reaches `name` at `/name?cmd=...` and at
//! `/name/?cmd=...`. No other spelling is tried.
//!
//! **Bounds.** A request's exchange holds its arguments (its query and `X-Hg` fields, copied from the head), its body
//! and its answer, each charged to the request's room before it is held; a body past the room is `413`. A push is
//! admitted what its repository's shard can hold instead (`HgStores::push_room`, A-711, as A-704 admits git's), and one
//! past it is answered in Mercurial's words (`pusherr`), never `413`.
//!
//! **Compression** ([`LearnedCompressor`]). Implements §4.17.3's learned response compression estimator per shard:
//! measures actual socket link wait time (`Exchange::sent` via [`crate::vcs_store::upload::Pacing`]) and per-engine
//! compression speed and output ratio (`Streamed::step`), choosing among the client's offered engines the one that
//! minimizes expected wall-clock time per uncompressed byte (`encode_ns / in_bytes + ratio * link_ns / wire_bytes`).
//! On fast/uncongested links where writes never wait, uncompressed wins automatically; when links pace writes, the
//! estimator probes and selects the compressed engine (zstd/zlib) whose bandwidth saving beats its CPU cost.

use core::cell::RefCell;

use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord, VcsTool};
use slates_hg::compression::Engine;
use slates_hg::push::check::HeadsArgument;
use slates_hg::push::{Outcome, OwnedBundle};
use slates_hg::serve::getbundle::Store;
use slates_hg::serve::http::{
  self as hg_http, Answered, Compression, Compressor, Media, Permission,
};
use slates_hg::serve::session::{BatchStep, Transport};
use slates_hg::{Admission, http as hg_wire};
use slates_http::head::{Framing, Head, Target};
use slates_http::percent::{self, Plus};
use slates_http::reply::Status;
use slates_http_edge::connection::{Fields, StaticFields, StatusMode};
use slates_http_edge::credential;

#[path = "hg_bundle_parallel.rs"]
mod hg_bundle_parallel;
#[path = "hg_stream_parallel.rs"]
mod hg_stream_parallel;

pub(crate) use hg_stream_parallel::{ChunkPrefetch, ParallelChunksFuture, ParallelPrefetchState};

use super::git::{Authenticator, Located, Repositories, Unproven};
use super::hg_cache::{
  self, BulkKey, BulkKind, BulkLease, BulkRecorder, SmallEntry, WireCmd, WireKey, WireKeyRef,
};
use super::{Answer, ClientGone, Decided, Exchange, Failed, FastPrepared, Site};
use crate::repository::hg_push::{OwnedPushing, Pushing};
use crate::vcs_policy::{self, Right};

/// Format: the methods a wire request may use, as `Allow` lists them: 7.2's client sends `GET`, and `POST` with a body.
const WIRE_METHODS: &[u8] = b"GET, POST";

/// Format: the method a push needs (hgweb's `checkauthz`: "push requires POST request"), as `Allow` lists it.
const PUSH_METHOD: &[u8] = b"POST";

/// Format: `GET`, the method 7.2's client sends a wire request by when it carries no body.
const GET: &[u8] = b"GET";

/// Format: `Allow`'s name (RFC 9110 §10.2.1).
const ALLOW: &[u8] = b"Allow";

/// Format: `Content-Type`'s name (RFC 9110 §8.3).
const CONTENT_TYPE: &[u8] = b"Content-Type";

/// Format: static reply header slice for v1 Mercurial small wire responses (zero allocation).
const HG_V1_FIELDS: StaticFields = &[(CONTENT_TYPE, slates_hg::http::MEDIA_TYPE_V1)];

/// Format: the bytes an escape may not name in a repository's path: a slash, which would move a segment's boundary,
/// and NUL.
const PATH_REFUSED: &[u8] = b"/\0";

/// Format: the slash hgwebdir drops from a path's ends.
const SLASH: u8 = b'/';

/// Format: the prefix of the fields a Mercurial request carries its arguments and what it reads in (`X-HgArg-<N>`,
/// `X-HgArgs-Post`, `X-HgProto-<N>`), compared without regard to case.
const HG_FIELDS: &[u8] = b"x-hg";

/// Format: stock Mercurial 7.2's hgweb browsing commands (`mercurial/hgweb/webcommands.py`,
/// `webcommands.__all__` \[C\]), omitting `branches` which `wireprotoserver.handlewsgirequest`
/// intercepts as a wire command first. Refused `503` until §4.17.3 piece 12 lands.
const HGWEB_COMMANDS: &[&[u8]] = &[
  b"annotate",
  b"archive",
  b"bookmarks",
  b"changelog",
  b"changeset",
  b"comparison",
  b"diff",
  b"file",
  b"filediff",
  b"filelog",
  b"graph",
  b"help",
  b"log",
  b"manifest",
  b"rawfile",
  b"rev",
  b"shortlog",
  b"static",
  b"summary",
  b"tags",
];

/// Derived: `httpheader`, the longest header line a client may split its arguments into: the edge's line bound, RFC
/// 9112 §3's 8000 octets (`slates_http::MAX_LINE`). A client's count holds the line's name, `: `, value and line end, and
/// the edge's leaves the line end out, so every line a client splits to is read.
fn header_line() -> u64 {
  u64::try_from(slates_http::MAX_LINE).unwrap_or(u64::MAX)
}

/// A count as `u64`, saturating where it could not fit (no target slates ships has a wider `usize`).
fn to_u64(count: usize) -> u64 {
  u64::try_from(count).unwrap_or(u64::MAX)
}

/// Counter: 1-deep double-buffered async `Want::Chunks` prefetches overlapped with shard emission
/// or TCP writes on Mercurial HTTP streams (non-vacuity). Format: a counter name in the status
/// report.
pub(crate) const HG_PREFETCH_OVERLAPS: &str = "vcs_http.hg_prefetch_overlaps";

std::thread_local! {
  /// Non-vacuity counter: 1-deep chunk prefetches consumed by
  /// [`HgExchange::fulfill_streamed_wants`] on this shard thread.
  static PREFETCH_OVERLAPS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Non-vacuity counter: total 1-deep chunk prefetches overlapped on this thread.
#[cfg(test)]
pub(crate) fn prefetch_overlaps() -> u64 {
  PREFETCH_OVERLAPS.with(core::cell::Cell::get)
}

/// Records one 1-deep chunk prefetch overlap hit on this thread and shard telemetry.
fn record_prefetch_overlap() {
  PREFETCH_OVERLAPS.with(|count| count.set(count.get().saturating_add(1)));
  let _ = crate::state::with_state_counted(|state| state.count(HG_PREFETCH_OVERLAPS, 1));
}

/// Where Mercurial repositories' served views are lent on this shard (A-662: each repository's store, kept on its owner
/// shard with its record; A-680: the view over it), afresh for each step, as git's site's `StoreLender` lends its stores
/// (A-640 part 2: "so a shard's state is never held across a wait"). The daemon's is
/// `crate::vcs_store::hg_view::ServedViews`.
pub(crate) trait HgStores {
  /// The served view a repository's commands are answered from, lent for one step.
  type Store<'s>: Store;
  /// A fetch's hold on the generation of a repository it began on (A-745, §4.17.1 "A fetch's answer" rule 4), given
  /// back as it is dropped.
  type Hold;
  /// Whether the store of repository `id` is held here, to be lent.
  fn holds(&self, id: RepositoryId) -> bool;
  /// Runs `step` over repository `id`'s served view, the view made within `room` and `step` handed what is left of it;
  /// none when its store is not held here or no view could be made of it.
  fn lend<R>(
    &mut self,
    id: RepositoryId,
    room: &mut Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
  ) -> Option<R>;
  /// Lands a push on repository `id` (the module doc's push): `pushing`'s principal, `heads` argument and bundle,
  /// everything it builds charged to `room`; what it came to, none when the store is not lent here or no view of it
  /// could be made.
  async fn push(
    &mut self,
    id: RepositoryId,
    pushing: Pushing<'_>,
    room: &mut Admission,
  ) -> Option<Outcome>;
  /// [`HgStores::push`] for a push that gives up its bundle's bytes, charged to `room` as they arrived (A-997): by default
  /// pushed from them as they lie; the daemon's lender takes its changegroup out of them without a copy.
  async fn push_owned(
    &mut self,
    id: RepositoryId,
    pushing: OwnedPushing<'_>,
    room: &mut Admission,
  ) -> Option<Outcome> {
    let OwnedPushing {
      principal,
      heads,
      bundle,
    } = pushing;
    self
      .push(id, (principal, heads, bundle.bytes()), room)
      .await
  }
  /// The room a push is admitted (A-711): what the repository's owner shard could admit now (the daemon's,
  /// `crate::vcs_share::room`, as A-704 and A-724 admit a git push), never one request's room; `None` where the lender
  /// names none, and the edge's request room bounds it.
  fn push_room(&self, _repository: RepositoryId) -> Option<u64> {
    None
  }
  /// The room each turn of a fetch's answer is lent and the time it may run (A-745, §4.17.1 "A fetch's answer" rules 2
  /// and 3): what the repository's owner shard could admit now and its step quantum; `None` where the lender names
  /// none, and a turn is one step within the edge's request room.
  fn fetch_turn(&self, _repository: RepositoryId) -> Option<(u64, u64)> {
    None
  }
  /// Holds repository `id` as it is now, what the hold copies charged to `room`: taken in the turn a fetch's answer
  /// began, so its later turns read what that one read; none when its store is not held here.
  fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<Self::Hold>;
  /// Runs `step` over the served view of the generation `hold` holds, made within `room`; none when it cannot be made.
  fn lend_held<R>(
    &mut self,
    hold: &Self::Hold,
    room: &mut Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
  ) -> Option<R>;
  /// The answer streamed over `hold` wrote `bytes` more (A-724 piece 3d): what its fetch is learned to use once it ends.
  /// Stores that learn nothing do nothing.
  fn wrote(&mut self, _hold: &Self::Hold, _bytes: u64) {}

  /// Returns every topological head node newest-first in O(H) when the repository has zero
  /// non-public phase roots (so the unfiltered index's maintained `topo_heads` is exact). `None`
  /// falls back to the full served-view walk.
  fn fast_heads(&mut self, _id: RepositoryId) -> Option<Vec<slates_hg::Node>> {
    None
  }

  /// Cache context `(namespace, small_cap_bytes, bulk_cap_bytes)` for Read-Anywhere small wire
  /// caching and owner-shard bulk clone caching; `None` disables caching for isolated mock stores.
  fn cache_context(&self) -> Option<(u64, usize, usize)> {
    None
  }

  /// Answers what a streamed answer asks of the changeset store before its next step (`slates_hg::render::StoreWants`;
  /// A-767 C1): by default from what `hold`'s view reads at once (a test's lender,
  /// `slates_hg::serve::getbundle::Store::stored_now`), within `room`; the daemon's lender asks the node's changeset
  /// store between steps (`crate::vcs_store::hg_view::answer_store_wants`). Whether every want was answered.
  async fn answer_wants(
    &mut self,
    (hold, id, room): (&Self::Hold, RepositoryId, u64),
    wants: &mut dyn slates_hg::render::StoreWants,
  ) -> bool {
    let _ = id;
    while let Some(want) = wants.wants().cloned() {
      let mut admission = Admission::new(room);
      let given = self
        .lend_held(hold, &mut admission, |store, _| store.stored_now(&want))
        .flatten();
      match given {
        Some(slates_hg::serve::getbundle::Given::Rows(rows)) => wants.give_rows(rows),
        Some(slates_hg::serve::getbundle::Given::Chunks(chunks)) => wants.give_chunks(chunks),
        Some(slates_hg::serve::getbundle::Given::Texts(texts)) => wants.give_texts(texts),
        Some(slates_hg::serve::getbundle::Given::TextsPast) => wants.texts_past(),
        None => return false,
      }
    }
    true
  }

  /// Starts a bounded 1-deep active parallel flat chunk prefetch for `places` (total bytes <=
  /// `room` and `u32::MAX`), planning on `StoreOwner` (`< 0.25 ms`, zero disk I/O) and immediately
  /// kicking `BulkPool` verification so the next batch overlaps with `Streamed::step`, parallel
  /// decode/zlib, and TCP writes. Default returns `None` for non-prefetching lenders.
  async fn begin_chunks_prefetch(
    &mut self,
    _hold: &Self::Hold,
    _id: RepositoryId,
    _places: Vec<slates_hg::render::StoredPlace>,
    _room: u64,
  ) -> Option<ChunkPrefetch> {
    None
  }

  /// Finishes an in-flight [`ChunkPrefetch`], returning the flat chunks or `None` on refusal.
  async fn finish_chunks_prefetch(
    &mut self,
    prefetch: ChunkPrefetch,
  ) -> Option<slates_hg::render::FlatChunks> {
    match prefetch {
      #[cfg(test)]
      ChunkPrefetch::Ready { chunks, .. } => Some(chunks),
      ChunkPrefetch::Parallel { .. } => None,
    }
  }
}

/// RAII guard over a pinned owner-shard [`BulkLease`] tracking bytes accepted onto the wire
/// directly via `with_chunk_slice` and flushing both `COUNTERS` and `ShardState` once on drop
/// (mirroring `PackReadGuard`), so atomic and status-report counters never diverge across normal
/// completion, mid-stream errors, or client disconnects.
struct BulkDirectGuard {
  /// RAII lease keeping the immutable owner-shard payload pinned without copying it.
  lease: BulkLease,
  /// Direct-streamed bytes confirmed across prior chunks.
  committed_bytes: u64,
  /// Direct-streamed bytes handed to `emit` on the most recent chunk, excluded if `emit` rejected
  /// the chunk before transmission.
  pending_bytes: u64,
}

impl BulkDirectGuard {
  /// Wraps a pinned [`BulkLease`] with zero direct-streamed bytes recorded yet.
  fn new(lease: BulkLease) -> Self {
    Self {
      lease,
      committed_bytes: 0,
      pending_bytes: 0,
    }
  }

  /// Advances prior `pending_bytes` into `committed_bytes` and stages `bytes` for the chunk just
  /// handed to `emit`.
  fn note_emitted(&mut self, bytes: u64) {
    self.committed_bytes = self.committed_bytes.saturating_add(self.pending_bytes);
    self.pending_bytes = bytes;
  }

  /// Drops `pending_bytes` when the caller rejects the chunk handed to `emit`.
  fn discard_pending(&mut self) {
    self.pending_bytes = 0;
  }
}

impl Drop for BulkDirectGuard {
  fn drop(&mut self) {
    hg_cache::flush_bulk_direct_stream_bytes(
      self.committed_bytes.saturating_add(self.pending_bytes),
    );
  }
}

/// An exchange's answer once made: whole, streamed from the store, or streamed from a pinned
/// owner-shard bulk cache lease (A-745, S7d2).
enum Made {
  /// The media type and the whole body.
  Whole(&'static [u8], Vec<u8>),
  /// A `getbundle` or `stream_out` answer, streamed from the store.
  Streamed(Box<hg_http::Streamed>),
  /// A cached `stream_out`, `stream2`, or full-clone `bundle2` payload streamed straight from RAM.
  CachedBulk {
    /// RAII guard holding the pinned [`BulkLease`] and flushing direct-streamed bytes on drop.
    guard: BulkDirectGuard,
    /// Next byte offset to emit.
    offset: usize,
    /// Derived write chunk size (`reply_write_window`).
    chunk_bytes: usize,
  },
}

/// Derived: reply write chunk target for cached bulk clone payloads: one cooperative shard copy
/// slice (`DaemonConfig::copy_slice_bytes`) bounded by one shard arena region
/// (`DaemonConfig::large_class_bytes`) and floored by [`reply_write_window`].
fn cached_bulk_chunk_bytes(request_room: u64) -> usize {
  let floor = reply_write_window(request_room);
  crate::state::with_state(|state| {
    let copy_slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(floor);
    let arena_region = usize::try_from(state.config.large_class_bytes).unwrap_or(floor);
    arena_region.min(copy_slice).max(floor)
  })
  .unwrap_or(floor)
}

/// Derived: reply write chunk target when uncontended: the edge's per-request client region room
/// (`RegionGeometry::total_bytes`), floored by `slates_http::MAX_LINE`, avoiding tens of thousands
/// of tiny 8 KiB HTTP chunked frames on bulk stream and bundle2 clones.
fn reply_write_window(request_room: u64) -> usize {
  usize::try_from(request_room)
    .unwrap_or(usize::MAX)
    .max(slates_http::MAX_LINE)
}

/// Shape: number of `slates_mem::large::floor()` slabs per pipelined Hg stream chunk batch (`2`
/// slabs = 2 MiB on 16 KiB pages, 512 KiB on 4 KiB pages): matches one Hg push segment (`2 MiB`)
/// so `Store::visit_places_bytes` coalesces whole segments while 1-deep `ChunkPrefetch` overlaps
/// store BLAKE3 verification with shard emission and TCP writes instead of blocking on a single
/// whole-repository `Want::Chunks` ask.
const STREAM_CHUNK_BATCH_SLABS: u64 = 2;

/// Derived: pipelined `Want::Chunks` batch cap for Hg stream clones (`STREAM_CHUNK_BATCH_SLABS` ×
/// `slates_mem::large::floor()`, floored at 1 byte).
fn stream_chunk_batch_bytes() -> u64 {
  u64::try_from(slates_mem::large::floor())
    .unwrap_or(u64::MAX)
    .saturating_mul(STREAM_CHUNK_BATCH_SLABS)
    .max(1)
}

/// Selects the pipelined chunk batch cap for `streamed` (`getbundle` changegroup uses the wider
/// `BulkPool`-sized batch; raw `stream_out` / `stream2` keeps `stream_chunk_batch_bytes`).
fn chunk_batch_cap_for(streamed: &hg_http::Streamed) -> u64 {
  if streamed.is_changegroup() {
    hg_bundle_parallel::getbundle_chunk_batch_bytes()
  } else {
    stream_chunk_batch_bytes()
  }
}

/// Format: bytes remembered by the per-shard link and engine statistics before both sums are halved, matching
/// `crate::vcs_store::upload::LINK_MEMORY` (64 MiB, a few clones of a mid-sized repository so old links fade).
const COMPRESSION_MEMORY_BYTES: u64 = 64 << 20;

/// Format: bytes waited on a link before compression trade-offs trust the link price, matching
/// `crate::vcs_store::upload::LINK_LEARNED_FROM` (1 MiB, past typical socket send buffers).
const LINK_LEARNED_FROM: u64 = 1 << 20;

/// Format: fastest compressing level for zlib (RFC 1950 / `deflateInit` level 1; level 0 is stored uncompressed),
/// bzip2 (level 1), and positive-level zstd (libzstd level 1).
const FASTEST_COMPRESSING_LEVEL: i32 = 1;

/// Observed throughput and ratio of one compression engine on this shard.
#[derive(Clone, Copy, Debug, Default)]
struct EngineStats {
  /// Cumulative nanoseconds spent producing and compressing bytes.
  encode_ns: u64,
  /// Cumulative uncompressed input bytes compressed.
  in_bytes: u64,
  /// Cumulative compressed wire bytes emitted.
  out_bytes: u64,
}

impl EngineStats {
  /// Records one measured compression turn, halving sums past [`COMPRESSION_MEMORY_BYTES`].
  fn record(&mut self, encode_ns: u64, in_bytes: u64, out_bytes: u64) {
    if in_bytes == 0 {
      return;
    }
    self.encode_ns = self.encode_ns.saturating_add(encode_ns);
    self.in_bytes = self.in_bytes.saturating_add(in_bytes);
    self.out_bytes = self.out_bytes.saturating_add(out_bytes);
    while self.in_bytes > COMPRESSION_MEMORY_BYTES {
      self.encode_ns /= 2;
      self.in_bytes /= 2;
      self.out_bytes /= 2;
    }
  }
}

/// Shape: number of compression engines tracked by [`CompressionLearner`].
const ENGINE_SLOTS: usize = 4;

/// Shape: dense slot index for [`Engine::Bzip2`] in [`CompressionLearner::engines`].
const BZIP2_ENGINE_SLOT: usize = 3;

/// Monotonic process-local nanosecond clock used strictly for one-time boot codec calibration
/// (works identically on shard threads and off-shard unit tests; R3).
fn calibration_now_ns() -> u64 {
  static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
  let origin = ORIGIN.get_or_init(std::time::Instant::now);
  u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Measured process-local boot calibration for Mercurial codecs plus staging-copy overhead (R3).
struct BootCalibration {
  engines: [EngineStats; ENGINE_SLOTS],
  /// Measured nanoseconds to stage and reassemble one [`hg_http::CALIBRATION_SAMPLE_BYTES`] buffer
  /// across worker slices (serial floor of parallel RFC 1950 zlib).
  staging_copy_ns: u64,
}

/// Shape: number of peer locality classes tracked separately by [`CompressionLearner`]
/// (`Loopback` vs `Remote`), preventing a slow remote reader from poisoning fast loopback links.
const LOCALITY_SLOTS: usize = 2;

/// Peer locality class partitioning [`CompressionLearner`] link pacing (R4, Blocker #6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PeerLocality {
  /// Local loopback connection (`127.0.0.0/8` or cleartext loopback HTTP edge).
  #[default]
  Loopback,
  /// Non-loopback / remote peer connection.
  Remote,
}

/// Returns whether `stream` is a loopback connection: on Unix, requires BOTH `local_addr()` AND
/// remote `getpeername()` to be loopback (zero `unsafe`).
#[cfg(unix)]
fn stream_is_loopback(stream: &slates_rt::tcp::TcpStream) -> bool {
  let local_loopback = stream
    .local_addr()
    .is_ok_and(|addr| addr.ip().is_loopback());
  if !local_loopback {
    return false;
  }
  rustix::net::getpeername(stream.as_fd())
    .ok()
    .flatten()
    .and_then(|raw| rustix::net::SocketAddr::try_from(raw).ok())
    .is_some_and(|addr| addr.ip().is_loopback())
}

/// Non-Unix counterpart of [`stream_is_loopback`]: checks `local_addr().is_loopback()` once
/// (paired with `!secure` and proxy-header checks in [`PeerLocality::from_request`]).
#[cfg(not(unix))]
fn stream_is_loopback(stream: &slates_rt::tcp::TcpStream) -> bool {
  stream
    .local_addr()
    .is_ok_and(|addr| addr.ip().is_loopback())
}

impl PeerLocality {
  /// Initial peer locality derived from transport security (`!secure`) and absence of
  /// reverse-proxy forwarding headers (`Forwarded` / `X-Forwarded-For`), so reverse-proxied WAN
  /// clients arriving over a loopback hop never share the `Loopback` compression pacing bucket.
  fn from_request(secure: bool, head: &Head<'_>) -> Self {
    if secure
      || head.fields.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case(b"forwarded") || name.eq_ignore_ascii_case(b"x-forwarded-for")
      })
    {
      Self::Remote
    } else {
      Self::Loopback
    }
  }

  /// Refines locality from the live socket when available: never upgrades a `Remote` (TLS or
  /// proxied) connection back to `Loopback`. On Unix, requires BOTH `local_addr` AND remote
  /// `peer_addr` (`getpeername`) to be loopback; on non-Unix, requires `local_addr` to be
  /// loopback (R4, Blocker #6, P3-3, P4-2).
  fn from_gone(gone: ClientGone<'_>, fallback: Self) -> Self {
    if fallback == Self::Remote {
      return Self::Remote;
    }
    let Some(stream) = gone.stream else {
      return fallback;
    };
    if stream_is_loopback(stream) {
      Self::Loopback
    } else {
      Self::Remote
    }
  }

  /// Dense slot index in [`CompressionLearner::links`].
  const fn slot(self) -> usize {
    match self {
      Self::Loopback => 0,
      Self::Remote => 1,
    }
  }
}

/// Measured link pacing bucket `(ns, wire_bytes)` for one [`PeerLocality`].
#[derive(Clone, Copy, Debug, Default)]
struct LinkBucket {
  ns: u64,
  bytes: u64,
}

impl LinkBucket {
  /// Records one paced or unblocked-fast link sample, halving past [`COMPRESSION_MEMORY_BYTES`].
  fn record(&mut self, (ns, bytes): (u64, u64)) {
    if bytes == 0 {
      return;
    }
    self.ns = self.ns.saturating_add(ns);
    self.bytes = self.bytes.saturating_add(bytes);
    while self.bytes > COMPRESSION_MEMORY_BYTES {
      self.ns /= 2;
      self.bytes /= 2;
    }
  }

  /// Whether enough bytes have been observed to trust this link's price.
  const fn is_pacing(self) -> bool {
    self.bytes >= LINK_LEARNED_FROM && self.ns > 0
  }
}

/// Tracks cumulative unblocked socket writes strictly past
/// [`crate::vcs_store::upload::SO_SNDBUF_CEILING`] (`4 MiB`), feeding a sound fast-delivery bound
/// back into [`CompressionLearner`] so a transiently slowed link heals automatically once fast
/// readers drain without backpressure (matching `Pacing::sent_git`, R3, Blocker #6).
#[derive(Clone, Copy, Debug, Default)]
struct UnblockedTracker {
  waited: bool,
  started_ns: Option<u64>,
  written_bytes: u64,
  write_ns_sum: u64,
  taught_bytes: u64,
  taught_ns: u64,
}

impl UnblockedTracker {
  /// Observes one `sent` write and returns an incremental `(delta_ns, delta_bytes)` fast-delivery
  /// bound strictly past `SO_SNDBUF_CEILING` when faster than the bucket's current `ns / byte`.
  fn observe(
    &mut self,
    sent: crate::vcs_store::upload::Sent,
    now_ns: u64,
    current: LinkBucket,
  ) -> Option<(u64, u64)> {
    if sent.waited {
      self.waited = true;
      return None;
    }
    if self.waited || sent.bytes == 0 || !current.is_pacing() {
      return None;
    }
    let started = *self
      .started_ns
      .get_or_insert_with(|| now_ns.saturating_sub(sent.ns));
    self.written_bytes = self.written_bytes.saturating_add(sent.bytes);
    self.write_ns_sum = self.write_ns_sum.saturating_add(sent.ns);
    let excess = self
      .written_bytes
      .saturating_sub(crate::vcs_store::upload::SO_SNDBUF_CEILING);
    if excess == 0 {
      return None;
    }
    let wall_ns = now_ns
      .saturating_sub(started)
      .max(self.write_ns_sum)
      .max(self.taught_ns);
    let faster = u128::from(wall_ns).saturating_mul(u128::from(current.bytes))
      < u128::from(current.ns).saturating_mul(u128::from(excess));
    if !faster {
      return None;
    }
    let new_bytes = excess.saturating_sub(self.taught_bytes);
    if new_bytes == 0 {
      return None;
    }
    let new_ns = wall_ns.saturating_sub(self.taught_ns);
    self.taught_bytes = excess;
    self.taught_ns = wall_ns;
    Some((new_ns, new_bytes))
  }
}

/// Process-wide one-time boot calibration cache for Mercurial codecs.
static BOOT_CALIBRATION: std::sync::OnceLock<BootCalibration> = std::sync::OnceLock::new();

/// Test helper: reports whether process boot calibration has already been warmed.
#[cfg(test)]
fn boot_calibration_is_warm() -> bool {
  BOOT_CALIBRATION.get().is_some()
}

/// Warms process-wide Mercurial HTTP codec calibration once at daemon startup so the first live
/// Hg request never stalls Shard 0 measuring codecs (`W13-6`, R3, R9).
pub(crate) fn warm_boot_calibration() {
  let _ = boot_calibration();
}

/// One-time per-process boot calibration of Mercurial stream codecs (`Uncompressed`, `Zstd` L1,
/// `Zlib` L1) and slice-staging copy cost on one shared 64 KiB VCS-like corpus (R3: measured from
/// this machine, never hardcoded; bypasses `KEPT_ZLIB_COMPRESS` TLS and eliminates cold
/// single-core zstd probes on live bulk clone streams).
fn boot_calibration() -> &'static BootCalibration {
  BOOT_CALIBRATION.get_or_init(|| {
    let corpus = hg_http::calibration_corpus();
    let mut engines = [EngineStats::default(); ENGINE_SLOTS];
    for (engine, level) in [
      (Engine::Uncompressed, 0),
      (Engine::Zstd, FASTEST_COMPRESSING_LEVEL),
      (Engine::Zlib, FASTEST_COMPRESSING_LEVEL),
    ] {
      if let (Some(cal), Some(slot)) = (
        hg_http::calibrate_engine_with_corpus(engine, level, &corpus, calibration_now_ns),
        engines.get_mut(engine_slot(engine)),
      ) {
        *slot = EngineStats {
          encode_ns: cal.encode_ns,
          in_bytes: cal.in_bytes,
          out_bytes: cal.out_bytes,
        };
      }
    }
    let copy_start = calibration_now_ns();
    let staged = core::hint::black_box(corpus.clone());
    let mut reassembled = Vec::with_capacity(staged.len());
    reassembled.extend_from_slice(core::hint::black_box(&staged));
    core::hint::black_box(&reassembled);
    let staging_copy_ns = calibration_now_ns().saturating_sub(copy_start);
    BootCalibration {
      engines,
      staging_copy_ns,
    }
  })
}

/// Per-shard learned link price (partitioned by [`PeerLocality`]) and per-engine compression
/// measurements (§4.17.3 "Learned tunables").
#[derive(Clone, Copy, Debug)]
struct CompressionLearner {
  /// Measured link wait time per [`PeerLocality`] (`[Loopback, Remote]`).
  links: [LinkBucket; LOCALITY_SLOTS],
  /// Observed stats per engine, indexed by [`engine_slot`], seeded from [`boot_calibration`].
  engines: [EngineStats; ENGINE_SLOTS],
  /// Whether each engine slot has received live stream measurements (replacing its boot seed).
  live_measured: [bool; ENGINE_SLOTS],
}

impl Default for CompressionLearner {
  fn default() -> Self {
    Self {
      links: [LinkBucket::default(); LOCALITY_SLOTS],
      engines: boot_calibration().engines,
      live_measured: [false; ENGINE_SLOTS],
    }
  }
}

/// Dense array slot for each [`Engine`].
const fn engine_slot(engine: Engine) -> usize {
  match engine {
    Engine::Uncompressed => 0,
    Engine::Zstd => 1,
    Engine::Zlib => 2,
    Engine::Bzip2 => BZIP2_ENGINE_SLOT,
  }
}

/// Fastest CPU level of `engine` when the link is not pacing writes (stored/minimum level the engine's codec accepts).
fn unpaced_level(engine: Engine) -> i32 {
  *engine.levels().start()
}

/// Fastest compressing level of `engine` when the link is pacing writes (0 for uncompressed, level 1 for codecs).
const fn paced_level(engine: Engine) -> i32 {
  match engine {
    Engine::Uncompressed => 0,
    Engine::Zstd | Engine::Zlib | Engine::Bzip2 => FASTEST_COMPRESSING_LEVEL,
  }
}

impl CompressionLearner {
  /// Returns the link bucket for `locality`.
  fn link(&self, locality: PeerLocality) -> LinkBucket {
    self.links.get(locality.slot()).copied().unwrap_or_default()
  }

  /// Records a paced socket write `(ns, wire_bytes)` for `locality`.
  fn learn_link_for(&mut self, locality: PeerLocality, sample: (u64, u64)) {
    if let Some(bucket) = self.links.get_mut(locality.slot()) {
      bucket.record(sample);
    }
  }

  /// Records a paced socket write `(ns, wire_bytes)` on the loopback locality bucket.
  #[cfg(test)]
  fn learn_link(&mut self, sample: (u64, u64)) {
    self.learn_link_for(PeerLocality::Loopback, sample);
  }

  /// Records one measured compression turn for `engine`, replacing the tiny boot calibration seed
  /// on the first live sample for that engine.
  fn learn_engine(&mut self, engine: Engine, encode_ns: u64, in_bytes: u64, out_bytes: u64) {
    if in_bytes == 0 {
      return;
    }
    let idx = engine_slot(engine);
    if let (Some(slot), Some(live)) = (self.engines.get_mut(idx), self.live_measured.get_mut(idx)) {
      if !*live {
        *slot = EngineStats::default();
        *live = true;
      }
      slot.record(encode_ns, in_bytes, out_bytes);
    }
  }

  /// Updates only the empirical compression ratio `(in_bytes, out_bytes)` for `engine`, preserving
  /// the current parallel-effective `encode_ns / in_bytes` rate so transient single-slice waves
  /// (e.g. concurrent-clone spikes dividing `effective_turn_room()` below `1 MiB`) never poison
  /// shard-wide `CompressionLearner` with single-core CPU timings (P3-1).
  fn learn_engine_ratio_only(
    &mut self,
    engine: Engine,
    workers: usize,
    in_bytes: u64,
    out_bytes: u64,
  ) {
    if in_bytes == 0 {
      return;
    }
    let current = self.effective_stats(engine, workers);
    let synth_encode_ns = if current.in_bytes > 0 {
      u64::try_from(
        u128::from(current.encode_ns)
          .saturating_mul(u128::from(in_bytes))
          .checked_div(u128::from(current.in_bytes))
          .unwrap_or(0),
      )
      .unwrap_or(u64::MAX)
    } else {
      0
    };
    self.learn_engine(engine, synth_encode_ns, in_bytes, out_bytes);
  }

  /// Chooses the offered engine and level on the loopback locality bucket.
  #[cfg(test)]
  fn choose(&self, media: Media, engines: &[Engine]) -> Compression {
    self
      .choose_for(
        PeerLocality::Loopback,
        media,
        engines,
        crate::bulk_pool::worker_count(),
      )
      .0
  }

  /// Chooses the offered engine and level on loopback for `workers` helpers (R8).
  #[cfg(test)]
  fn choose_for_workers(&self, media: Media, engines: &[Engine], workers: usize) -> Compression {
    let (chosen, avoided) = self.choose_for(PeerLocality::Loopback, media, engines, workers);
    if avoided {
      hg_bundle_parallel::record_single_core_probe_avoided();
    }
    chosen
  }

  /// Pure decision returning `(Compression, single_core_probe_avoided)` for `locality` and
  /// `workers` without touching `ShardState` (so callers holding a `ServedViews::lend` borrow
  /// flush telemetry strictly after `lend` returns; R2, Blocker #2).
  fn choose_for(
    &self,
    locality: PeerLocality,
    media: Media,
    engines: &[Engine],
    workers: usize,
  ) -> (Compression, bool) {
    let link = self.link(locality);
    let pacing = link.is_pacing();
    if media == Media::V1 {
      return (self.choose_v1(link, pacing, workers), false);
    }
    if !pacing {
      return (choose_unpaced(engines), false);
    }
    self.choose_paced(link, engines, workers)
  }

  /// Selects RFC 1950 zlib level for `application/mercurial-0.1` streams.
  fn choose_v1(&self, link: LinkBucket, pacing: bool, workers: usize) -> Compression {
    let compress = pacing
      && self.compare_cost_for_workers(link, Engine::Zlib, Engine::Uncompressed, workers)
        == core::cmp::Ordering::Less;
    Compression {
      engine: Engine::Zlib,
      level: if compress {
        FASTEST_COMPRESSING_LEVEL
      } else {
        0
      },
    }
  }

  /// Selects the lowest-cost engine on a paced link directly from boot-calibrated or live
  /// measurements, returning `(Compression, zstd_probe_avoided)`.
  fn choose_paced(
    &self,
    link: LinkBucket,
    engines: &[Engine],
    workers: usize,
  ) -> (Compression, bool) {
    let best = engines
      .iter()
      .copied()
      .filter(|&engine| {
        engine == Engine::Uncompressed
          || self
            .engines
            .get(engine_slot(engine))
            .is_some_and(|stats| stats.in_bytes > 0)
      })
      .min_by(|&a, &b| self.compare_cost_for_workers(link, a, b, workers))
      .or_else(|| engines.first().copied())
      .unwrap_or(Engine::Zlib);
    let zstd_unmeasured = engines.contains(&Engine::Zstd)
      && self
        .live_measured
        .get(engine_slot(Engine::Zstd))
        .is_some_and(|live| !*live);
    let avoided = zstd_unmeasured && best != Engine::Zstd;
    (
      Compression {
        engine: best,
        level: paced_level(best),
      },
      avoided,
    )
  }

  /// Effective `(encode_ns, in_bytes, out_bytes)` for `engine` with `workers` parallel helpers:
  /// before live samples arrive for `Engine::Zlib`, scales the boot-calibrated single-core encode
  /// time across `workers` plus measured slice-staging copy overhead (R3, R8).
  fn effective_stats(&self, engine: Engine, workers: usize) -> EngineStats {
    let idx = engine_slot(engine);
    let mut stats = self.engines.get(idx).copied().unwrap_or_default();
    let live = self.live_measured.get(idx).copied().unwrap_or(false);
    if engine == Engine::Zlib && !live && workers > 1 && stats.in_bytes > 0 {
      let par = u64::try_from(workers).unwrap_or(1).max(1);
      let parallel_encode = stats.encode_ns.div_ceil(par);
      stats.encode_ns = parallel_encode.saturating_add(boot_calibration().staging_copy_ns);
    }
    stats
  }

  /// Compares expected total ns per input byte of `a` vs `b`:
  /// `cost(e) = encode_ns / in_bytes + (out_bytes / in_bytes) * (link_ns / link_bytes)`.
  fn compare_cost_for_workers(
    &self,
    link: LinkBucket,
    a: Engine,
    b: Engine,
    workers: usize,
  ) -> core::cmp::Ordering {
    let (na, da) = self.engine_cost_fraction(link, a, workers);
    let (nb, db) = self.engine_cost_fraction(link, b, workers);
    na.saturating_mul(db).cmp(&nb.saturating_mul(da))
  }

  /// Exact rational `(num, den)` representing expected wall-clock nanoseconds per input byte.
  fn engine_cost_fraction(&self, link: LinkBucket, engine: Engine, workers: usize) -> (u128, u128) {
    let stats = self.effective_stats(engine, workers);
    if stats.in_bytes == 0 {
      return (u128::from(link.ns), u128::from(link.bytes.max(1)));
    }
    let link_b = u128::from(link.bytes.max(1));
    let link_n = u128::from(link.ns);
    let num = u128::from(stats.encode_ns)
      .saturating_mul(link_b)
      .saturating_add(u128::from(stats.out_bytes).saturating_mul(link_n));
    let den = u128::from(stats.in_bytes).saturating_mul(link_b);
    (num, den.max(1))
  }
}

/// Selects the lowest-CPU offered engine when link writes have not yet experienced backpressure.
fn choose_unpaced(engines: &[Engine]) -> Compression {
  let engine = engines
    .iter()
    .copied()
    .find(|engine| *engine == Engine::Uncompressed)
    .or_else(|| engines.first().copied())
    .unwrap_or(Engine::Zlib);
  Compression {
    engine,
    level: unpaced_level(engine),
  }
}

thread_local! {
  /// Per-shard learned Mercurial HTTP response compression state (thread-per-core, zero locks).
  static HG_COMPRESSION: RefCell<CompressionLearner> = RefCell::new(CompressionLearner::default());
}

/// §4.17.3 learned response compression chooser for standalone callers/tests on this shard.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LearnedCompressor;

impl Compressor for LearnedCompressor {
  fn choose(&mut self, media: Media, engines: &[Engine], _length: u64) -> Compression {
    let (chosen, avoided) = HG_COMPRESSION.with(|cell| {
      cell.borrow().choose_for(
        PeerLocality::Loopback,
        media,
        engines,
        crate::bulk_pool::worker_count(),
      )
    });
    if avoided {
      hg_bundle_parallel::record_single_core_probe_avoided();
    }
    chosen
  }
}

/// Scoped compression chooser bound to one connection's [`PeerLocality`] that defers
/// `ShardState` counter recording until after `HgStores::lend` releases its `RefCell<ShardState>`
/// borrow (Blocker #2).
#[derive(Clone, Copy, Debug)]
struct ScopedCompressor {
  locality: PeerLocality,
  probe_avoided: bool,
}

impl ScopedCompressor {
  const fn new(locality: PeerLocality) -> Self {
    Self {
      locality,
      probe_avoided: false,
    }
  }

  /// Flushes any deferred single-core probe-avoidance counter into `ShardState` once `lend` ends.
  fn flush_telemetry(&mut self) {
    if self.probe_avoided {
      self.probe_avoided = false;
      hg_bundle_parallel::record_single_core_probe_avoided();
    }
  }
}

impl Compressor for ScopedCompressor {
  fn choose(&mut self, media: Media, engines: &[Engine], _length: u64) -> Compression {
    let (chosen, avoided) = HG_COMPRESSION.with(|cell| {
      cell.borrow().choose_for(
        self.locality,
        media,
        engines,
        crate::bulk_pool::worker_count(),
      )
    });
    if avoided {
      self.probe_avoided = true;
    }
    chosen
  }
}

/// Returns `true` when the peer's TCP socket already has an end-of-stream (`FIN`) or error queued
/// without consuming any pipelined bytes (Blocker #7).
fn peer_already_gone(gone: ClientGone<'_>) -> bool {
  let Some(stream) = gone.stream else {
    return false;
  };
  let mut peeked = [0u8; 1];
  matches!(stream.peek_now(&mut peeked), Ok(Some(0)) | Err(_))
}

/// Races `work` against `gone`, aborting immediately if the peer already closed or disconnects
/// while `work` is awaited (dropping `work` and any in-flight `BulkPool` `BatchRunner` /
/// `ParallelBudgetGuard` immediately; Blocker #7).
async fn race_client_gone<T>(
  work: impl core::future::Future<Output = T>,
  gone: ClientGone<'_>,
) -> Result<T, Failed> {
  if peer_already_gone(gone) {
    return Err(Failed(Status::SERVICE_UNAVAILABLE));
  }
  match slates_rt::futures::race2(gone.gone(), work).await {
    slates_rt::futures::Either::First(()) => Err(Failed(Status::SERVICE_UNAVAILABLE)),
    slates_rt::futures::Either::Second(value) => Ok(value),
  }
}

/// What kind of Mercurial HTTP request a query string names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandKind {
  /// An hgweb browsing request (no `cmd`, or a stock `webcommands.__all__` view name): refused `503`.
  WebPage,
  /// A `cmd` query parameter that is empty or neither a 7.2 wire command nor a stock hgweb view: refused `400`.
  UnknownWire,
  /// A wire command in 7.2's table, with the permission it requires.
  Wire(Permission),
}

/// What a routed head names: its repository, and the wire command its query names, if any.
struct Routed {
  /// The repository's name.
  name: String,
  /// Whether the query names an hgweb page, an unknown/empty wire command, or a known wire command.
  command: CommandKind,
  /// Whether the command is `unbundle`, a push's bundle (the module doc's push).
  unbundle: bool,
  /// Whether the command is `pushkey`, landed as a push of one key (A-758).
  pushkey: bool,
  /// Whether the command is `batch`, whose `pushkey` calls are landed between its others (A-758).
  batch: bool,
}

/// What a request's credentials came to.
enum Proof {
  /// The principal they prove.
  Principal(Principal),
  /// None proved: `401` with the challenges.
  Unauthorized,
  /// None decided, with this status: the `Authorization` line itself refused (`400`), or a credential record that did
  /// not answer (`503`).
  Refused(Status),
}

/// Mercurial's site: the realm its challenges name, the room a request is charged to, and the authenticator,
/// repositories and stores it decides and answers with (the module doc).
pub(crate) struct HgSite<A, R, S> {
  /// The realm a `401`'s challenges name.
  realm: std::borrow::Cow<'static, str>,
  /// The room a request's route and exchange are each charged to: the edge's request room.
  room: u64,
  /// What proves credentials.
  authenticator: A,
  /// Where repositories are found.
  repositories: R,
  /// Where their stores are read.
  stores: S,
}

impl<A: Authenticator, R: Repositories, S: HgStores + Clone> HgSite<A, R, S> {
  /// A site naming `realm` in its challenges, charging each request to `room`.
  pub(crate) fn new(
    realm: impl Into<std::borrow::Cow<'static, str>>,
    room: u64,
    authenticator: A,
    repositories: R,
    stores: S,
  ) -> Self {
    Self {
      realm: realm.into(),
      room,
      authenticator,
      repositories,
      stores,
    }
  }

  /// The answer to `head`, on any connection, in the module doc's order.
  pub(crate) async fn answer(&mut self, head: &Head<'_>) -> Decided<HgExchange<S>> {
    self
      .answer_with_locality(head, PeerLocality::Loopback)
      .await
  }

  /// The answer to `head` with initial peer `locality`.
  async fn answer_with_locality(
    &mut self,
    head: &Head<'_>,
    locality: PeerLocality,
  ) -> Decided<HgExchange<S>> {
    let routed = match route(head, self.room) {
      Ok(routed) => routed,
      Err(status) => return refused_with(status, Fields::new(), false),
    };
    if matches!(routed.command, CommandKind::Wire(_))
      && head.method != GET
      && head.method != PUSH_METHOD
    {
      return refused_with(Status::METHOD_NOT_ALLOWED, allow(WIRE_METHODS), false);
    }
    let principal = match self.proof(head).await {
      Proof::Principal(principal) => principal,
      Proof::Unauthorized => return self.unauthorized(),
      Proof::Refused(status) => return refused_with(status, Fields::new(), false),
    };
    self
      .answer_with_principal(head, routed, principal, locality)
      .await
  }

  /// Resolves the repository, policy, and exchange for a routed Mercurial request whose
  /// `principal` is already proved.
  async fn answer_with_principal(
    &mut self,
    head: &Head<'_>,
    routed: Routed,
    principal: Principal,
    locality: PeerLocality,
  ) -> Decided<HgExchange<S>> {
    if let Located::Elsewhere(shard) = self.repositories.locate(&routed.name) {
      return Decided {
        answer: Answer::Move { shard },
        proven: true,
      };
    }
    let Some(repository) = self
      .repositories
      .find(&routed.name)
      .filter(|repository| repository.tool == VcsTool::Mercurial)
    else {
      return refused_with(Status::NOT_FOUND, Fields::new(), true);
    };
    // Capture the repository's epoch synchronously alongside the `RepositoryRecord` snapshot,
    // before any `.await` or socket body read, so a concurrent `SetRepositoryPolicy` or push can
    // never cause this pre-mutation snapshot to be published under a newer epoch (A-953 R3).
    let snapshot_epoch = hg_cache::current_epoch(repository.id);
    // A repository a takeover moved from this node is answered with where it went (A-921 part 2): Mercurial follows a
    // `307` at its first request, as git does (measured, hg 7.2.4).
    if let Some(elsewhere) = self.repositories.elsewhere(&repository).await {
      return super::git::moved(head, elsewhere);
    }
    if let Some(refused) = judged(&repository, &principal, head, routed.command) {
      return refused;
    }
    if !self.stores.holds(repository.id) {
      return super::store_unavailable(self.repositories.unrecovered(repository.id));
    }
    let batcher = routed
      .batch
      .then(|| (principal.clone(), head.method == PUSH_METHOD));
    let pusher = (routed.unbundle || routed.pushkey).then_some(principal);
    let room = match pusher {
      Some(_) => self.stores.push_room(repository.id).unwrap_or(self.room),
      None => self.room,
    };
    let pushing = (repository, snapshot_epoch, pusher, routed.pushkey);
    match HgExchange::new(self.stores.clone(), pushing, head, room) {
      Some(mut exchange) => {
        exchange.batcher = batcher;
        exchange.locality = locality;
        Decided {
          answer: Answer::Serve {
            fields: Fields::new(),
            head_only: false,
            status: StatusMode::Streamed,
            exchange,
          },
          proven: true,
        }
      }
      None => refused_with(Status::FIELDS_TOO_LARGE, Fields::new(), true),
    }
  }

  /// What `head`'s credentials prove, as git's site reads them.
  async fn proof(&self, head: &Head<'_>) -> Proof {
    let credential = match credential::credential(head) {
      Ok(Some(credential)) => credential,
      Ok(None) => return Proof::Unauthorized,
      Err(refused) if refused.status() == Status::UNAUTHORIZED => return Proof::Unauthorized,
      Err(refused) => return Proof::Refused(refused.status()),
    };
    match self.authenticator.prove(&credential).await {
      Ok(proven) => Proof::Principal(proven.principal),
      Err(Unproven::Unanswered) => Proof::Refused(Status::SERVICE_UNAVAILABLE),
      Err(Unproven::Unknown | Unproven::Expired | Unproven::Revoked | Unproven::NotAToken) => {
        Proof::Unauthorized
      }
    }
  }

  /// `401` with the challenges, Basic's first and then Bearer's.
  fn unauthorized(&self) -> Decided<HgExchange<S>> {
    let Ok(challenges) = credential::challenges(&self.realm) else {
      // A realm a challenge cannot carry is the operator's misconfiguration, never the client's.
      return refused_with(Status::INTERNAL_SERVER_ERROR, Fields::new(), false);
    };
    let fields: Fields = challenges
      .into_iter()
      .map(|challenge| (credential::WWW_AUTHENTICATE.to_vec(), challenge))
      .collect();
    refused_with(Status::UNAUTHORIZED, fields, false)
  }
}

impl<A: Authenticator, R: Repositories, S: HgStores + Clone> Site for HgSite<A, R, S> {
  type Exchange = HgExchange<S>;

  /// The site's answer, routing compression pacing into the loopback vs remote bucket (A-686,
  /// Blocker #6; auth and wire semantics remain transport-agnostic).
  async fn decide(&mut self, head: &Head<'_>, secure: bool) -> Decided<Self::Exchange> {
    self
      .answer_with_locality(head, PeerLocality::from_request(secure, head))
      .await
  }

  async fn decide_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &super::git::Proven,
  ) -> Decided<Self::Exchange> {
    let routed = match route(head, self.room) {
      Ok(routed) => routed,
      Err(status) => return refused_with(status, Fields::new(), true),
    };
    if matches!(routed.command, CommandKind::Wire(_))
      && head.method != GET
      && head.method != PUSH_METHOD
    {
      return refused_with(Status::METHOD_NOT_ALLOWED, allow(WIRE_METHODS), true);
    }
    self
      .answer_with_principal(
        head,
        routed,
        proven.principal.clone(),
        PeerLocality::from_request(secure, head),
      )
      .await
  }

  fn decide_cached_proven(
    &mut self,
    head: &Head<'_>,
    proven: &super::git::Proven,
  ) -> Option<Decided<Self::Exchange>> {
    self.try_serve_cached(head, &proven.principal)
  }

  fn try_prepare_fast_proven(
    &self,
    head: &Head<'_>,
    _buffered_body: Option<&[u8]>,
    proven: &super::git::Proven,
  ) -> Option<FastPrepared> {
    let (repo_name, cmd, args) = parse_fast_hg_small_request(head, self.room)?;
    let ready = self
      .repositories
      .try_hg_fast_lookup(repo_name, cmd, args, &proven.principal)?;
    if ready.is_owner {
      hg_cache::ensure_shared_small_ref(WireKeyRef {
        namespace: ready.namespace,
        repo_name,
        cmd,
        args,
      });
    }
    Some(FastPrepared::HgSmall {
      fields: HG_V1_FIELDS,
      handle: ready.handle,
    })
  }
}

impl<A: Authenticator, R: Repositories, S: HgStores + Clone> HgSite<A, R, S> {
  /// Serves a cacheable read-only `GET` Mercurial wire command directly on the accepting shard
  /// after proving credentials and enforcing live repository ACLs (`vcs_policy::reaches`), avoiding
  /// `Answer::Move` on Read-Anywhere hits. On the owner shard itself, validates live existence,
  /// takeover state, and policy version before hitting cache.
  fn try_serve_cached(
    &self,
    head: &Head<'_>,
    principal: &Principal,
  ) -> Option<Decided<HgExchange<S>>> {
    if head.method != GET || !wire_request(head, self.room) {
      return None;
    }
    let (namespace, _, _) = self.stores.cache_context()?;
    let routed = route(head, self.room).ok()?;
    if routed.command != CommandKind::Wire(Permission::Pull) {
      return None;
    }
    let key = head_small_wire_key(namespace, &routed.name, head, self.room)?;
    let (cached_repo, media_type, body, cached_policy_ver) = hg_cache::lookup_small(&key)?;
    let (policy_repo, is_owner) =
      self.validate_cached_repo(&routed.name, cached_repo, cached_policy_ver)?;
    if let Some(refused) = judged(&policy_repo, principal, head, routed.command) {
      return Some(refused);
    }
    if is_owner {
      hg_cache::ensure_shared_small(&key);
    }
    hg_cache::record_wire_hit();
    let exchange = HgExchange::cached_whole(
      self.stores.clone(),
      policy_repo,
      media_type,
      body,
      self.room,
    );
    Some(Decided {
      answer: Answer::Serve {
        fields: vec![(CONTENT_TYPE.to_vec(), media_type.to_vec())],
        head_only: false,
        status: StatusMode::Streamed,
        exchange,
      },
      proven: true,
    })
  }

  /// Validates a cached repository snapshot: off the owner shard returns `(snapshot, false)` (epoch
  /// already verified); on the owner shard cross-checks live existence, tool, takeover state, store
  /// availability, and policy version, invalidating immediately if any changed and returning
  /// `(live, true)` on success.
  fn validate_cached_repo(
    &self,
    name: &str,
    cached_repo: RepositoryRecord,
    cached_policy_ver: u64,
  ) -> Option<(RepositoryRecord, bool)> {
    if matches!(self.repositories.locate(name), Located::Elsewhere(_)) {
      return Some((cached_repo, false));
    }
    let live = self
      .repositories
      .find(name)
      .filter(|repo| repo.tool == VcsTool::Mercurial && repo.id == cached_repo.id);
    let Some(live) = live else {
      hg_cache::invalidate_repo_policy(cached_repo.id);
      return None;
    };
    if self.repositories.moved_here(&live)
      || !self.stores.holds(live.id)
      || live.policy.version != cached_policy_ver
    {
      hg_cache::invalidate_repo_policy(live.id);
      return None;
    }
    Some((live, true))
  }
}

/// The policy's refusal for a push wire command (`unbundle`, `pushkey`): method must be `POST` (`405`), and the
/// principal must hold at least one write right (`403`).
fn push_judged<E>(
  repository: &RepositoryRecord,
  principal: &Principal,
  head: &Head<'_>,
) -> Option<Decided<E>> {
  if head.method != PUSH_METHOD {
    return Some(refused_with(
      Status::METHOD_NOT_ALLOWED,
      allow(PUSH_METHOD),
      true,
    ));
  }
  let push = [Right::Submit, Right::Rewrite, Right::Delete];
  match vcs_policy::reaches(repository, principal, &push) {
    Ok(true) => None,
    Ok(false) => Some(refused_with(Status::FORBIDDEN, Fields::new(), true)),
    Err(_) => Some(refused_with(
      Status::INTERNAL_SERVER_ERROR,
      Fields::new(),
      true,
    )),
  }
}

/// The policy's refusal of `principal` on `repository` for a request of `command` kind, if any (the module doc,
/// steps 5 and 6): read first, then hgweb's pages (`503`) or unknown/empty wire commands (`400`), then a push's
/// method and rights.
fn judged<E>(
  repository: &RepositoryRecord,
  principal: &Principal,
  head: &Head<'_>,
  command: CommandKind,
) -> Option<Decided<E>> {
  let refused = |status| Some(refused_with(status, Fields::new(), true));
  match vcs_policy::reaches(repository, principal, &[Right::Read]) {
    Ok(true) => {}
    Ok(false) => return refused(Status::FORBIDDEN),
    // A policy its tool cannot read is a damaged record (A-622's guard keeps such rules out): never judged without it.
    Err(_) => return refused(Status::INTERNAL_SERVER_ERROR),
  }
  match command {
    CommandKind::WebPage => refused(Status::SERVICE_UNAVAILABLE),
    CommandKind::UnknownWire => refused(Status::BAD_REQUEST),
    CommandKind::Wire(Permission::Pull) => None,
    CommandKind::Wire(Permission::Push) => push_judged(repository, principal, head),
  }
}

/// Zero-allocation pre-check whether `query` could possibly carry a `cmd` parameter (returns
/// `true` conservatively if percent escapes are present; `false` immediately for Git queries such
/// as `service=git-upload-pack`, avoiding `slates_hg::http::command` allocations).
pub(crate) fn query_might_have_cmd(query: &[u8]) -> bool {
  if query.contains(&b'%') {
    return true;
  }
  query
    .split(|&b| b == b'&')
    .any(|field| field == b"cmd" || field.starts_with(b"cmd="))
}

/// Zero-allocation parser for plain unescaped `GET /<repo>?cmd=...` requests targeting cacheable
/// low-cardinality read-only Mercurial wire commands (`heads`, `capabilities`, `branchmap`,
/// `listkeys`), enforcing exact [`route`] + `hg_http::command` `Admission` parity (decoded path +
/// field bytes + per-field structural charge) and returning `None` on any escape, `X-Hg*` header,
/// admission overrun, or non-fast command so full `HgSite` routing runs unchanged.
fn parse_fast_hg_small_request<'a>(
  head: &Head<'a>,
  room: u64,
) -> Option<(&'a str, WireCmd, &'a [u8])> {
  if head.method != GET || head.framing != Framing::None {
    return None;
  }
  let Target::Path {
    path,
    query: Some(query),
  } = head.target
  else {
    return None;
  };
  if path.contains(&b'%') || path.contains(&b'+') || query.contains(&b'%') || query.contains(&b'+')
  {
    return None;
  }
  if head.fields.iter().any(|(name, _)| {
    name
      .get(..HG_FIELDS.len())
      .is_some_and(|prefix| prefix.eq_ignore_ascii_case(HG_FIELDS))
  }) {
    return None;
  }
  let mut admission = Admission::new(room);
  admission.charge(to_u64(path.len())).ok()?;
  let name_bytes = trimmed(path);
  if name_bytes.is_empty() {
    return None;
  }
  let repo_name = std::str::from_utf8(name_bytes).ok()?;
  let (cmd, args) = parse_fast_hg_query(query, &mut admission)?;
  Some((repo_name, cmd, args))
}

/// Extracts `(WireCmd, args)` from an unescaped Mercurial query string, matching `hg_wire::Fields`
/// semantics (last `cmd`, first `namespace`) and charging exact decoded field bytes plus
/// per-field structural overhead against `admission` in one pass.
fn parse_fast_hg_query<'a>(
  query: &'a [u8],
  admission: &mut Admission,
) -> Option<(WireCmd, &'a [u8])> {
  let mut last_cmd: Option<&[u8]> = None;
  let mut first_namespace: Option<&[u8]> = None;
  let mut field_bytes = 0usize;
  let mut field_count = 0usize;
  for field in query.split(|&b| b == b'&').filter(|f| !f.is_empty()) {
    let (name, value) = match field.iter().position(|&b| b == b'=') {
      Some(eq) => (
        field.get(..eq).unwrap_or_default(),
        field.get(eq.saturating_add(1)..).unwrap_or_default(),
      ),
      None => (field, &[][..]),
    };
    field_bytes = field_bytes
      .saturating_add(name.len())
      .saturating_add(value.len());
    field_count = field_count.saturating_add(1);
    if name == b"cmd" {
      last_cmd = Some(value);
    } else if name == b"namespace" && first_namespace.is_none() {
      first_namespace = Some(value);
    }
  }
  admission.charge(to_u64(field_bytes)).ok()?;
  admission
    .charge(to_u64(core::mem::size_of::<(&[u8], &[u8])>()).saturating_mul(to_u64(field_count)))
    .ok()?;
  match last_cmd? {
    b"heads" => Some((WireCmd::Heads, &[])),
    b"capabilities" => Some((WireCmd::Capabilities, &[])),
    b"branchmap" => Some((WireCmd::Branchmap, &[])),
    b"listkeys" => first_namespace.map(|ns| (WireCmd::Listkeys, ns)),
    _ => None,
  }
}

/// Whether `head` is a Mercurial wire request, read within `room`: its query names a command (`cmd`), as hgweb tells a
/// wire request from its pages (`wireprotoserver.handlewsgirequest` \[C\]: "if b'cmd' not in req.qsparams: return
/// False"). git's requests name none, so the daemon's edge hands Mercurial's site these alone ([`super::ToolSites`]); a
/// query that cannot be read within `room` names none.
pub(crate) fn wire_request(head: &Head<'_>, room: u64) -> bool {
  let Target::Path {
    query: Some(query), ..
  } = head.target
  else {
    return false;
  };
  if !query_might_have_cmd(query) {
    return false;
  }
  hg_http::command(query, &mut Admission::new(room)).is_ok_and(|command| command.is_some())
}

/// Classifies a query's `cmd` parameter into an hgweb browsing view, an unknown/empty command, or a known wire command.
fn command_kind(command: Option<&[u8]>) -> CommandKind {
  match command {
    None => CommandKind::WebPage,
    Some(name) => {
      if let Some(permission) = hg_http::permission(name) {
        CommandKind::Wire(permission)
      } else if HGWEB_COMMANDS.contains(&name) {
        CommandKind::WebPage
      } else {
        CommandKind::UnknownWire
      }
    }
  }
}

/// Returns the decoded repository name targeted by a Mercurial wire (`?cmd=`) request within
/// `room`, regardless of HTTP method so disallowed methods on registered multi-segment Mercurial
/// repositories reach `HgSite` (`405 Method Not Allowed`) instead of falling through to a parent
/// repository, or `None` when `head` is not a Mercurial wire request.
pub(crate) fn wire_repo_candidate(head: &Head<'_>, room: u64) -> Option<String> {
  if !wire_request(head, room) {
    return None;
  }
  route(head, room)
    .ok()
    .map(|routed| routed.name)
    .filter(|name| !name.is_empty())
}

/// Routes `head` (the module doc's names): its repository's name and its command's permission, each read within
/// `room`; refused `400` where the path's escapes cannot be read, `414` where the path or the query's fields are past
/// `room`, and `404` where no repository could be named.
fn route(head: &Head<'_>, room: u64) -> Result<Routed, Status> {
  let Target::Path { path, query } = head.target else {
    return Err(Status::NOT_FOUND);
  };
  let mut admission = Admission::new(room);
  if percent::names_any(path, PATH_REFUSED) {
    return Err(Status::BAD_REQUEST);
  }
  let length = percent::decoded_len(path).map_err(|_| Status::BAD_REQUEST)?;
  admission
    .charge(to_u64(length))
    .map_err(|_| Status::URI_TOO_LONG)?;
  let mut decoded = Vec::with_capacity(length);
  percent::decode_into(path, Plus::Plus, &mut decoded).map_err(|_| Status::BAD_REQUEST)?;
  let name = String::from_utf8(trimmed(&decoded).to_vec()).map_err(|_| Status::NOT_FOUND)?;
  let command = match query {
    Some(query) => hg_http::command(query, &mut admission).map_err(query_refused)?,
    None => None,
  };
  Ok(Routed {
    name,
    command: command_kind(command.as_deref()),
    unbundle: command.as_deref() == Some(hg_http::UNBUNDLE),
    pushkey: command.as_deref() == Some(slates_hg::serve::keys::COMMAND),
    batch: command.as_deref() == Some(hg_http::BATCH),
  })
}

/// The status of a query whose fields cannot be read: `414` where they are past the request's room, as a path past it
/// is (RFC 9110 §15.5.15: a target "longer than the server is willing to interpret"); `400` for every other refusal,
/// each named, so a refusal the codec adds is judged here before it compiles.
fn query_refused(refusal: hg_wire::Refusal) -> Status {
  match refusal {
    hg_wire::Refusal::PastAdmission(_) => Status::URI_TOO_LONG,
    hg_wire::Refusal::PostArguments
    | hg_wire::Refusal::MissingArgument { .. }
    | hg_wire::Refusal::MediaHeader => Status::BAD_REQUEST,
  }
}

/// `path` without the slashes at either end, as hgwebdir strips them.
fn trimmed(path: &[u8]) -> &[u8] {
  let start = path
    .iter()
    .position(|byte| *byte != SLASH)
    .unwrap_or(path.len());
  let end = path
    .iter()
    .rposition(|byte| *byte != SLASH)
    .map_or(start, |last| last.saturating_add(1));
  path.get(start..end.max(start)).unwrap_or_default()
}

/// The `Allow` field naming `methods`.
fn allow(methods: &[u8]) -> Fields {
  vec![(ALLOW.to_vec(), methods.to_vec())]
}

/// A refusal with `status` and `fields`; `proven` when the request's credentials proved a principal.
fn refused_with<E>(status: Status, fields: Fields, proven: bool) -> Decided<E> {
  Decided {
    answer: Answer::Refuse { status, fields },
    proven,
  }
}

/// A served request's exchange (the module doc's bounds): its arguments copied from the head, its body, and its answer
/// once the body has ended.
pub(crate) struct HgExchange<S: HgStores> {
  /// Where the repository's store is read.
  stores: S,
  /// The repository.
  repository: RepositoryRecord,
  /// Repository generation epoch captured synchronously alongside `repository` before any `.await`
  /// or body read so stale snapshots can never be published under a newer epoch.
  snapshot_epoch: u64,
  /// Who pushes, where the request is an `unbundle` or a `pushkey` (the module doc's push).
  pusher: Option<Principal>,
  /// Whether the push is a `pushkey`'s, answered as that command's string (A-758).
  pushkey: bool,
  /// Who sends a `batch`, and whether it came by `POST`, which a `pushkey` call among its calls needs (A-758).
  batcher: Option<(Principal, bool)>,
  /// The request's query.
  query: Vec<u8>,
  /// The request's `X-Hg` fields, name and value.
  fields: Vec<(Vec<u8>, Vec<u8>)>,
  /// The request's body.
  body: Vec<u8>,
  /// The room the exchange may still hold.
  room: Admission,
  /// The answer, once made or begun.
  answered: Option<Made>,
  /// A streamed answer's hold on the generation it began on (A-745 rule 4).
  generation: Option<S::Hold>,
  /// The edge's room for one request, which bounds a turn of a fetch's answer where the lender names none.
  request_room: u64,
  /// Whether a push's body ran past its room: its bytes let go as they arrive, and the push refused in Mercurial's
  /// words once the body has ended (A-711).
  past_room: bool,
  /// Write-wait tracker feeding the shard's learned compression estimator (§4.17.3).
  pacing: crate::vcs_store::upload::Pacing,
  /// Unblocked fast-delivery tracker healing slowed links strictly past `SO_SNDBUF_CEILING`.
  unblocked: UnblockedTracker,
  /// Peer locality class partitioning link pacing (`Loopback` vs `Remote`; Blocker #6).
  locality: PeerLocality,
  /// When a streamed answer began, until it ends: its span counted then
  /// ([`crate::vcs_store::hg_view::STREAM_SPAN_NS`]).
  streamed_since: Option<u64>,
  /// Total wire bytes already emitted on the active streamed reply (used to clamp owned turn slab
  /// reservations to remaining `exact_wire_len` when known; W13.2-B).
  streamed_emitted: u64,
  /// Bounded recorder teeing a bulk clone stream (`stream_out`, `stream2`, full `bundle2`) into
  /// the owner-shard bulk cache upon clean completion.
  bulk_recorder: Option<BulkRecorder>,
  /// At most 1 in-flight flat chunk prefetch (`<= 1 x turn_room`), dropped cleanly on `ClientGone`.
  prefetch: Option<ChunkPrefetch>,
  /// Stateful single-stream parallel RFC 1950 zlib encoder active when `Engine::Zlib` (`level > 0`)
  /// was chosen for a streamed reply (`W13-6`; dropped cleanly on `ClientGone`).
  parallel_zlib: Option<hg_bundle_parallel::ParallelZlibStream>,
  /// Whether `Content-Type` was already supplied in `Answer::Serve::fields` (true for Read-Anywhere
  /// small cache hits promoted straight into `Decision::ServeFixed`).
  head_fields_sent: bool,
  /// Whether the HTTP request method is `HEAD` (never opens a [`BulkRecorder`] since no body is
  /// streamed).
  head_only: bool,
}

impl<S: HgStores> HgExchange<S> {
  /// Constructs a pre-answered exchange for a Read-Anywhere small wire-cache hit.
  fn cached_whole(
    stores: S,
    repository: RepositoryRecord,
    media_type: &'static [u8],
    body: Vec<u8>,
    room: u64,
  ) -> Self {
    Self {
      stores,
      repository,
      snapshot_epoch: 0,
      pusher: None,
      pushkey: false,
      batcher: None,
      query: Vec::new(),
      fields: Vec::new(),
      body: Vec::new(),
      room: Admission::new(room),
      answered: Some(Made::Whole(media_type, body)),
      generation: None,
      request_room: room,
      past_room: false,
      pacing: crate::vcs_store::upload::Pacing::default(),
      unblocked: UnblockedTracker::default(),
      locality: PeerLocality::Loopback,
      streamed_since: None,
      streamed_emitted: 0,
      bulk_recorder: None,
      prefetch: None,
      parallel_zlib: None,
      head_fields_sent: true,
      head_only: false,
    }
  }

  /// The exchange for `head` on `repository`, by `pusher` where it is a push, its arguments copied and charged to
  /// `room`; none past it.
  fn new(
    stores: S,
    (repository, snapshot_epoch, pusher, pushkey): (RepositoryRecord, u64, Option<Principal>, bool),
    head: &Head<'_>,
    room: u64,
  ) -> Option<Self> {
    let mut admission = Admission::new(room);
    let query = match head.target {
      Target::Path { query, .. } => query.unwrap_or_default(),
      Target::Asterisk => &[],
    };
    let fields: Vec<(Vec<u8>, Vec<u8>)> = head
      .fields
      .iter()
      .filter(|(name, _)| {
        name
          .get(..HG_FIELDS.len())
          .is_some_and(|prefix| prefix.eq_ignore_ascii_case(HG_FIELDS))
      })
      .map(|(name, value)| (name.to_vec(), value.to_vec()))
      .collect();
    let held = fields
      .iter()
      .fold(to_u64(query.len()), |total, (name, value)| {
        total
          .saturating_add(to_u64(name.len()))
          .saturating_add(to_u64(value.len()))
      });
    admission.charge(held).ok()?;
    Some(Self {
      stores,
      repository,
      snapshot_epoch,
      pusher,
      pushkey,
      batcher: None,
      query: query.to_vec(),
      fields,
      body: Vec::new(),
      room: admission,
      answered: None,
      generation: None,
      request_room: room,
      past_room: false,
      pacing: crate::vcs_store::upload::Pacing::default(),
      unblocked: UnblockedTracker::default(),
      locality: PeerLocality::Loopback,
      streamed_since: None,
      streamed_emitted: 0,
      bulk_recorder: None,
      prefetch: None,
      parallel_zlib: None,
      head_fields_sent: false,
      head_only: head.method == super::HEAD,
    })
  }
}

impl<S: HgStores> Exchange for HgExchange<S> {
  fn head_fields_complete(&self) -> bool {
    self.head_fields_sent
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    match self.answered.as_ref() {
      Some(Made::Whole(_, body)) => u64::try_from(body.len()).ok(),
      Some(Made::CachedBulk {
        guard, offset: 0, ..
      }) => u64::try_from(guard.lease.total_len()).ok(),
      Some(Made::Streamed(streamed)) => streamed.exact_wire_len(),
      _ => None,
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match self.answered.as_ref() {
      Some(Made::Whole(_, body)) => Some((body.as_slice(), &[])),
      _ => None,
    }
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    // Main's hg leg at 608930048 (2026-11-25): a stream's turns ran about 100 ms apart; each write of its turns counted.
    if self.answered.is_some() || self.generation.is_some() {
      crate::vcs_store::hg_view::write_taken(sent.ns, sent.waited);
    }
    let locality = self.locality;
    if let Some(taught) = self.pacing.sent(sent) {
      let _ = self
        .unblocked
        .observe(sent, slates_rt::futures::now_ns(), LinkBucket::default());
      HG_COMPRESSION.with(|cell| cell.borrow_mut().learn_link_for(locality, taught));
      return;
    }
    let now_ns = slates_rt::futures::now_ns();
    let current = HG_COMPRESSION.with(|cell| cell.borrow().link(locality));
    if let Some(healed) = self.unblocked.observe(sent, now_ns, current) {
      HG_COMPRESSION.with(|cell| cell.borrow_mut().learn_link_for(locality, healed));
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    if self.past_room {
      return Ok(());
    }
    if self.room.charge(to_u64(run.len())).is_err() {
      if self.pusher.is_none() {
        return Err(Failed(Status::CONTENT_TOO_LARGE));
      }
      // A push past what its shard can hold is answered in Mercurial's words, as 7.2's client reads a refusal: the room of
      // the bytes let go given back, or a body that filled it leaves the words none.
      self.past_room = true;
      self
        .room
        .give_back(to_u64(core::mem::take(&mut self.body).len()));
      return Ok(());
    }
    self.body.extend_from_slice(run);
    Ok(())
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    if self.answered.is_some() {
      return Ok(());
    }
    self.locality = PeerLocality::from_gone(gone, self.locality);
    let query = core::mem::take(&mut self.query);
    let raw_fields = core::mem::take(&mut self.fields);
    let body = core::mem::take(&mut self.body);
    let fields: Vec<(&[u8], &[u8])> = raw_fields
      .iter()
      .map(|(name, value)| (name.as_slice(), value.as_slice()))
      .collect();
    let request = slates_hg::http::Request {
      query: &query,
      headers: &fields,
      body: &body,
    };
    let mut admission = self.room;
    if self.past_room {
      let answered = hg_http::pushed(&Outcome::Unprocessed(PAST_ROOM.to_vec()), &mut admission);
      self.answered = Some(Made::Whole(answered.media_type, answered.body));
      return Ok(());
    }
    // A whole answer is admitted the room a fetch's turn is (A-745 rule 2): what the repository's owner shard could admit
    // now, never what the request's bytes left of the edge's room. Found by use: `lookup default` over hg's own history
    // reads each head's manifest for its `.hgtags` (179,155 bytes), refused with 85,302 left.
    let mut answering = self
      .stores
      .fetch_turn(self.repository.id)
      .map_or(self.room, |(room, _)| Admission::new(room));
    if self.batcher.is_some() {
      return self.finish_batch(&request, &mut answering).await;
    }
    if self.pusher.is_some() {
      return self
        .finish_push((&query, &fields, body), &mut admission)
        .await;
    }
    self.finish_read(&request, &mut answering, gone).await
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    if self.head_fields_sent {
      return Ok(Fields::new());
    }
    let media_type = match self.answered.as_ref() {
      Some(Made::Whole(media_type, _)) => *media_type,
      Some(Made::Streamed(streamed)) => streamed.media_type(),
      Some(Made::CachedBulk { guard, .. }) => guard.lease.media_type(),
      None => return Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    };
    Ok(vec![(CONTENT_TYPE.to_vec(), media_type.to_vec())])
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self.answered.take() {
      Some(Made::Whole(_, mut body)) => {
        out.append(&mut body);
        Ok(false)
      }
      Some(Made::CachedBulk {
        guard,
        offset,
        chunk_bytes,
      }) => {
        let total_len = guard.lease.total_len();
        if offset >= total_len {
          return Ok(false);
        }
        let next = guard
          .lease
          .copy_chunk(offset, chunk_bytes, out)
          .map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
        if next < total_len {
          self.answered = Some(Made::CachedBulk {
            guard,
            offset: next,
            chunk_bytes,
          });
          Ok(true)
        } else {
          Ok(false)
        }
      }
      Some(Made::Streamed(streamed)) => self.reply_streamed(streamed, out, gone).await,
      None => Ok(false),
    }
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    if matches!(self.answered, Some(Made::CachedBulk { .. }))
      && let Some(Made::CachedBulk {
        guard,
        offset,
        chunk_bytes,
      }) = self.answered.take()
    {
      return self.reply_cached_bulk_into(guard, (offset, chunk_bytes), emit);
    }
    if matches!(self.answered, Some(Made::Streamed(_)))
      && let Some(Made::Streamed(streamed)) = self.answered.take()
    {
      return self
        .reply_streamed_into(streamed, scratch, gone, emit)
        .await;
    }
    scratch.clear();
    let more = self.reply(scratch, gone).await?;
    if !scratch.is_empty() {
      emit(scratch);
    }
    Ok(more)
  }

  fn reject_emitted_chunk(&mut self) {
    if let Some(Made::CachedBulk { guard, .. }) = self.answered.as_mut() {
      guard.discard_pending();
    }
  }
}

impl<S: HgStores> HgExchange<S> {
  /// Streams one slab slice of a cached bulk clone payload straight from `HG_BULK_CACHE` to `emit`
  /// via [`BulkLease::with_chunk_slice`] (zero intermediate copy into `Parts::reply`), keeping
  /// [`BulkDirectGuard`] armed in `self.answered` until the caller settles or drops the exchange so
  /// rejected chunks are excluded and atomic + `ShardState` counters flush together once on drop.
  fn reply_cached_bulk_into(
    &mut self,
    mut guard: BulkDirectGuard,
    (offset, chunk_bytes): (usize, usize),
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    let total_len = guard.lease.total_len();
    if offset >= total_len {
      return Ok(false);
    }
    let mut emitted_bytes = 0usize;
    let (next, ()) = guard
      .lease
      .with_chunk_slice(offset, chunk_bytes, |slice| {
        emitted_bytes = slice.len();
        if !slice.is_empty() {
          emit(slice);
        }
      })
      .map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
    if next <= offset && offset < total_len {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    }
    guard.note_emitted(u64::try_from(emitted_bytes).unwrap_or(0));
    let more = next < total_len;
    self.answered = Some(Made::CachedBulk {
      guard,
      offset: next,
      chunk_bytes,
    });
    Ok(more)
  }
  /// Serves an `unbundle` or `pushkey` exchange, an `unbundle`'s body given up to the push (A-997).
  async fn finish_push(
    &mut self,
    request: OwnedRequest<'_>,
    admission: &mut Admission,
  ) -> Result<(), Failed> {
    let Some(principal) = self.pusher.clone() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let pusher = (self.repository.id, &principal);
    let answered = if self.pushkey {
      let (query, headers, body) = &request;
      let request = hg_wire::Request {
        query,
        headers,
        body,
      };
      answered_pushkey(&mut self.stores, pusher, &request, admission).await
    } else {
      answered_push(&mut self.stores, pusher, request, admission).await
    }
    .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    self.answered = Some(Made::Whole(answered.media_type, answered.body));
    Ok(())
  }

  /// Serves a `batch` exchange: hits the small wire cache for cacheable read-only batches, uses
  /// the O(H) `fast_heads` path when unfiltered, and caches clean read-only batch replies.
  async fn finish_batch(
    &mut self,
    request: &hg_wire::Request<'_>,
    answering: &mut Admission,
  ) -> Result<(), Failed> {
    let Some((principal, posted)) = self.batcher.clone() else {
      return Err(Failed(Status::INTERNAL_SERVER_ERROR));
    };
    let cache_ctx = self.stores.cache_context();
    let cache_key = cache_ctx.and_then(|(ns, _, _)| {
      request_small_wire_key(ns, &self.repository.name, request, self.request_room)
    });
    self.try_local_small_hit(cache_key.as_ref());
    if self.answered.is_some() {
      return Ok(());
    }
    if cache_key.is_some() {
      hg_cache::record_wire_miss();
    }
    let fast = try_fast_read_batch(
      &mut self.stores,
      self.repository.id,
      request,
      answering,
      self.locality,
    );
    let answered = match fast {
      Some(answered) => answered,
      None => answered_batch(
        &mut self.stores,
        (self.repository.id, &principal, posted),
        request,
        answering,
      )
      .await?
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?,
    };
    self.maybe_publish_small(cache_ctx, cache_key, answered.media_type, &answered.body);
    self.answered = Some(Made::Whole(answered.media_type, answered.body));
    Ok(())
  }

  /// Serves a read-only wire exchange (`heads`, `capabilities`, `branchmap`, `listkeys`, `known`,
  /// `stream_out`, `getbundle`, `lookup`, etc.) with small wire caching, O(H) unfiltered `heads`,
  /// and owner-shard pinned bulk caching.
  async fn finish_read(
    &mut self,
    request: &hg_wire::Request<'_>,
    answering: &mut Admission,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    let _foreground = crate::vcs_store::foreground_turn();
    let cache_ctx = self.stores.cache_context();
    let small_key = cache_ctx.and_then(|(ns, _, _)| {
      request_small_wire_key(ns, &self.repository.name, request, self.request_room)
    });
    self.try_local_small_hit(small_key.as_ref());
    if self.answered.is_some() {
      return Ok(());
    }
    if small_key.is_some() {
      hg_cache::record_wire_miss();
    }
    if small_key
      .as_ref()
      .is_some_and(|key| key.cmd == WireCmd::Heads)
      && let Some(nodes) = self.stores.fast_heads(self.repository.id)
    {
      let body = encode_heads_body(&nodes);
      self.maybe_publish_small(cache_ctx, small_key, hg_wire::MEDIA_TYPE_V1, &body);
      self.answered = Some(Made::Whole(hg_wire::MEDIA_TYPE_V1, body));
      return Ok(());
    }
    let id = self.repository.id;
    let bulk_key = self.try_bulk_hit(request, cache_ctx);
    if self.answered.is_some() {
      return Ok(());
    }
    let mut compressor = ScopedCompressor::new(self.locality);
    let made = self
      .stores
      .lend(id, answering, |store, room| {
        match hg_http::begin(store, request, header_line(), &mut compressor, room) {
          hg_http::Begun::Answered(answered) => Made::Whole(answered.media_type, answered.body),
          hg_http::Begun::Streamed(streamed) => Made::Streamed(streamed),
        }
      })
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    compressor.flush_telemetry();
    match made {
      Made::Whole(media_type, body) => {
        self.maybe_publish_small(cache_ctx, small_key, media_type, &body);
        self.answered = Some(Made::Whole(media_type, body));
        Ok(())
      }
      Made::Streamed(streamed) => {
        self
          .begin_streamed(streamed, bulk_key, cache_ctx, gone)
          .await
      }
      Made::CachedBulk { .. } => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    }
  }

  /// Checks the owner-shard bulk cache for a cacheable full-clone request before invoking
  /// `hg_http::begin`, skipping graph discovery and compressor setup entirely on hit.
  fn try_bulk_hit(
    &mut self,
    request: &hg_wire::Request<'_>,
    cache_ctx: Option<(u64, usize, usize)>,
  ) -> Option<BulkKey> {
    let id = self.repository.id;
    let epoch = self.snapshot_epoch;
    if hg_cache::current_epoch(id) != epoch {
      return None;
    }
    let bulk_key = cache_ctx.and_then(|(ns, _, bulk_cap)| {
      (bulk_cap > 0).then_some(()).and_then(|()| {
        let fast_heads = self.stores.fast_heads(id);
        bulk_wire_key(
          ns,
          id,
          epoch,
          request,
          fast_heads.as_deref(),
          self.request_room,
        )
      })
    })?;
    if let Some(lease) = hg_cache::lease_bulk(&bulk_key, self.repository.policy.version) {
      hg_cache::record_bulk_hit();
      self.answered = Some(Made::CachedBulk {
        guard: BulkDirectGuard::new(lease),
        offset: 0,
        chunk_bytes: cached_bulk_chunk_bytes(self.request_room),
      });
      return None;
    }
    Some(bulk_key)
  }

  /// Checks this shard's small wire cache for `key`, setting `self.answered` on a live hit and
  /// restoring `SHARED_SMALL` if set-associative pressure evicted the shared copy. Skips the cache
  /// completely when `self.snapshot_epoch` is already stale so an in-flight exchange carrying a
  /// pre-mutation `RepositoryRecord` can never evict a newer entry or publish under a newer epoch.
  fn try_local_small_hit(&mut self, key: Option<&WireKey>) {
    let id = self.repository.id;
    let Some(key) = key else {
      return;
    };
    if hg_cache::current_epoch(id) != self.snapshot_epoch {
      return;
    }
    if let Some((_, media_type, body, policy_ver)) = hg_cache::lookup_small(key) {
      if policy_ver == self.repository.policy.version {
        hg_cache::ensure_shared_small(key);
        hg_cache::record_wire_hit();
        self.answered = Some(Made::Whole(media_type, body));
      } else {
        hg_cache::invalidate_repo_policy(id);
      }
    }
  }

  /// Publishes a non-error `application/mercurial-0.1` wire reply under `self.snapshot_epoch` into
  /// the shard's small cache and synchronously publishes one Read-Anywhere copy into the lock-free
  /// shared seqlock table when within the derived per-entry room.
  fn maybe_publish_small(
    &self,
    cache_ctx: Option<(u64, usize, usize)>,
    key: Option<WireKey>,
    media_type: &'static [u8],
    body: &[u8],
  ) {
    let (Some((_, small_cap, _)), Some(key)) = (cache_ctx, key) else {
      return;
    };
    if media_type != hg_wire::MEDIA_TYPE_V1 {
      return;
    }
    let entry = SmallEntry::new(
      &key,
      self.repository.id,
      self.snapshot_epoch,
      self.repository.clone(),
      media_type,
      body.to_vec(),
    );
    let max_shared = usize::try_from(self.request_room).unwrap_or(usize::MAX);
    hg_cache::publish_small(key, entry, small_cap, max_shared);
  }

  /// Starts a streamed reply (`stream_out`, `stream2`, `getbundle`, `lookup`) on a bulk cache
  /// miss, holding a generation, answering initial store wants (raced against `gone`), and
  /// attaching a bounded [`BulkRecorder`] when the stream is cacheable.
  async fn begin_streamed(
    &mut self,
    mut streamed: Box<hg_http::Streamed>,
    bulk_key: Option<BulkKey>,
    cache_ctx: Option<(u64, usize, usize)>,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    let id = self.repository.id;
    let policy_ver = self.repository.policy.version;
    if bulk_key.is_some() {
      hg_cache::record_bulk_miss();
    }
    self.streamed_since = Some(slates_rt::futures::now_ns());
    self.streamed_emitted = 0;
    // Taken in the turn the answer began, with no wait between, so every later turn reads what this one read.
    let mut held = Admission::new(self.request_room);
    let generation = self
      .stores
      .hold(id, &mut held)
      .ok_or(Failed(Status::SERVICE_UNAVAILABLE))?;
    // Answer any initial store wants before `reply_fields` commits HTTP 200 so a store refusal
    // answers 503 cleanly instead of truncating a 200 body, raced against `gone` (P3-2).
    if slates_hg::render::StoreWants::wants(&*streamed).is_some()
      && !race_client_gone(
        self
          .stores
          .answer_wants((&generation, id, self.request_room), &mut *streamed),
        gone,
      )
      .await?
    {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    }
    if !self.head_only
      && let (Some(key), Some((_, _, bulk_cap))) = (bulk_key, cache_ctx)
    {
      self.bulk_recorder =
        hg_cache::begin_bulk_recorder(key, policy_ver, streamed.media_type(), bulk_cap);
    }
    self.parallel_zlib = (streamed.engine() == Engine::Zlib && streamed.compression_level() > 0)
      .then(|| hg_bundle_parallel::ParallelZlibStream::new(streamed.compression_level()));
    self.generation = Some(generation);
    self.answered = Some(Made::Streamed(streamed));
    Ok(())
  }

  /// Per-connection effective turn room: divides the shard's `fetch_turn` room across concurrent
  /// active fetches on the same repository (`vcs_share::fetches_live`) so `N` concurrent clones
  /// stay strictly bounded inside `reserve_per_shard` while `N = 1` keeps 100% speed (Blocker #1).
  fn effective_turn_room(&self) -> u64 {
    let raw = self
      .stores
      .fetch_turn(self.repository.id)
      .map_or(self.request_room, |(room, _)| room);
    let concurrent = crate::vcs_share::fetches_live(self.repository.id).max(1);
    raw.checked_div(concurrent).unwrap_or(raw).max(1)
  }

  /// Takes `self.prefetch` if `want` is `Want::Chunks` and the active prefetch covers its prefix,
  /// returning `(prefetch, wanted_len)` (dropping any mismatched prefetch so stale work cancels).
  fn take_matching_prefetch(
    &mut self,
    want: &slates_hg::render::Want,
  ) -> Option<(ChunkPrefetch, usize)> {
    let slates_hg::render::Want::Chunks { places } = want else {
      return None;
    };
    let prefetch = self.prefetch.take()?;
    prefetch
      .places()
      .starts_with(places.as_slice())
      .then_some((prefetch, places.len()))
  }

  /// Finishes a matched 1-deep [`ChunkPrefetch`], truncating any prefix overshoot and delivering
  /// the flat chunk batch to `streamed` while racing against `gone`.
  async fn consume_matching_prefetch(
    &mut self,
    streamed: &mut hg_http::Streamed,
    wanted_len: usize,
    prefetch: ChunkPrefetch,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    let exact = prefetch.places().len() == wanted_len;
    let Some(mut flat) =
      race_client_gone(self.stores.finish_chunks_prefetch(prefetch), gone).await?
    else {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    };
    if !exact {
      flat.ranges.truncate(wanted_len);
    }
    record_prefetch_overlap();
    slates_hg::render::StoreWants::give_chunks_flat(&mut *streamed, flat);
    Ok(())
  }

  /// Fulfills `streamed`'s active store want, short-circuiting immediately when no want is pending
  /// (avoiding an extra `answer_wants` / `foreground_turn()` cycle), consuming a matching 1-deep
  /// in-flight [`ChunkPrefetch`] when available, and falling back to [`HgStores::answer_wants`]
  /// otherwise. Races awaits against `gone` so peer disconnect drops pending work immediately.
  async fn fulfill_streamed_wants(
    &mut self,
    streamed: &mut hg_http::Streamed,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    if self.generation.is_none() {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    }
    let Some(want) = slates_hg::render::StoreWants::wants(&*streamed) else {
      return Ok(());
    };
    if let Some((prefetch, wanted_len)) = self.take_matching_prefetch(want) {
      return self
        .consume_matching_prefetch(streamed, wanted_len, prefetch, gone)
        .await;
    }
    let Some(generation) = self.generation.as_ref() else {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    };
    if !race_client_gone(
      self.stores.answer_wants(
        (generation, self.repository.id, self.request_room),
        &mut *streamed,
      ),
      gone,
    )
    .await?
    {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    }
    Ok(())
  }

  /// Launches at most 1 bounded (`<= 1 x effective_turn_room`) active parallel flat chunk
  /// prefetch if none is in flight (or polls an existing in-flight prefetch non-blockingly so freed
  /// `BulkPool` helpers stay busy), overlapping parallel store reads with shard emission and TCP
  /// writes.
  async fn maybe_start_prefetch(
    &mut self,
    streamed: &hg_http::Streamed,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    if let Some(prefetch) = self.prefetch.as_mut() {
      prefetch.poll_progress().await;
      return Ok(());
    }
    let Some(generation) = self.generation.as_ref() else {
      return Ok(());
    };
    let turn_room = self.effective_turn_room();
    let places = match slates_hg::render::StoreWants::wants(streamed) {
      Some(slates_hg::render::Want::Chunks { places }) => places.clone(),
      None => match streamed.peek_next_chunks(turn_room) {
        Some(places) => places,
        None => return Ok(()),
      },
      Some(_) => return Ok(()),
    };
    if places.is_empty() {
      return Ok(());
    }
    self.prefetch = race_client_gone(
      self
        .stores
        .begin_chunks_prefetch(generation, self.repository.id, places, turn_room),
      gone,
    )
    .await?;
    Ok(())
  }

  /// Non-blockingly advances any active parallel [`ChunkPrefetch`] after `BulkPool` work completes.
  async fn poll_prefetch_progress(&mut self) {
    if let Some(prefetch) = self.prefetch.as_mut() {
      prefetch.poll_progress().await;
    }
  }

  /// Releases in-flight prefetch, cache recorder, parallel compressor, generation hold, and
  /// stream tracking state on error or end.
  fn clear_stream_state(&mut self) {
    self.prefetch = None;
    self.bulk_recorder = None;
    self.parallel_zlib = None;
    self.generation = None;
    self.streamed_since = None;
    self.streamed_emitted = 0;
    let _ = crate::vcs_store::parallel_read::reclaim_settled_cancellations();
  }

  /// Dispatches one ready stored revlog chunk batch from `streamed` across `BulkPool` helpers
  /// (`W12-A2b`, R2, R4, R8) while the next `ChunkPrefetch` runs concurrently across `BulkPool`,
  /// racing the `BulkPool` await against `gone` so disconnected peers cancel immediately.
  async fn maybe_parallel_decode_batch(
    &mut self,
    streamed: &mut hg_http::Streamed,
    gone: ClientGone<'_>,
  ) -> Result<(), Failed> {
    if crate::bulk_pool::worker_count() == 0 {
      return Ok(());
    }
    let Some(generation) = self.generation.as_ref() else {
      return Ok(());
    };
    let turn_room = self.effective_turn_room();
    let mut step_admission = Admission::new(turn_room);
    let Some(step_copy) = self
      .stores
      .lend_held(generation, &mut step_admission, |store, _| {
        store.step_copy()
      })
    else {
      return Ok(());
    };
    let budget = slates_hg::serve::getbundle::DecodeBudget {
      per_chunk_max_bytes: turn_room,
      batch_total_max_bytes: turn_room,
    };
    let Some(pending) = streamed.take_decode_batch(budget, step_copy) else {
      return Ok(());
    };
    let decoded =
      race_client_gone(hg_bundle_parallel::decode_batch_parallel(pending), gone).await?;
    streamed.give_decoded_batch(decoded);
    Ok(())
  }

  /// Derived binary target capacity for one owned streaming reply slab on recording streams: `0`
  /// when `parallel_zlib` is active (since `run_zlib_work_on_pool` reserves exact compressed bytes
  /// directly), otherwise `reply_write_window(self.request_room)` clamped to remaining
  /// `exact_wire_len` when known so typical turns perform zero reallocations at ~1.0x capacity
  /// (R3, W13.2-B).
  fn stream_slab_target(&self, streamed: &hg_http::Streamed) -> usize {
    if self.parallel_zlib.is_some() {
      return 0;
    }
    let window = reply_write_window(self.request_room);
    let Some(exact_total) = streamed.exact_wire_len() else {
      return window;
    };
    let remaining = exact_total.saturating_sub(self.streamed_emitted);
    usize::try_from(remaining).map_or(window, |left| window.min(left))
  }

  /// Advances a streamed store-backed reply by one reply run with 1-deep double-buffered async
  /// chunk prefetch, parallel `BulkPool` chunk decoding (`W12-A2b`), and optional parallel
  /// single-stream RFC 1950 zlib compression (`W13-6`), recording into `bulk_recorder` via slice
  /// append for callers that retain ownership of `out`.
  async fn reply_streamed(
    &mut self,
    streamed: Box<hg_http::Streamed>,
    out: &mut Vec<u8>,
    gone: ClientGone<'_>,
  ) -> Result<bool, Failed> {
    let before_out = out.len();
    let (more, byte_hint) = self.produce_streamed_run(streamed, out, gone).await?;
    let slice = out.get(before_out..).unwrap_or_default();
    self.streamed_emitted = self.streamed_emitted.saturating_add(to_u64(slice.len()));
    self.record_streamed_slice(byte_hint, slice, !more);
    Ok(more)
  }

  /// Server-edge streaming reply path: frames one run into an owned `slab`, emits `&slab` to the
  /// socket/connection, then moves dense large slabs zero-copy into `BulkRecorder::push_slab`
  /// (returning tiny tails or unrecorded buffers back to `scratch` for reuse; W13.2-B).
  async fn reply_streamed_into(
    &mut self,
    streamed: Box<hg_http::Streamed>,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    let recording_target = self
      .bulk_recorder
      .is_some()
      .then(|| self.stream_slab_target(&streamed));
    let mut slab = hg_stream_parallel::take_stream_slab(scratch, recording_target);
    let (more, _byte_hint) = match self.produce_streamed_run(streamed, &mut slab, gone).await {
      Ok(done) => done,
      Err(err) => {
        hg_stream_parallel::restore_stream_slab(scratch, slab);
        return Err(err);
      }
    };
    if !slab.is_empty() {
      emit(&slab);
      self.streamed_emitted = self.streamed_emitted.saturating_add(to_u64(slab.len()));
    }
    if let Some(leftover) = hg_stream_parallel::record_owned_slab(
      &mut self.bulk_recorder,
      recording_target.unwrap_or(0),
      slab,
      !more,
    ) {
      hg_stream_parallel::restore_stream_slab(scratch, leftover);
    }
    Ok(more)
  }

  /// Produces one streamed reply run into `out` and returns `(more, byte_hint)`, clearing stream
  /// state on any error so partial `BulkRecorder` slabs and in-flight prefetches never leak.
  async fn produce_streamed_run(
    &mut self,
    streamed: Box<hg_http::Streamed>,
    out: &mut Vec<u8>,
    gone: ClientGone<'_>,
  ) -> Result<(bool, Option<u64>), Failed> {
    match self.produce_streamed_run_inner(streamed, out, gone).await {
      Ok(done) => Ok(done),
      Err(err) => {
        self.clear_stream_state();
        Err(err)
      }
    }
  }

  /// Inner loop for [`Self::produce_streamed_run`] (caller clears stream state on any error).
  async fn produce_streamed_run_inner(
    &mut self,
    mut streamed: Box<hg_http::Streamed>,
    out: &mut Vec<u8>,
    gone: ClientGone<'_>,
  ) -> Result<(bool, Option<u64>), Failed> {
    if peer_already_gone(gone) {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    }
    let _foreground = crate::vcs_store::foreground_turn();
    let before_out = out.len();
    let started = slates_rt::futures::now_ns();
    let quantum = self
      .stores
      .fetch_turn(self.repository.id)
      .map_or(0, |(_, quantum)| quantum);
    loop {
      self.fulfill_streamed_wants(&mut streamed, gone).await?;
      self.maybe_start_prefetch(&streamed, gone).await?;
      self
        .maybe_parallel_decode_batch(&mut streamed, gone)
        .await?;
      self.poll_prefetch_progress().await;
      let more = self.advance_streamed_turn(&mut streamed, out, gone).await?;
      let byte_hint = streamed.stream_byte_hint();
      if !more {
        self.finish_streamed_state();
        return Ok((false, byte_hint));
      }
      let elapsed = slates_rt::futures::now_ns().saturating_sub(started);
      if out.len() > before_out
        || slates_hg::render::StoreWants::wants(&*streamed).is_none()
        || (quantum > 0 && elapsed >= quantum)
      {
        self.maybe_start_prefetch(&streamed, gone).await?;
        self.answered = Some(Made::Streamed(streamed));
        return Ok((true, byte_hint));
      }
    }
  }

  /// Finalizes telemetry, prefetch, parallel zlib, and generation hold at streamed reply EOF
  /// (caller commits `bulk_recorder` right after emitting the final slice or slab).
  fn finish_streamed_state(&mut self) {
    self.prefetch = None;
    self.parallel_zlib = None;
    self.generation = None;
    self.streamed_emitted = 0;
    if let Some(since) = self.streamed_since.take() {
      crate::vcs_store::hg_view::stream_spanned(slates_rt::futures::now_ns().saturating_sub(since));
    }
  }

  /// Runs one streamed turn either through the inline path (`Uncompressed`, `Zstd`, `Bzip2`, or
  /// stored zlib level 0) or through `ParallelZlibStream` (single-stream parallel RFC 1950 zlib).
  async fn advance_streamed_turn(
    &mut self,
    streamed: &mut hg_http::Streamed,
    out: &mut Vec<u8>,
    gone: ClientGone<'_>,
  ) -> Result<bool, Failed> {
    if self.parallel_zlib.is_some() {
      self.turn_parallel_zlib(streamed, out, gone).await
    } else {
      self.turn(streamed, out)
    }
  }

  /// Executes one bounded plain-staging loop inside `stores.lend_held`, passing full
  /// `effective_turn_room()` into `lend_held` (so `Indexed::new` view tables never fail spuriously
  /// on draft/obsmarker/bookmark repos) while bounding `step_plain` strictly by
  /// `limits.staging_cap`, rotating completed 128 KiB slices in O(1), and draining any deferred
  /// `DecodedChunkBatch` budget releases immediately after `lend_held` exits (R4, P1-1).
  fn run_plain_lend_pass(
    &mut self,
    streamed: &mut hg_http::Streamed,
    zstream: &mut hg_bundle_parallel::ParallelZlibStream,
    room: u64,
    limits: PlainStepLimits,
  ) -> Result<Option<PlainTurnPass>, Failed> {
    let generation = self
      .generation
      .as_ref()
      .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
    let mut view_admission = Admission::new(room);
    let mut units = 0u64;
    let mut at_ceiling = false;
    let mut hit_admission = false;
    let mut retry_staging_cap = None;
    let turned = self
      .stores
      .lend_held(generation, &mut view_admission, |store, view_room| {
        step_plain_inside_lend(
          (store, streamed, zstream),
          view_room,
          limits,
          (
            &mut units,
            &mut at_ceiling,
            &mut hit_admission,
            &mut retry_staging_cap,
          ),
        )
      });
    hg_bundle_parallel::drain_deferred_budget_releases();
    Ok(turned.map(|result| PlainTurnPass {
      result,
      units,
      at_ceiling,
      hit_admission,
      retry_staging_cap,
    }))
  }

  /// Accumulates plain bytes into `zstream` up to `target` (pre-reserving staging headroom against
  /// `ShardBudget` BEFORE entering `stores.lend_held`, lending full `effective_turn_room()` to
  /// `Indexed::new`, bounding `step_plain` by `staging_cap` with monotonic growth on
  /// `PastAdmission`, and settling/releasing unused overshoot immediately after `lend_held` exits).
  /// Returns `(more, hit_admission)`.
  fn step_plain_turn(
    &mut self,
    streamed: &mut hg_http::Streamed,
    zstream: &mut hg_bundle_parallel::ParallelZlibStream,
    target: usize,
  ) -> Result<(bool, bool), Failed> {
    let id = self.repository.id;
    let (_, quantum) = self.stores.fetch_turn(id).unwrap_or((self.request_room, 0));
    let room = self.effective_turn_room();
    let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum);
    let batch_cap = Some(chunk_batch_cap_for(streamed));
    let start = slates_rt::futures::now_ns();
    let turn_start_plain = zstream.plain_len();
    let mut staging_cap = hg_bundle_parallel::staging_pre_reserve(turn_start_plain, target, room);
    let mut staging_guard = hg_bundle_parallel::ParallelBudgetGuard::reserve(staging_cap)
      .map_err(|()| Failed(Status::SERVICE_UNAVAILABLE))?;
    let mut pass = self.run_plain_lend_pass(
      streamed,
      zstream,
      room,
      PlainStepLimits {
        staging_cap,
        turn_start_plain,
        target,
        quantum,
        ceiling,
        start,
        batch_cap,
      },
    )?;
    let mut retry_count = 0_u32;
    while let Some(PlainTurnPass {
      result:
        Err(slates_hg::serve::session::Refused::Serve(slates_hg::serve::Refusal::PastAdmission(past))),
      retry_staging_cap: Some(needed_cap),
      ..
    }) = pass
      && past.asked <= room
      && staging_cap < room
    {
      let retry_cap = next_plain_retry_cap(staging_cap, needed_cap, room, retry_count);
      if retry_cap <= staging_cap {
        break;
      }
      staging_guard
        .grow(retry_cap.saturating_sub(staging_cap))
        .map_err(|()| Failed(Status::SERVICE_UNAVAILABLE))?;
      staging_cap = retry_cap;
      retry_count = retry_count.saturating_add(1);
      pass = self.run_plain_lend_pass(
        streamed,
        zstream,
        room,
        PlainStepLimits {
          staging_cap,
          turn_start_plain,
          target,
          quantum,
          ceiling,
          start,
          batch_cap,
        },
      )?;
    }
    let budget_err = zstream.settle_staging(staging_guard).is_err();
    let finished = slates_rt::futures::now_ns();
    let (turned, units, at_ceiling, hit_admission) = match pass {
      Some(pass) => (
        Some(pass.result),
        pass.units,
        pass.at_ceiling,
        pass.hit_admission,
      ),
      None => (None, 0, false, false),
    };
    let report = slates_pace::Report {
      units,
      stop: at_ceiling.then_some(slates_pace::Stop::Ceiling),
      ..slates_pace::Report::default()
    };
    crate::vcs_store::hg_view::turn_taken();
    crate::vcs_store::hg_view::turn_lasted(finished.saturating_sub(start), &report);
    crate::vcs_store::hg_view::stage_tallied(streamed.take_stream_tally());
    if budget_err {
      return Err(Failed(Status::SERVICE_UNAVAILABLE));
    }
    match turned {
      Some(Ok(more)) => Ok((more, hit_admission)),
      Some(Err(_)) => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      None => Err(Failed(Status::SERVICE_UNAVAILABLE)),
    }
  }

  /// Runs one turn of single-stream parallel RFC 1950 zlib compression over `BulkPool` (`W13-6`).
  /// When `others_waiting()` / ceiling stops `step_plain_turn` below `target` (`more == true`),
  /// retains staged plain slices and yields immediately without synchronous inline compression
  /// (Blocker #3a). Updates `Engine::Zlib` via [`hg_bundle_parallel::classify_zlib_wave_learn`]
  /// (Blocker #6, P3-1), and races `flush_plain` against `gone` (Blocker #7).
  async fn turn_parallel_zlib(
    &mut self,
    streamed: &mut hg_http::Streamed,
    out: &mut Vec<u8>,
    gone: ClientGone<'_>,
  ) -> Result<bool, Failed> {
    let mut head_len = 0_u64;
    if let Some(head) = streamed.take_wire_head() {
      head_len = to_u64(head.len());
      out.extend_from_slice(&head);
    }
    let turn_room = self.effective_turn_room();
    let workers = crate::bulk_pool::worker_count();
    let target = hg_bundle_parallel::parallel_zlib_turn_target(turn_room, workers);
    let request_target = hg_bundle_parallel::parallel_zlib_turn_target(self.request_room, workers);
    let mut zstream = self
      .parallel_zlib
      .take()
      .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
    let (more, hit_admission) = if zstream.plain_len() >= target {
      (true, false)
    } else {
      self.step_plain_turn(streamed, &mut zstream, target)?
    };
    let should_flush =
      !more || zstream.plain_len() >= target || (hit_admission && !zstream.is_empty());
    let mut total_wrote = head_len;
    if should_flush {
      let report = race_client_gone(zstream.flush_plain(!more, out), gone).await??;
      match hg_bundle_parallel::classify_zlib_wave_learn(report, workers, target, request_target) {
        hg_bundle_parallel::ZlibWaveLearn::Full => {
          HG_COMPRESSION.with(|cell| {
            cell.borrow_mut().learn_engine(
              Engine::Zlib,
              report.elapsed_ns,
              report.plain_bytes,
              report.wire_bytes,
            );
          });
        }
        hg_bundle_parallel::ZlibWaveLearn::RatioOnly => {
          HG_COMPRESSION.with(|cell| {
            cell.borrow_mut().learn_engine_ratio_only(
              Engine::Zlib,
              workers,
              report.plain_bytes,
              report.wire_bytes,
            );
          });
        }
        hg_bundle_parallel::ZlibWaveLearn::Skip => {}
      }
      total_wrote = total_wrote.saturating_add(report.wire_bytes);
    }
    if total_wrote > 0
      && let Some(generation) = self.generation.as_ref()
    {
      self.stores.wrote(generation, total_wrote);
    }
    if more {
      self.parallel_zlib = Some(zstream);
    }
    Ok(more)
  }

  /// Tees emitted reply bytes into `bulk_recorder` (pre-sizing once from `byte_hint` when known),
  /// dropping it on overflow (releasing its budget reservation and active-key claim) and
  /// committing to the owner-shard bulk cache on completion.
  fn record_streamed_slice(&mut self, byte_hint: Option<u64>, slice: &[u8], done: bool) {
    let Some(mut recorder) = self.bulk_recorder.take() else {
      return;
    };
    if let Some(hint) = byte_hint
      && let Ok(hint_bytes) = usize::try_from(hint)
    {
      recorder.reserve_hint(hint_bytes);
    }
    if !recorder.extend(slice) {
      return;
    }
    if !done {
      self.bulk_recorder = Some(recorder);
      return;
    }
    let _cached = recorder.finish();
  }

  /// One turn of a streamed answer (A-745, §4.17.1 "A fetch's answer"): the repository's view lent for the turn alone,
  /// steps taken within the room the lender names until one shard quantum elapses while other tasks wait (so accept
  /// loops and sibling requests are never starved), or until one derived content window of reply bytes is ready when
  /// the shard is otherwise idle (avoiding hundreds of thousands of 64-byte revlog-entry turns on single-client stream
  /// clones), the answer ends, or the answer asks the changeset store; a step past the turn's room after others ends
  /// the turn, and is taken again by the next within a room of its own.
  fn turn(&mut self, streamed: &mut hg_http::Streamed, out: &mut Vec<u8>) -> Result<bool, Failed> {
    let id = self.repository.id;
    let (_, quantum) = self.stores.fetch_turn(id).unwrap_or((self.request_room, 0));
    let room = self.effective_turn_room();
    let ceiling = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum);
    let batch_cap = Some(chunk_batch_cap_for(streamed));
    let write_window = reply_write_window(self.request_room);
    let mut admission = Admission::new(room);
    let start = slates_rt::futures::now_ns();
    let generation = self
      .generation
      .as_ref()
      .ok_or(Failed(Status::INTERNAL_SERVER_ERROR))?;
    let before_out = out.len();
    let before_plain = streamed.plain_bytes();
    let engine = streamed.engine();
    let mut units = 0u64;
    let mut at_ceiling = false;
    let turned = self
      .stores
      .lend_held(generation, &mut admission, |store, room| {
        let mut taken = false;
        loop {
          let remaining_ceiling =
            ceiling.saturating_sub(slates_rt::futures::now_ns().saturating_sub(start));
          let cooperative_yield = (quantum > 0 && remaining_ceiling > 0).then_some((
            slates_rt::futures::others_waiting as fn() -> bool,
            remaining_ceiling,
          ));
          streamed.set_stream_pacing(cooperative_yield, batch_cap);
          units = units.saturating_add(1);
          match streamed.step(store, room, out) {
            // A step that asks the changeset store ends the turn: the store answers before the next one.
            Ok(true) if slates_hg::render::StoreWants::wants(&*streamed).is_some() => {
              break Ok(true);
            }
            Ok(true) => {
              taken = true;
              if quantum == 0 {
                break Ok(true);
              }
              let elapsed = slates_rt::futures::now_ns().saturating_sub(start);
              let stop_waiting = slates_rt::futures::others_waiting()
                || out.len().saturating_sub(before_out) >= write_window;
              if elapsed >= quantum && (stop_waiting || elapsed >= ceiling) {
                at_ceiling = !stop_waiting;
                break Ok(true);
              }
            }
            Ok(more) => break Ok(more),
            Err(slates_hg::serve::session::Refused::Serve(
              slates_hg::serve::Refusal::PastAdmission(_),
            )) if taken => {
              break Ok(true);
            }
            Err(refused) => break Err(refused),
          }
        }
      });
    hg_bundle_parallel::drain_deferred_budget_releases();
    let finished = slates_rt::futures::now_ns();
    let report = slates_pace::Report {
      units,
      stop: at_ceiling.then_some(slates_pace::Stop::Ceiling),
      ..slates_pace::Report::default()
    };
    crate::vcs_store::hg_view::turn_taken();
    let out_delta = u64::try_from(out.len().saturating_sub(before_out)).unwrap_or(u64::MAX);
    let plain_delta = streamed.plain_bytes().saturating_sub(before_plain);
    let comp_ns = if engine == Engine::Uncompressed {
      0
    } else {
      streamed.take_compress_ns()
    };
    // Level-0 stored zlib (`Media::V1` unpaced) emits ratio ~1.0 without compressing and must
    // never overwrite the level-1 `Engine::Zlib` ratio/speed seed (Blocker #6).
    if plain_delta > 0 && (engine == Engine::Uncompressed || streamed.compression_level() > 0) {
      HG_COMPRESSION.with(|cell| {
        cell
          .borrow_mut()
          .learn_engine(engine, comp_ns, plain_delta, out_delta);
      });
    }
    crate::vcs_store::hg_view::turn_lasted(finished.saturating_sub(start), &report);
    crate::vcs_store::hg_view::stage_tallied(streamed.take_stream_tally());
    // A-724 piece 3d: what the turn wrote, learned as the fetch's demand once its answer ends.
    self.stores.wrote(generation, out_delta);
    match turned {
      Some(Ok(more)) => Ok(more),
      Some(Err(_)) => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      None => Err(Failed(Status::SERVICE_UNAVAILABLE)),
    }
  }
}

/// Outcome of one `stores.lend_held` plain-staging pass inside [`HgExchange::step_plain_turn`].
struct PlainTurnPass {
  result: Result<bool, slates_hg::serve::session::Refused>,
  units: u64,
  at_ceiling: bool,
  hit_admission: bool,
  retry_staging_cap: Option<u64>,
}

/// Immutable per-pass bounds for [`step_plain_inside_lend`].
#[derive(Clone, Copy)]
struct PlainStepLimits {
  staging_cap: u64,
  turn_start_plain: usize,
  target: usize,
  quantum: u64,
  ceiling: u64,
  start: u64,
  batch_cap: Option<u64>,
}

/// Derived: geometric growth factor (`2x`) applied to `staging_cap` from retry `>= 1` on
/// streaming `PastAdmission` refusals in [`HgExchange::step_plain_turn`], bounding retries to
/// `ceil(log2(room / MAX_INLINE_DATA)) + 1` and discarded inflate work to `< 2 * min(P, room)`
/// (R3, R4).
const PLAIN_RETRY_GROWTH_FACTOR: u64 = 2;

/// Computes the next monotonic `staging_cap` on a `PastAdmission` retry: uses `needed_cap`
/// directly on retry `0` (so exact-size refusals never over-reserve under tight `ShardBudget`),
/// then doubles exponentially from retry `>= 1` up to `room`.
fn next_plain_retry_cap(staging_cap: u64, needed_cap: u64, room: u64, retry_count: u32) -> u64 {
  let grown = if retry_count == 0 {
    staging_cap.max(needed_cap)
  } else {
    staging_cap
      .saturating_mul(PLAIN_RETRY_GROWTH_FACTOR)
      .max(needed_cap)
  };
  grown.min(room)
}

/// Returns whether a `PastAdmission` inside [`step_plain_inside_lend`] should yield cleanly
/// (`Ok(true)` + `hit_admission`) rather than retrying immediately: when `staging_cap` capped
/// the step, yielding whenever `zstream` already holds staged bytes lets `turn_parallel_zlib`
/// flush them first (freeing `ShardBudget` before retrying on an empty `zstream`); when
/// `view_room` capped the step, yielding after prior progress (`taken`) gives the next turn a
/// fresh `view_room`.
fn can_yield_plain_admission(taken: bool, has_staged: bool, capped_by_staging: bool) -> bool {
  if capped_by_staging { has_staged } else { taken }
}

/// Computes the monotonic retry `staging_cap` when `step_plain` failed `PastAdmission` because
/// `staging_cap` (rather than `view_room`) capped the step.
fn record_plain_retry_cap(
  refused: &slates_hg::serve::session::Refused,
  capped_by_staging: bool,
  (step_budget, staged_this_turn, staging_cap): (u64, u64, u64),
) -> Option<u64> {
  if !capped_by_staging {
    return None;
  }
  let slates_hg::serve::session::Refused::Serve(slates_hg::serve::Refusal::PastAdmission(past)) =
    refused
  else {
    return None;
  };
  let in_step_charged = step_budget.saturating_sub(past.left);
  let step_needed = in_step_charged.saturating_add(past.asked);
  let needed = staged_this_turn
    .saturating_add(step_needed)
    .saturating_add(slates_hg::revlog_chunk::MAX_INLINE_DATA);
  Some(staging_cap.max(needed))
}

/// Accounts one successful `step_plain` iteration against `view_room` and `limits`, returning
/// `true` when the staging loop must stop (`target`, `staging_cap`, `view_room`, or shard quantum
/// reached).
fn finish_plain_step_ok(
  zstream: &mut hg_bundle_parallel::ParallelZlibStream,
  view_room: &mut Admission,
  (before_plain, charged): (usize, u64),
  limits: PlainStepLimits,
  (at_ceiling, hit_admission): (&mut bool, &mut bool),
) -> bool {
  let written = to_u64(zstream.plain_len().saturating_sub(before_plain));
  let framing = written.saturating_sub(charged);
  let _ = view_room.charge(charged);
  zstream.rotate_active_if_ready();
  if zstream.plain_len() >= limits.target {
    let _ = view_room.charge(framing);
    return true;
  }
  let new_staged = to_u64(zstream.plain_len().saturating_sub(limits.turn_start_plain));
  if (framing > 0 && view_room.charge(framing).is_err()) || new_staged >= limits.staging_cap {
    *hit_admission = true;
    return true;
  }
  plain_turn_quantum_hit(limits.quantum, limits.ceiling, limits.start, at_ceiling)
}

/// Inner plain-staging loop executed inside `stores.lend_held`, bounding each `step_plain` call
/// strictly by `min(view_room.left(), remaining_staging)` while `stores.lend_held` keeps full
/// `effective_turn_room()` for `Indexed::new` view tables (R4, P1-1).
fn step_plain_inside_lend(
  (store, streamed, zstream): (
    &impl slates_hg::serve::getbundle::Store,
    &mut hg_http::Streamed,
    &mut hg_bundle_parallel::ParallelZlibStream,
  ),
  view_room: &mut Admission,
  limits: PlainStepLimits,
  out_state: (&mut u64, &mut bool, &mut bool, &mut Option<u64>),
) -> Result<bool, slates_hg::serve::session::Refused> {
  let (units, at_ceiling, hit_admission, retry_staging_cap) = out_state;
  let mut taken = false;
  loop {
    let remaining_ceiling = limits
      .ceiling
      .saturating_sub(slates_rt::futures::now_ns().saturating_sub(limits.start));
    let cooperative_yield = (limits.quantum > 0 && remaining_ceiling > 0).then_some((
      slates_rt::futures::others_waiting as fn() -> bool,
      remaining_ceiling,
    ));
    streamed.set_stream_pacing(cooperative_yield, limits.batch_cap);
    *units = units.saturating_add(1);
    let before_plain = zstream.plain_len();
    let staged_this_turn = to_u64(before_plain.saturating_sub(limits.turn_start_plain));
    let remaining_staging = limits.staging_cap.saturating_sub(staged_this_turn);
    let view_left = view_room.left();
    let step_budget = view_left.min(remaining_staging);
    let capped_by_staging = remaining_staging < view_left;
    let mut step_admission = Admission::new(step_budget);
    match streamed.step_plain(store, &mut step_admission, zstream.plain_buf_mut()) {
      Ok(true) if slates_hg::render::StoreWants::wants(&*streamed).is_some() => {
        let _ = view_room.charge(step_budget.saturating_sub(step_admission.left()));
        zstream.rotate_active_if_ready();
        break Ok(true);
      }
      Ok(true) => {
        taken = true;
        let charged = step_budget.saturating_sub(step_admission.left());
        if finish_plain_step_ok(
          zstream,
          view_room,
          (before_plain, charged),
          limits,
          (at_ceiling, hit_admission),
        ) {
          break Ok(true);
        }
      }
      Ok(false) => {
        zstream.rotate_active_if_ready();
        break Ok(false);
      }
      Err(slates_hg::serve::session::Refused::Serve(slates_hg::serve::Refusal::PastAdmission(
        _,
      )))
        if can_yield_plain_admission(taken, !zstream.is_empty(), capped_by_staging) =>
      {
        *hit_admission = true;
        break Ok(true);
      }
      Err(refused) => {
        *retry_staging_cap = record_plain_retry_cap(
          &refused,
          capped_by_staging,
          (step_budget, staged_this_turn, limits.staging_cap),
        );
        break Err(refused);
      }
    }
  }
}

/// Checks whether a plain-staging turn hit its shard quantum (`others_waiting()` or `ceiling`).
fn plain_turn_quantum_hit(quantum: u64, ceiling: u64, start: u64, at_ceiling: &mut bool) -> bool {
  if quantum == 0 {
    return false;
  }
  let elapsed = slates_rt::futures::now_ns().saturating_sub(start);
  if elapsed >= quantum && (slates_rt::futures::others_waiting() || elapsed >= ceiling) {
    *at_ceiling = !slates_rt::futures::others_waiting();
    return true;
  }
  false
}

/// Slates' words for a push past what its repository's shard can hold (A-711).
const PAST_ROOM: &[u8] = b"push refused: its bundle is larger than its repository's shard can hold";

/// A request whose body is given up to what answers it: its query, its Mercurial headers and its body.
type OwnedRequest<'r> = (&'r [u8], &'r [(&'r [u8], &'r [u8])], Vec<u8>);

/// The answer to an `unbundle` by `principal` on repository `id` (the module doc's push): its `heads` and bundle read
/// from the request, the push landed through `stores` from the body's own bytes (A-997), and what it came to framed as
/// 7.2 frames it; none when the store is not lent.
async fn answered_push<S: HgStores>(
  stores: &mut S,
  (id, principal): (RepositoryId, &Principal),
  (query, headers, body): OwnedRequest<'_>,
  admission: &mut Admission,
) -> Option<Answered> {
  let request = hg_wire::Request {
    query,
    headers,
    body: &body,
  };
  let (heads, bundle) = match hg_http::unbundle_request(&request, admission) {
    Ok(read) => read,
    Err(answered) => return Some(answered),
  };
  // The bundle is the body past any arguments at its front (`hg_wire::payload`): it ends where the body does.
  let begins = body.len().saturating_sub(bundle.len());
  let given_up = to_u64(body.len());
  let pushing = OwnedPushing {
    principal,
    heads: &heads,
    bundle: OwnedBundle::new(body, begins),
  };
  let outcome = stores.push_owned(id, pushing, admission).await?;
  // The body went with the push: its room holds the answer, however little the push left beside it.
  admission.give_back(given_up);
  Some(hg_http::pushed(&outcome, admission))
}

/// The answer to a `batch` by `principal` on repository `id` (A-758, `slates_hg::serve::session::Batch`): its calls
/// answered a call at a time, each step over the view `stores` lends, a `pushkey` call's push landed through `stores` as
/// a lone `pushkey`'s is, only where the batch came by `POST` (`posted`; 7.2's "push requires POST request", `405`);
/// none when the store is not lent.
async fn answered_batch<S: HgStores>(
  stores: &mut S,
  (id, principal, posted): (RepositoryId, &Principal, bool),
  request: &hg_wire::Request<'_>,
  admission: &mut Admission,
) -> Result<Option<Answered>, Failed> {
  let mut batch = match hg_http::batch_request(request, admission) {
    Ok(batch) => batch,
    Err(answered) => return Ok(Some(answered)),
  };
  let transport = Transport::Http {
    header_line: header_line(),
  };
  loop {
    let stepped = stores.lend(id, admission, |store, room| {
      batch.step(store, transport, room)
    });
    let bundle = match stepped {
      None => return Ok(None),
      Some(Ok(BatchStep::Push(bundle))) => bundle,
      Some(Ok(BatchStep::Answered(answer))) => return Ok(Some(hg_http::batched(Ok(answer)))),
      Some(Ok(BatchStep::Store)) => {
        // A lookup call reaches the tags: the heads' `.hgtags` read from the node's changeset store, once for the
        // batch (A-767 C1, main's ruling (A)), under a generation held for the asks, then the batch stepped again.
        let room = admission.left();
        let Some(held) = stores.hold(id, &mut Admission::new(room)) else {
          return Ok(None);
        };
        if !stores.answer_wants((&held, id, room), &mut batch).await {
          return Ok(None);
        }
        continue;
      }
      Some(Err(refused)) => return Ok(Some(hg_http::batched(Err(refused)))),
    };
    if !posted {
      return Err(Failed(Status::METHOD_NOT_ALLOWED));
    }
    let Some(outcome) = stores
      .push(id, (principal, &HeadsArgument::Force, &bundle), admission)
      .await
    else {
      return Ok(None);
    };
    if let Err(refused) = batch.pushed(&outcome, admission) {
      return Ok(Some(hg_http::batched(Err(refused))));
    }
  }
}

/// The answer to a `pushkey` by `principal` on repository `id` (A-758, `slates_hg::serve::keys`): the push it is landed
/// as, made from `request`'s arguments, landed through `stores` with the `force` heads argument as an `unbundle` is,
/// and what it came to framed as the command's string; none when the store is not lent.
async fn answered_pushkey<S: HgStores>(
  stores: &mut S,
  (id, principal): (RepositoryId, &Principal),
  request: &hg_wire::Request<'_>,
  admission: &mut Admission,
) -> Option<Answered> {
  let bundle = match hg_http::pushkey_request(request, admission) {
    Ok(bundle) => bundle,
    Err(answered) => return Some(answered),
  };
  let outcome = stores
    .push(id, (principal, &HeadsArgument::Force, &bundle), admission)
    .await?;
  Some(hg_http::pushkeyed(&outcome, admission))
}

/// Format: 40 ASCII hex zeros encoding Mercurial's `NULL_NODE` in `getbundle` `common` arguments.
const NULL_NODE_HEX: &[u8] = b"0000000000000000000000000000000000000000";

/// Format: low-cardinality argument-free read-only Mercurial wire commands allowed inside a
/// cacheable `batch` request (never `pushkey`, `unbundle`, `known`, `between`, `branches`, or
/// `lookup`, so high-cardinality per-pull node queries never pollute the cache).
const CACHEABLE_NOARG_BATCH_COMMANDS: &[&[u8]] =
  &[b"branchmap", b"capabilities", b"heads", b"hello"];

/// Format: read-only string commands eligible for the fast O(H)-`heads` batch path without
/// `StoreWants`.
const FAST_BATCH_COMMANDS: &[&[u8]] = &[b"branchmap", b"capabilities", b"known", b"listkeys"];

/// Builds a [`WireKey`] from a `GET` request head (no body) for Read-Anywhere small-cache lookup.
fn head_small_wire_key(
  namespace: u64,
  repo_name: &str,
  head: &Head<'_>,
  room: u64,
) -> Option<WireKey> {
  let query = match head.target {
    Target::Path { query, .. } => query.unwrap_or_default(),
    Target::Asterisk => &[],
  };
  let headers: Vec<(&[u8], &[u8])> = head
    .fields
    .iter()
    .filter(|(name, _)| {
      name
        .get(..HG_FIELDS.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(HG_FIELDS))
    })
    .copied()
    .collect();
  let request = hg_wire::Request {
    query,
    headers: &headers,
    body: &[],
  };
  request_small_wire_key(namespace, repo_name, &request, room)
}

/// Builds a [`WireKey`] from a parsed Mercurial HTTP request when the command is a low-cardinality
/// deterministic read-only wire command (`heads`, `capabilities`, `branchmap`, `listkeys`, or
/// non-node read-only `batch`; `known` and node-bearing batches are never cached).
fn request_small_wire_key(
  namespace: u64,
  repo_name: &str,
  request: &hg_wire::Request<'_>,
  room: u64,
) -> Option<WireKey> {
  let mut admission = Admission::new(room);
  let mut buf = Vec::new();
  let fields = hg_wire::fields(request, &mut admission, &mut buf).ok()?;
  let (cmd, args) = match fields.command()? {
    b"heads" => (WireCmd::Heads, Vec::new()),
    b"capabilities" => (WireCmd::Capabilities, Vec::new()),
    b"branchmap" => (WireCmd::Branchmap, Vec::new()),
    b"listkeys" => (WireCmd::Listkeys, fields.value(b"namespace")?.to_vec()),
    b"batch" => {
      let cmds = fields.value(b"cmds").unwrap_or_default();
      if !is_cacheable_batch(cmds, room) {
        return None;
      }
      (WireCmd::Batch, cmds.to_vec())
    }
    _ => return None,
  };
  Some(WireKey {
    namespace,
    repo_name: repo_name.to_owned(),
    cmd,
    args,
  })
}

/// Whether one batch sub-call is a low-cardinality deterministic read-only command carrying no
/// per-pull node arguments.
fn is_cacheable_batch_call(call: &slates_hg::batch::Call<'_>) -> bool {
  if CACHEABLE_NOARG_BATCH_COMMANDS.contains(&call.command) {
    return call.arguments.is_empty();
  }
  call.command == b"listkeys"
    && call.arguments.len() == 1
    && call
      .arguments
      .first()
      .is_some_and(|(name, _)| *name == b"namespace")
}

/// Whether every sub-call in a `batch` `cmds` payload is a low-cardinality cacheable read command.
fn is_cacheable_batch(cmds: &[u8], room: u64) -> bool {
  let mut admission = Admission::new(room);
  let mut buf = Vec::new();
  let Ok(calls) = slates_hg::batch::calls(cmds, &mut admission, &mut buf) else {
    return false;
  };
  !calls.is_empty() && calls.iter().all(is_cacheable_batch_call)
}

/// Encodes newest-first topological head nodes as Mercurial's `heads` wire reply (`hex ... \n`,
/// or `0000...0000\n` for an empty repository), bit-identical to `slates_hg::serve::discovery::heads`.
fn encode_heads_body(nodes: &[slates_hg::Node]) -> Vec<u8> {
  let per_node = slates_hg::NODE_LEN.saturating_mul(2).saturating_add(1);
  let mut out = Vec::with_capacity(nodes.len().max(1).saturating_mul(per_node));
  if nodes.is_empty() {
    slates_hg::pushkey::encode_hex(&slates_hg::NULL_NODE, &mut out);
  }
  for (position, node) in nodes.iter().enumerate() {
    if position > 0 {
      out.push(b' ');
    }
    slates_hg::pushkey::encode_hex(node, &mut out);
  }
  out.push(b'\n');
  out
}

/// Fast path for read-only `batch` requests containing `heads` on an unfiltered repository:
/// answers `heads` in O(H) via `HgStores::fast_heads` and answers sibling read-only string
/// commands (`capabilities`, `branchmap`, `listkeys`, `known`) in one `stores.lend`, falling back
/// to `answered_batch` (`None`) for any push, `lookup`, or error case.
fn try_fast_read_batch<S: HgStores>(
  stores: &mut S,
  id: RepositoryId,
  request: &hg_wire::Request<'_>,
  admission: &mut Admission,
  locality: PeerLocality,
) -> Option<Answered> {
  let mut parse_room = Admission::new(admission.left());
  let mut fbuf = Vec::new();
  let fields = hg_wire::fields(request, &mut parse_room, &mut fbuf).ok()?;
  let cmds = fields.value(b"cmds").unwrap_or_default();
  let mut cbuf = Vec::new();
  let calls = slates_hg::batch::calls(cmds, &mut parse_room, &mut cbuf).ok()?;
  let has_heads = calls.iter().any(|call| call.command == b"heads");
  if !has_heads
    || !calls
      .iter()
      .all(|call| call.command == b"heads" || FAST_BATCH_COMMANDS.contains(&call.command))
  {
    return None;
  }
  let head_nodes = stores.fast_heads(id)?;
  let heads_answer = encode_heads_body(&head_nodes);
  let mut compressor = ScopedCompressor::new(locality);
  let results = stores.lend(id, admission, |store, room| {
    let mut answers = Vec::with_capacity(calls.len());
    for call in &calls {
      if call.command == b"heads" {
        answers.push(heads_answer.clone());
        continue;
      }
      let answered = run_fast_subcall(store, call.command, &call.arguments, &mut compressor, room)?;
      answers.push(answered);
    }
    Some(answers)
  })??;
  compressor.flush_telemetry();
  let slices: Vec<&[u8]> = results.iter().map(Vec::as_slice).collect();
  let mut encoded = Vec::new();
  slates_hg::batch::encode_results(&slices, &mut encoded);
  Some(Answered {
    media_type: hg_wire::MEDIA_TYPE_V1,
    body: encoded,
    refused: None,
  })
}

/// Evaluates one non-`heads` read-only batch sub-call against a lent store; returns `None` if it
/// refuses or streams so the caller falls back to `answered_batch`.
fn run_fast_subcall(
  store: &impl Store,
  command: &[u8],
  arguments: &[(&[u8], &[u8])],
  compressor: &mut ScopedCompressor,
  room: &mut Admission,
) -> Option<Vec<u8>> {
  let mut form = Vec::with_capacity(arguments.len().saturating_add(1));
  form.push((b"cmd".as_slice(), command));
  form.extend_from_slice(arguments);
  let mut query = Vec::new();
  hg_wire::encode_form(&form, &mut query);
  let sub = hg_wire::Request {
    query: &query,
    headers: &[],
    body: &[],
  };
  match hg_http::begin(store, &sub, header_line(), compressor, room) {
    hg_http::Begun::Answered(answered)
      if answered.refused.is_none() && answered.media_type == hg_wire::MEDIA_TYPE_V1 =>
    {
      Some(answered.body)
    }
    _ => None,
  }
}

/// Builds a [`BulkKey`] for cacheable full-clone streams (`stream_out`, `stream2`, or full-history
/// `getbundle`), encoding canonical sorted request arguments and `X-HgProto-*` capability headers
/// so cached bytes are bit-identical for matching clients without running `hg_http::begin` on hit.
fn bulk_wire_key(
  namespace: u64,
  repo_id: RepositoryId,
  epoch: u64,
  request: &hg_wire::Request<'_>,
  fast_heads: Option<&[slates_hg::Node]>,
  room: u64,
) -> Option<BulkKey> {
  let mut admission = Admission::new(room);
  let mut buf = Vec::new();
  let fields = hg_wire::fields(request, &mut admission, &mut buf).ok()?;
  let command = fields.command()?;
  let mut variant = encode_proto_headers(request.headers);
  if command == b"stream_out" {
    return Some(BulkKey {
      namespace,
      repo_id,
      epoch,
      kind: BulkKind::StreamOut,
      variant,
    });
  }
  if command != b"getbundle" {
    return None;
  }
  let args = fields
    .arguments(slates_hg::wire::Spec(b"*"), &mut admission)
    .ok()?;
  let kind = classify_getbundle_bulk(&args, fast_heads)?;
  let mut sorted: Vec<(&[u8], &[u8])> = args.dictionary.clone();
  sorted.sort_unstable();
  for (name, value) in sorted {
    variant.push(0);
    variant.extend_from_slice(name);
    variant.push(b'=');
    variant.extend_from_slice(value);
  }
  Some(BulkKey {
    namespace,
    repo_id,
    epoch,
    kind,
    variant,
  })
}

/// Encodes all `X-HgProto-*` request headers in canonical sorted lowercase order for bulk cache keys.
fn encode_proto_headers(headers: &[(&[u8], &[u8])]) -> Vec<u8> {
  /// Format: Mercurial HTTP protocol negotiation header prefix (`internals.wireprotocol` [B]).
  const HG_PROTO_PREFIX: &[u8] = b"x-hgproto-";
  let mut proto: Vec<(Vec<u8>, &[u8])> = headers
    .iter()
    .filter(|(name, _)| {
      name
        .get(..HG_PROTO_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(HG_PROTO_PREFIX))
    })
    .map(|(name, value)| (name.to_ascii_lowercase(), *value))
    .collect();
  proto.sort_unstable();
  let mut out = Vec::new();
  for (name, value) in proto {
    out.extend_from_slice(&name);
    out.push(b':');
    out.extend_from_slice(value);
    out.push(0);
  }
  out
}

/// Classifies a `getbundle` request as cacheable `Stream2` (`stream=1`) or `FullBundle2` (`common`
/// empty/null and `heads` absent/empty or matching every topological head).
fn classify_getbundle_bulk(
  args: &slates_hg::wire::Arguments<'_>,
  fast_heads: Option<&[slates_hg::Node]>,
) -> Option<BulkKind> {
  if args.entry(b"stream") == Some(b"1") {
    return Some(BulkKind::Stream2);
  }
  if !common_is_empty_or_null(args.entry(b"common")) {
    return None;
  }
  let heads = args.entry(b"heads").unwrap_or_default();
  if !heads.is_empty() && !heads_match_all(heads, fast_heads?) {
    return None;
  }
  Some(BulkKind::FullBundle2)
}

/// Whether `common` is absent, empty, or the single 40-hex-zero `NULL_NODE`.
fn common_is_empty_or_null(common: Option<&[u8]>) -> bool {
  matches!(common, None | Some(b"") | Some(NULL_NODE_HEX))
}

/// Whether the space-separated hex `heads` argument matches the exact set of `expected` heads.
fn heads_match_all(heads: &[u8], expected: &[slates_hg::Node]) -> bool {
  let mut asked = Vec::with_capacity(expected.len());
  for item in heads.split(|byte| *byte == b' ') {
    if item.len() != slates_hg::NODE_LEN.saturating_mul(2) {
      return false;
    }
    let Ok(Some(node)) = slates_hg::pushkey::hex_node(item) else {
      return false;
    };
    asked.push(node);
  }
  if asked.len() != expected.len() {
    return false;
  }
  asked.sort_unstable();
  let mut want = expected.to_vec();
  want.sort_unstable();
  asked == want
}

#[cfg(test)]
#[path = "tests/hg.rs"]
mod tests;

#[cfg(test)]
mod w12_a2_tests {
  use std::collections::BTreeMap;
  use std::future::Future;
  use std::pin::pin;
  use std::task::{Context, Poll, Waker};

  use slates_db::HostId;
  use slates_db::catalog::{
    ObjectFormat, Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
  };
  use slates_hg::index::{HgIndex, Log, NewChangeset, NewRevision, ToSize};
  use slates_hg::render::{FlatChunks, StepCopy, StoredPlace, StoredRevision, Want};
  use slates_hg::revlog_chunk::{self, Pass};
  use slates_hg::serve::indexed::{Indexed, State as IndexedState};
  use slates_hg::{Admission, NULL_NODE, Node};
  use slates_http::head::{Head, HeadReader, Progress};
  use slates_vcs::ContentStore;

  use super::{
    ChunkPrefetch, Compression, CompressionLearner, ENGINE_SLOTS, Engine, EngineStats,
    HG_COMPRESSION, HgExchange, HgStores, Media, engine_slot, hg_bundle_parallel,
    prefetch_overlaps,
  };
  use crate::repository::hg_push::Pushing;
  use crate::vcs_http::{ClientGone, Exchange};

  const REPO_ID: RepositoryId = RepositoryId { bytes: [0xA2; 16] };

  fn poll_now<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
      Poll::Ready(out) => out,
      Poll::Pending => panic!("w12_a2 mock future must resolve synchronously"),
    }
  }

  fn parse_head<'a>(raw: &'a [u8]) -> Head<'a> {
    let mut room = slates_http::Admission::new(1 << 20);
    let mut reader = HeadReader::new();
    match reader.read(raw, &mut room).unwrap() {
      Progress::Complete { value, .. } => value,
      Progress::Partial => panic!("incomplete test HTTP head"),
    }
  }

  fn repo_record() -> RepositoryRecord {
    RepositoryRecord {
      index_bits: 0,
      id: REPO_ID,
      name: "w12-a2".to_owned(),
      tool: VcsTool::Mercurial,
      format: ObjectFormat::Sha1,
      default_branch: None,
      owner: Principal::Uid {
        host: HostId(0),
        uid: 1,
      },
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

  fn node_for(kind: u8, idx: u32) -> Node {
    let mut out = [0u8; 20];
    out[0] = kind;
    let bytes = idx.to_be_bytes();
    out[16] = bytes[0];
    out[17] = bytes[1];
    out[18] = bytes[2];
    out[19] = bytes[3].saturating_add(1);
    out
  }

  fn encode_hex_node(node: &Node) -> String {
    let mut out = Vec::new();
    slates_hg::pushkey::encode_hex(node, &mut out);
    String::from_utf8(out).unwrap()
  }

  struct Fixture {
    index: HgIndex,
    content: ContentStore,
    rows: BTreeMap<(Vec<u8>, Node), StoredRevision>,
    chunks: BTreeMap<([u8; 32], u64), Vec<u8>>,
    tip: Node,
  }

  impl Fixture {
    fn build(revs: u32) -> Self {
      let mut content = ContentStore::new(1 << 24, 1 << 20).unwrap();
      let mut index = HgIndex::new();
      let mut rows = BTreeMap::new();
      let mut chunks = BTreeMap::new();
      let mut cl_lens = Vec::new();
      let mut mf_lens = Vec::new();
      let mut file_lens: BTreeMap<Vec<u8>, Vec<u32>> = BTreeMap::new();
      let mut prev_cl = NULL_NODE;
      let mut prev_mf = NULL_NODE;
      let mut file_prev: BTreeMap<Vec<u8>, Node> = BTreeMap::new();
      let mut payload_counter = 1u64;

      let mut store_rev = |log_name: &[u8], node: Node, plain: &[u8]| -> StoredRevision {
        let mut stored_chunk = Vec::new();
        let len = revlog_chunk::chunk(plain, Pass::Send, &mut stored_chunk).unwrap();
        let mut payload = [0u8; 32];
        payload[..8].copy_from_slice(&payload_counter.to_le_bytes());
        payload_counter = payload_counter.saturating_add(1);
        let place = StoredPlace {
          payload,
          offset: 0,
          len,
          chunk: true,
        };
        let rev = StoredRevision {
          text: *blake3::hash(plain).as_bytes(),
          base: None,
          place,
        };
        rows.insert((log_name.to_vec(), node), rev);
        chunks.insert((payload, 0), stored_chunk);
        rev
      };

      for rev in 0..revs {
        let cnode = node_for(1, rev);
        let mnode = node_for(2, rev);
        let fpath = format!("dir/file-{}.txt", rev % 4).into_bytes();
        let fnode = node_for(3, rev);
        let fp1 = file_prev.get(&fpath).copied().unwrap_or(NULL_NODE);
        let mut fbody = Vec::with_capacity(1024);
        let mut seed = u64::from(rev)
          .wrapping_mul(0x9E37_79B9_7F4A_7C15)
          .wrapping_add(1);
        for _ in 0..1024 {
          seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
          fbody.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
        }
        let f_stored = store_rev(&fpath, fnode, &fbody);
        file_prev.insert(fpath.clone(), fnode);

        let mut mbody = Vec::new();
        for (path, node) in &file_prev {
          mbody.extend_from_slice(path);
          mbody.push(0);
          mbody.extend_from_slice(encode_hex_node(node).as_bytes());
          mbody.push(b'\n');
        }
        let m_stored = store_rev(b"\0manifest", mnode, &mbody);

        let cbody = format!(
          "{}\nauthor <a@example.com>\n0 0\n{}\n\ncommit {rev}\n",
          encode_hex_node(&mnode),
          String::from_utf8_lossy(&fpath)
        )
        .into_bytes();
        let c_stored = store_rev(b"\0changelog", cnode, &cbody);
        let c_cid = content.put(&cbody).unwrap();
        let branch: &[u8] = if rev % 5 == 0 { b"stable" } else { b"default" };
        let _ = index
          .append_changesets(
            &mut content,
            &[NewChangeset {
              node: cnode,
              p1: prev_cl,
              p2: NULL_NODE,
              flags: 0,
              len: cbody.len() as u64,
              text: c_cid,
              manifest: mnode,
              closed: false,
              branch,
            }],
          )
          .unwrap();
        prev_cl = cnode;
        cl_lens.push(u32::try_from(c_stored.place.len).unwrap());

        let m_cid = content.put(&mbody).unwrap();
        let _ = index
          .append_revisions(
            &mut content,
            Log::Manifest,
            &[NewRevision {
              node: mnode,
              p1: prev_mf,
              p2: NULL_NODE,
              link: cnode,
              flags: 0,
              len: mbody.len() as u64,
              bytes: m_cid,
              block: None,
            }],
          )
          .unwrap();
        prev_mf = mnode;
        mf_lens.push(u32::try_from(m_stored.place.len).unwrap());

        let f_cid = content.put(&fbody).unwrap();
        let _ = index
          .append_revisions(
            &mut content,
            Log::File(&fpath),
            &[NewRevision {
              node: fnode,
              p1: fp1,
              p2: NULL_NODE,
              link: cnode,
              flags: 0,
              len: fbody.len() as u64,
              bytes: f_cid,
              block: None,
            }],
          )
          .unwrap();
        file_lens
          .entry(fpath)
          .or_default()
          .push(u32::try_from(f_stored.place.len).unwrap());
      }

      for (path, lens) in &file_lens {
        index
          .keep_sized(
            &mut content,
            Log::File(path),
            ToSize {
              from: 0,
              lengths: lens,
              streamable: true,
            },
          )
          .unwrap();
      }
      index
        .keep_sized(
          &mut content,
          Log::Manifest,
          ToSize {
            from: 0,
            lengths: &mf_lens,
            streamable: true,
          },
        )
        .unwrap();
      index
        .keep_sized(
          &mut content,
          Log::Changelog,
          ToSize {
            from: 0,
            lengths: &cl_lens,
            streamable: true,
          },
        )
        .unwrap();
      Self {
        index,
        content,
        rows,
        chunks,
        tip: prev_cl,
      }
    }

    fn fetch_flat(&self, places: &[StoredPlace]) -> FlatChunks {
      let mut data = Vec::new();
      let mut ranges = Vec::with_capacity(places.len());
      for place in places {
        let bytes = self
          .chunks
          .get(&(place.payload, place.offset))
          .expect("stored chunk");
        let start = u32::try_from(data.len()).unwrap();
        data.extend_from_slice(bytes);
        let end = u32::try_from(data.len()).unwrap();
        ranges.push(start..end);
      }
      FlatChunks { data, ranges }
    }
  }

  struct MockHgStores<'f> {
    fixture: &'f Fixture,
    flat_and_prefetch: bool,
    turn_room: u64,
  }

  impl HgStores for MockHgStores<'_> {
    type Store<'s> = Indexed<'s>;
    type Hold = RepositoryId;

    fn holds(&self, id: RepositoryId) -> bool {
      id == REPO_ID
    }

    fn lend<R>(
      &mut self,
      id: RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      if id != REPO_ID {
        return None;
      }
      let state = IndexedState {
        roots: &[],
        bookmarks: &[],
        publishing: true,
        markers: &[],
      };
      let view = Indexed::new(
        &self.fixture.index,
        &self.fixture.content,
        state,
        (StepCopy::unlearned(2048, 64), room),
      )
      .ok()?;
      Some(step(&view, room))
    }

    async fn push(
      &mut self,
      _id: RepositoryId,
      _pushing: Pushing<'_>,
      _room: &mut Admission,
    ) -> Option<slates_hg::push::Outcome> {
      None
    }

    fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
      (id == REPO_ID).then_some((self.turn_room, 0))
    }

    fn hold(&mut self, id: RepositoryId, _room: &mut Admission) -> Option<RepositoryId> {
      (id == REPO_ID).then_some(id)
    }

    fn lend_held<R>(
      &mut self,
      hold: &RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      self.lend(*hold, room, step)
    }

    async fn answer_wants(
      &mut self,
      _ctx: (&RepositoryId, RepositoryId, u64),
      wants: &mut dyn slates_hg::render::StoreWants,
    ) -> bool {
      while let Some(want) = wants.wants().cloned() {
        match want {
          Want::Rows { logs } => {
            let found = logs
              .iter()
              .map(|(log, nodes)| {
                nodes
                  .iter()
                  .map(|node| self.fixture.rows.get(&(log.clone(), *node)).copied())
                  .collect()
              })
              .collect();
            wants.give_rows(found);
          }
          Want::Chunks { places } => {
            if self.flat_and_prefetch {
              wants.give_chunks_flat(self.fixture.fetch_flat(&places));
            } else {
              wants.give_chunks(self.fixture.fetch_flat(&places).into_vecs());
            }
          }
          Want::Texts { .. } => return false,
        }
      }
      true
    }

    async fn begin_chunks_prefetch(
      &mut self,
      _hold: &RepositoryId,
      _id: RepositoryId,
      places: Vec<StoredPlace>,
      room: u64,
    ) -> Option<ChunkPrefetch> {
      if !self.flat_and_prefetch {
        return None;
      }
      let cap = room.min(u64::from(u32::MAX));
      let mut admission = Admission::new(cap);
      for place in &places {
        admission.charge(place.len).ok()?;
      }
      let chunks = self.fixture.fetch_flat(&places);
      Some(ChunkPrefetch::Ready { places, chunks })
    }
  }

  fn drive_exchange(fixture: &Fixture, raw_req: &[u8], flat_and_prefetch: bool) -> Vec<u8> {
    let head = parse_head(raw_req);
    let stores = MockHgStores {
      fixture,
      flat_and_prefetch,
      turn_room: 16 * 1024,
    };
    let mut exchange =
      HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
    let mut out = Vec::new();
    poll_now(exchange.body_end(ClientGone::never())).unwrap();
    let _ = poll_now(exchange.reply_fields()).unwrap();
    while poll_now(exchange.reply(&mut out, ClientGone::never())).unwrap() {}
    out
  }

  fn assert_client_gone_prefetch_drop(fixture: &Fixture, req: &[u8], baseline: &[u8]) {
    let head = parse_head(req);
    let stores = MockHgStores {
      fixture,
      flat_and_prefetch: true,
      turn_room: 16 * 1024,
    };
    let mut cancelled =
      HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
    poll_now(cancelled.body_end(ClientGone::never())).unwrap();
    let mut partial = Vec::new();
    let mut saw_live_prefetch = false;
    for _ in 0..32 {
      if !poll_now(cancelled.reply(&mut partial, ClientGone::never())).unwrap() {
        break;
      }
      if cancelled.prefetch.is_some() {
        saw_live_prefetch = true;
        break;
      }
    }
    assert!(
      saw_live_prefetch,
      "expected live 1-deep prefetch before ClientGone drop"
    );
    drop(cancelled);
    assert_eq!(drive_exchange(fixture, req, true), baseline);
  }

  fn assert_w12_counters_advanced(before: (u64, u64, u64, u64)) {
    let (flat_before, overlaps_before, direct_before, rbc_before) = before;
    assert!(
      slates_hg::render::flat_chunk_batches() > flat_before,
      "flat_chunk_batches must advance"
    );
    assert!(
      prefetch_overlaps() > overlaps_before,
      "prefetch_overlaps must advance"
    );
    assert!(
      slates_hg::serve::http::uncompressed_direct_writes() > direct_before,
      "uncompressed_direct_writes must advance"
    );
    assert!(
      slates_hg::render::rbc_sequential_scans() > rbc_before,
      "rbc_sequential_scans must advance"
    );
  }

  /// W12-A2 end-to-end oracle parity + non-vacuity + `ClientGone` cancellation drop test.
  /// Do: stream both `stream2` (`stream=1`, `comp=none`) and `getbundle` (`cg=1`, `comp=none`)
  /// over a 64-changeset fixture through (a) legacy `Vec<Vec<u8>>` non-prefetching `HgStores` and
  /// (b) flat-chunk 1-deep double-buffered `HgStores`, then drop an in-flight `HgExchange` right
  /// after prefetch begins (`ClientGone`) and run a fresh clone to completion.
  /// Expect: byte-for-byte identical wire payloads across both `stream2` and `getbundle`,
  /// non-vacuity counters `flat_chunk_batches > 0`, `prefetch_overlaps > 0`,
  /// `uncompressed_direct_writes > 0`, `rbc_sequential_scans > 0`, and clean `ClientGone` drop
  /// recovery with identical post-drop output.
  #[test]
  fn places_bytes_flat_and_double_buffer_byte_identical() {
    let fixture = Fixture::build(64);
    let head_hex = encode_hex_node(&fixture.tip);
    let stream2_req = format!(
      "GET /w12-a2?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=none,zstd\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={head_hex}&stream=1\r\n\r\n"
    );
    let cg_req = format!(
      "GET /w12-a2?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=none,zstd\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );

    let baseline_stream2 = drive_exchange(&fixture, stream2_req.as_bytes(), false);
    let baseline_cg = drive_exchange(&fixture, cg_req.as_bytes(), false);
    assert!(baseline_stream2.len() > 8192);
    assert!(baseline_cg.len() > 2048);

    let before = (
      slates_hg::render::flat_chunk_batches(),
      prefetch_overlaps(),
      slates_hg::serve::http::uncompressed_direct_writes(),
      slates_hg::render::rbc_sequential_scans(),
    );
    let flat_stream2 = drive_exchange(&fixture, stream2_req.as_bytes(), true);
    let flat_cg = drive_exchange(&fixture, cg_req.as_bytes(), true);

    assert_eq!(flat_stream2, baseline_stream2);
    assert_eq!(flat_cg, baseline_cg);
    assert_w12_counters_advanced(before);
    assert_client_gone_prefetch_drop(&fixture, stream2_req.as_bytes(), &baseline_stream2);
  }

  /// Wave-13 Card 7 R2 P3-1 (`BulkDirectGuard` RAII accounting): do record two emitted chunks and
  /// reject the second chunk before dropping `BulkDirectGuard`, then drop a second guard after one
  /// accepted chunk. Expect: rejected chunk bytes are excluded from `hg_bulk_direct_stream_bytes`
  /// while accepted chunk bytes flush cleanly once on `Drop` even on early cancellation.
  #[test]
  fn w13_7_r2_p3_1_bulk_direct_guard_flushes_on_drop_and_excludes_rejected_chunks() {
    use super::{BulkDirectGuard, hg_cache};
    let repo_id = slates_db::catalog::RepositoryId { bytes: [0x73; 16] };
    let key = hg_cache::BulkKey {
      namespace: 0x7300_u64,
      repo_id,
      epoch: hg_cache::current_epoch(repo_id),
      kind: hg_cache::BulkKind::StreamOut,
      variant: Vec::new(),
    };
    let mut rec =
      hg_cache::begin_bulk_recorder(key.clone(), 1, slates_hg::http::MEDIA_TYPE_V1, 64 * 1024)
        .expect("begin bulk recorder");
    assert!(rec.extend(b"0123456789abcdef"));
    assert!(rec.finish());
    let lease = hg_cache::lease_bulk(&key, 1).expect("lease bulk");

    let before = hg_cache::hg_bulk_direct_stream_bytes();
    {
      let mut guard = BulkDirectGuard::new(lease);
      guard.note_emitted(10);
      guard.note_emitted(6);
      // Caller rejects the second chunk (6 bytes): only the first 10 bytes flush on drop.
      guard.discard_pending();
      assert_eq!(
        hg_cache::hg_bulk_direct_stream_bytes(),
        before,
        "BulkDirectGuard must flush once on drop, not per chunk"
      );
    }
    let after_first = hg_cache::hg_bulk_direct_stream_bytes();
    assert_eq!(after_first.saturating_sub(before), 10);

    let lease2 = hg_cache::lease_bulk(&key, 1).expect("lease bulk 2");
    {
      let mut guard = BulkDirectGuard::new(lease2);
      guard.note_emitted(16);
    }
    let after_second = hg_cache::hg_bulk_direct_stream_bytes();
    assert_eq!(after_second.saturating_sub(after_first), 16);

    hg_cache::invalidate_repo(repo_id);
  }

  /// Runs a shard-local (`!Send` allowed) async future created by `make_body` on a 1-shard
  /// `slates_rt::Runtime` with a `workers`-helper `BulkPool` installed on that shard, cleaning up
  /// TLS and joining all workers before returning.
  fn run_on_bulk_pool<R, F>(workers: usize, make_body: impl FnOnce() -> F + Send + 'static) -> R
  where
    R: Send + 'static,
    F: core::future::Future<Output = R> + 'static,
  {
    use slates_machine::derived;
    use slates_rt::{Runtime, RuntimeConfig};
    use std::sync::mpsc;

    let pool = crate::bulk_pool::BulkPool::start_with(
      derived!(workers, "test workers", []),
      derived!(16usize, "test waiters", []),
    );
    let config = RuntimeConfig {
      shards: 1,
      tasks_per_shard: 64,
      timers_per_shard: 64,
      ring_entries: 64,
      step_budget_ns: 200_000,
      timer_tick_ns: 1_000_000,
      batch: 32,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    };
    let runtime = Runtime::start(&config).expect("test runtime starts");
    let shard = runtime.shard_ids()[0];
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let end = pool.end();
    runtime
      .spawn_on(shard, async move {
        crate::bulk_pool::install(end);
        let _ = ready_tx.send(());
      })
      .expect("install pool");
    ready_rx.recv().expect("pool installed");

    let (done_tx, done_rx) = mpsc::sync_channel::<R>(1);
    runtime
      .spawn_on(shard, async move {
        let fut = make_body();
        let _ = slates_rt::futures::spawn_detached(async move {
          let out = fut.await;
          let _ = done_tx.send(out);
        });
      })
      .expect("spawn body");
    let result = done_rx.recv().expect("body finished");

    let (clear_tx, clear_rx) = mpsc::sync_channel::<()>(1);
    runtime
      .spawn_on(shard, async move {
        crate::bulk_pool::install(None);
        let _ = clear_tx.send(());
      })
      .expect("clear pool");
    clear_rx.recv().expect("pool cleared");
    runtime.shutdown().expect("runtime shutdown");
    let mut pool = pool;
    pool.stop();
    result
  }

  async fn drive_exchange_async(fixture: &Fixture, raw_req: &[u8], turn_room: u64) -> Vec<u8> {
    let head = parse_head(raw_req);
    let stores = MockHgStores {
      fixture,
      flat_and_prefetch: true,
      turn_room,
    };
    let mut exchange =
      HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
    let mut out = Vec::new();
    exchange.body_end(ClientGone::never()).await.unwrap();
    let _ = exchange.reply_fields().await.unwrap();
    while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {}
    out
  }

  /// W13-6 Card 6 compression-learner test.
  /// Do: drive a fresh boot-calibrated `CompressionLearner` across fast loopback (`~0.1 ns/B`),
  /// medium LAN (`~5 ns/B` with 13 `BulkPool` helpers vs 0 helpers), and slow WAN (`~95 ns/B`).
  /// Expect: fast loopback picks `Engine::Uncompressed` immediately without sacrificing a stream
  /// to a single-core zstd probe (`HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED > 0`), medium LAN picks
  /// parallel `Engine::Zlib` level 1 when `workers == 13`, and slow WAN picks `Engine::Zstd` level 1.
  #[test]
  fn compression_learner_avoids_single_core_zstd_probe_and_selects_by_link_speed() {
    let before = hg_bundle_parallel::single_core_probe_avoided();
    let mut fast = CompressionLearner::default();
    fast.learn_link((200_000, 2 << 20)); // ~0.095 ns/B (~10 GB/s loopback)
    let chosen_fast = fast.choose_for_workers(
      Media::V2,
      &[Engine::Zstd, Engine::Zlib, Engine::Uncompressed],
      13,
    );
    assert_eq!(
      chosen_fast,
      Compression {
        engine: Engine::Uncompressed,
        level: 0,
      }
    );
    assert!(
      hg_bundle_parallel::single_core_probe_avoided() > before,
      "non-vacuity: fast loopback must record avoided single-core zstd probe"
    );

    // Medium link with deterministic realistic release-like codec rates: 13-core parallel zlib
    // (~0.2 ns/B + 0.32 * 5 = 1.8 ns/B) beats single-core zstd (~2.5 + 0.30 * 5 = 4.0 ns/B) and
    // uncompressed (5.0 ns/B).
    let mut medium = CompressionLearner::default();
    medium.learn_link((10_000_000, 2 << 20)); // ~4.77 ns/B (~210 MB/s)
    medium.engines[engine_slot(Engine::Zstd)] = EngineStats {
      encode_ns: 2_500_000,
      in_bytes: 1_000_000,
      out_bytes: 300_000,
    };
    medium.engines[engine_slot(Engine::Zlib)] = EngineStats {
      encode_ns: 2_000_000,
      in_bytes: 1_000_000,
      out_bytes: 320_000,
    };
    medium.live_measured = [false; ENGINE_SLOTS];
    let chosen_medium = medium.choose_for_workers(
      Media::V2,
      &[Engine::Zstd, Engine::Zlib, Engine::Uncompressed],
      13,
    );
    assert_eq!(
      chosen_medium,
      Compression {
        engine: Engine::Zlib,
        level: 1,
      }
    );
    // R8 single-core fallback (workers == 0) still runs the exact same formula cleanly.
    let chosen_inline = medium.choose_for_workers(
      Media::V2,
      &[Engine::Zstd, Engine::Zlib, Engine::Uncompressed],
      0,
    );
    assert_eq!(chosen_inline.level, 1);

    let mut slow = CompressionLearner::default();
    slow.learn_link((200_000_000, 2 << 20)); // ~95 ns/B (~10 MB/s WAN)
    assert_eq!(
      slow.choose_for_workers(Media::V2, &[Engine::Zstd, Engine::Uncompressed], 13),
      Compression {
        engine: Engine::Zstd,
        level: 1,
      }
    );
  }

  /// W13-6 + W12-A2b parallel `BulkPool` getbundle decode AND parallel single-stream RFC 1950 zlib
  /// parity oracle + non-vacuity test.
  /// Do: build a 240-changeset repository (> 64 KiB compressed revlog chunks and > 300 KiB plain
  /// bundle2 payload) and stream `getbundle` (`cg=1`) serially (`workers = 0`, `comp=none`), then
  /// on a live 4-worker `BulkPool` with BOTH `comp=none` and paced `comp=zlib`.
  /// Expect: `comp=none` parallel output equals serial byte for byte with
  /// `HG_GETBUNDLE_PARALLEL_CHUNKS > 0`; `comp=zlib` parallel output starts with `\x04zlib`,
  /// inflates cleanly via `slates_hg::compression::inflate(Engine::Zlib, ...)` to match the exact
  /// uncompressed bundle2 payload byte for byte, and advances `HG_PARALLEL_ZLIB_FRAMES > 0`.
  #[test]
  fn parallel_getbundle_decode_and_zlib_parity_oracle() {
    let fixture = Fixture::build(240);
    let head_hex = encode_hex_node(&fixture.tip);
    let none_req = format!(
      "GET /w13-par?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=none,zstd\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let zlib_req = format!(
      "GET /w13-par?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );

    let serial_none = poll_now(drive_exchange_async(&fixture, none_req.as_bytes(), 8 << 20));
    assert!(
      serial_none.starts_with(b"\x04none"),
      "expected 0.2 uncompressed wire head"
    );
    assert!(
      serial_none.len() > 262_144,
      "fixture must exceed 256 KiB plain to exercise multi-slice parallel zlib: {}",
      serial_none.len()
    );

    let (par_none, par_zlib, decoded_delta, zlib_frames_delta) = run_on_bulk_pool(4, move || {
      async move {
        let par_fixture = Fixture::build(240);
        let d_before = hg_bundle_parallel::parallel_decoded_chunks();
        let par_none = drive_exchange_async(&par_fixture, none_req.as_bytes(), 8 << 20).await;
        let d_after = hg_bundle_parallel::parallel_decoded_chunks();

        // Seed link pacing on this shard so `comp=zlib` selects level 1 (`ParallelZlibStream`).
        HG_COMPRESSION.with(|cell| {
          let mut learner = cell.borrow_mut();
          learner.learn_link((200_000_000, 2 << 20));
          learner.learn_engine(Engine::Zlib, 1_000_000, 1_000_000, 320_000);
        });
        let z_before = hg_bundle_parallel::parallel_zlib_frames();
        let par_zlib = drive_exchange_async(&par_fixture, zlib_req.as_bytes(), 8 << 20).await;
        let z_after = hg_bundle_parallel::parallel_zlib_frames();
        HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());

        (
          par_none,
          par_zlib,
          d_after.saturating_sub(d_before),
          z_after.saturating_sub(z_before),
        )
      }
    });

    assert_eq!(par_none, serial_none, "parallel decode byte parity");
    assert!(
      decoded_delta > 0,
      "non-vacuity: HG_GETBUNDLE_PARALLEL_CHUNKS must advance"
    );
    assert!(
      par_zlib.starts_with(b"\x04zlib"),
      "expected 0.2 zlib wire head"
    );
    assert!(
      zlib_frames_delta > 0,
      "non-vacuity: HG_PARALLEL_ZLIB_FRAMES must advance"
    );
    let mut inflated = Vec::new();
    let mut room = Admission::new(u64::try_from(serial_none.len()).unwrap() * 2);
    slates_hg::compression::inflate(Engine::Zlib, &par_zlib[5..], &mut room, &mut inflated)
      .expect("parallel single-stream RFC 1950 zlib must inflate cleanly");
    assert_eq!(
      inflated,
      &serial_none[5..],
      "parallel RFC 1950 zlib payload parity"
    );
  }

  /// Helper: feeds one `Want` into `producing` during hostile decode batch setup.
  fn feed_seed_want(
    seed_fixture: &Fixture,
    producing: &mut slates_hg::serve::session::Producing,
    want: Want,
    step: StepCopy,
  ) -> Option<slates_hg::serve::getbundle::PendingDecodeBatch> {
    use slates_hg::render::StoreWants;
    use slates_hg::serve::getbundle::DecodeBudget;
    match want {
      Want::Rows { logs } => {
        let found = logs
          .iter()
          .map(|(log, nodes)| {
            nodes
              .iter()
              .map(|node| seed_fixture.rows.get(&(log.clone(), *node)).copied())
              .collect()
          })
          .collect();
        producing.give_rows(found);
        None
      }
      Want::Chunks { places } => {
        producing.give_chunks_flat(seed_fixture.fetch_flat(&places));
        producing.take_decode_batch(
          DecodeBudget {
            per_chunk_max_bytes: 64 * 1024,
            batch_total_max_bytes: 1_048_576,
          },
          step,
        )
      }
      Want::Texts { .. } => panic!("unexpected Want::Texts"),
    }
  }

  fn seed_pending_decode_batch() -> (slates_hg::serve::getbundle::PendingDecodeBatch, StepCopy) {
    use slates_hg::render::StoreWants;
    use slates_hg::serve::getbundle::{Answering, Asked};
    use slates_hg::serve::session::Producing;

    let seed_fixture = Fixture::build(4);
    let mut seed_room = Admission::new(4 << 20);
    let head_hex = encode_hex_node(&seed_fixture.tip).into_bytes();
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Achangegroup%3D02%0A",
      cg: Some(b"1"),
      heads: &head_hex,
      ..Default::default()
    };
    let read = IndexedState {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let step = StepCopy::unlearned(u64::MAX, 1);
    let view = Indexed::new(
      &seed_fixture.index,
      &seed_fixture.content,
      read,
      (step, &mut seed_room),
    )
    .expect("view");
    let answering = Answering::begin(&view, &asked, &mut seed_room).expect("answering");
    let mut producing = Producing::Bundle(Box::new(answering));
    let mut scratch_out = Vec::new();
    for _ in 0..32 {
      if let Some(want) = StoreWants::wants(&producing).cloned()
        && let Some(batch) = feed_seed_want(&seed_fixture, &mut producing, want, step)
      {
        return (batch, step);
      }
      if !producing
        .step(&view, &mut seed_room, &mut scratch_out)
        .expect("step")
      {
        break;
      }
    }
    panic!("seed PendingDecodeBatch");
  }

  fn build_hostile_decode_vectors() -> (
    Vec<u8>,
    Vec<u8>,
    Vec<slates_hg::serve::getbundle::DecodeChunkSpec>,
  ) {
    use slates_hg::revlog_chunk::chunk;
    use slates_hg::serve::getbundle::DecodeChunkSpec;

    // Build > 64 KiB of valid stored zstd revlog chunks so `choose_decode_slices` splits across
    // multiple `BulkPool` helpers.
    let mut rng_plain = Vec::with_capacity(4096);
    for idx in 0..4096_usize {
      rng_plain.push(u8::try_from((idx.wrapping_mul(37) ^ (idx >> 3)) & 0xFF).unwrap());
    }
    let mut valid_stored = Vec::new();
    chunk(&rng_plain, Pass::Send, &mut valid_stored).expect("encode valid chunk");

    // Real zstd zip-bomb: 512 KiB of zeros compressed to ~100 bytes.
    let bomb_plain = vec![0u8; 512 * 1024];
    let mut bomb_stored = Vec::new();
    chunk(&bomb_plain, Pass::Send, &mut bomb_stored).expect("encode zip bomb");
    assert!(bomb_stored.len() < 4096, "zip bomb must be tiny stored");

    // Forged-FCS RFC 8878 zip-bomb: copy the real 512 KiB zstd bomb and overwrite its Frame
    // Content Size header bytes so the frame falsely claims a tiny 16-byte output while still
    // expanding past `most` (64 KiB).
    let mut forged_fcs = bomb_stored.clone();
    if let Some(fcs_pos) = forged_fcs
      .windows(4)
      .position(|w| w == u32::try_from(bomb_plain.len()).unwrap().to_le_bytes())
    {
      forged_fcs[fcs_pos..fcs_pos + 4].copy_from_slice(&16_u32.to_le_bytes());
    } else {
      // Fallback: forge huge window descriptor (`2^31`) per `compression.rs` hostile vector.
      forged_fcs = vec![
        0x28,
        0xB5,
        0x2F,
        0xFD,
        0x00,
        21_u8 << 3,
        0x09,
        0x00,
        0x00,
        0x61,
      ];
    }

    // Corrupt zstd frame (valid zstd revlog magic followed by garbage).
    let corrupt_stored = b"\x28\xb5\x2f\xfd\xff\xff\xff\xff\x00\x01\x02\x03".to_vec();

    let mut data = Vec::new();
    let mut specs = Vec::new();
    for idx in 0..48_usize {
      let start = u32::try_from(data.len()).unwrap();
      let payload = match idx {
        10 => &corrupt_stored,
        20 => &bomb_stored,
        30 => &forged_fcs,
        _ => &valid_stored,
      };
      data.extend_from_slice(payload);
      let end = u32::try_from(data.len()).unwrap();
      specs.push(DecodeChunkSpec {
        start,
        end,
        is_chunk: true,
        most: 64 * 1024,
      });
    }
    (rng_plain, data, specs)
  }

  fn assert_hostile_decode_chunk_zero_ready(
    decoded: &slates_hg::serve::getbundle::DecodedChunkBatch,
    serial: &slates_hg::serve::getbundle::DecodedChunkBatch,
    rng_plain: &[u8],
  ) {
    use slates_hg::serve::getbundle::DecodedOutcome;

    match (decoded.outcome(0), serial.outcome(0)) {
      (Some(DecodedOutcome::Ready(range)), Some(DecodedOutcome::Ready(srange))) => {
        let got = decoded.plain_slice(0, range.clone()).expect("chunk 0");
        let sgot = serial.plain_slice(0, srange.clone()).expect("serial 0");
        assert_eq!(got, rng_plain);
        assert_eq!(got, sgot);
      }
      other => panic!("expected valid chunk 0 Ready in both paths, got {other:?}"),
    }
  }

  fn assert_hostile_decode_outcomes(
    decoded: &slates_hg::serve::getbundle::DecodedChunkBatch,
    serial: &slates_hg::serve::getbundle::DecodedChunkBatch,
    rng_plain: &[u8],
    max_total: u64,
  ) {
    use slates_hg::revlog_chunk::DecodeRefused;
    use slates_hg::serve::getbundle::DecodedOutcome;

    assert_eq!(decoded.results_len(), serial.results_len());
    assert!(u64::try_from(decoded.plain_bytes_len()).unwrap() <= max_total);
    assert!(matches!(
      (decoded.outcome(10), serial.outcome(10)),
      (
        Some(DecodedOutcome::Refused(DecodeRefused::Corrupt)),
        Some(DecodedOutcome::Refused(DecodeRefused::Corrupt))
      )
    ));
    assert!(matches!(
      (decoded.outcome(20), serial.outcome(20)),
      (
        Some(DecodedOutcome::Refused(DecodeRefused::PastAdmission(_))),
        Some(DecodedOutcome::Refused(DecodeRefused::PastAdmission(_)))
      )
    ));
    let refused_30 = |o: Option<&DecodedOutcome>| {
      matches!(
        o,
        Some(DecodedOutcome::Refused(
          DecodeRefused::Corrupt | DecodeRefused::PastAdmission(_)
        ))
      )
    };
    assert!(refused_30(decoded.outcome(30)) && refused_30(serial.outcome(30)));
    assert_hostile_decode_chunk_zero_ready(decoded, serial, rng_plain);
  }

  /// W13-6 hostile-input test on parallel revlog chunk decoding (R4).
  /// Do: build a multi-chunk `PendingDecodeBatch` (> 64 KiB across valid zstd chunks) containing
  /// (a) a corrupt zstd payload, (b) a real high-expansion 512 KiB zstd zip-bomb, and (c) a
  /// forged-FCS zstd frame header declaring an impossible Frame Content Size > `most`, then
  /// run `decode_batch_with_workers` on a live 4-worker `BulkPool` AND inline (`workers = 0`).
  /// Expect: corrupt chunk returns `DecodeRefused::Corrupt`, both zip-bomb and forged-FCS return
  /// `DecodeRefused::PastAdmission` or `Corrupt`, total decoded output never exceeds
  /// `max_total_bytes`, valid chunks decode identically with zero panic, and serial (`workers = 0`)
  /// matches parallel (`workers = 4`) outcome-for-outcome.
  #[test]
  fn hostile_corrupt_and_forged_fcs_zip_bomb_refused_in_parallel_decode() {
    let (mut batch, step) = seed_pending_decode_batch();
    let (rng_plain, data, specs) = build_hostile_decode_vectors();
    let max_total = 1_048_576_u64;
    let mut serial_batch = seed_pending_decode_batch().0;
    serial_batch.data = data.clone();
    serial_batch.specs = specs.clone();
    serial_batch.max_total_bytes = max_total;
    serial_batch.step_copy = step;
    let serial = poll_now(hg_bundle_parallel::decode_batch_with_workers(
      serial_batch,
      0,
    ));

    batch.data = data;
    batch.specs = specs;
    batch.max_total_bytes = max_total;
    batch.step_copy = step;

    let decoded = run_on_bulk_pool(4, move || async move {
      hg_bundle_parallel::decode_batch_with_workers(batch, 4).await
    });
    assert_hostile_decode_outcomes(&decoded, &serial, &rng_plain, max_total);
  }

  /// Helper: builds a live 2-shard `StoredDaemon` with one Mercurial repository on partition 1.
  fn start_r1_test_daemon() -> (crate::test_store::StoredDaemon, String, RepositoryId) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const SHARDS: u16 = 2;
    const REPO_PARTITION: usize = 1;
    let profile = crate::daemon::test_profile();
    let instance = format!(
      "hg-r1fix-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let config = crate::DaemonConfig::derive(&profile, &instance, Some(SHARDS));
    let daemon = crate::test_store::StoredDaemon::start(
      "hg-r1fix",
      &profile,
      config,
      crate::daemon::SegmentSource::Create { name: instance },
    )
    .expect("test daemon starts");
    daemon.bootstrap(true).expect("test daemon bootstraps");
    let owner = Principal::Uid {
      host: HostId(0),
      uid: 1,
    };
    let name = (0u32..)
      .map(|serial| format!("hg-r1fix-repo-{serial}"))
      .find(|n| usize::from(crate::verbs::owner_of_name(n, usize::from(SHARDS))) == REPO_PARTITION)
      .expect("repo name on partition 1");
    crate::test_store::create_on(
      &daemon,
      REPO_PARTITION,
      &owner,
      (
        &name,
        slates_ipc::protocol::VcsTool::Mercurial,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "branch:default:0",
      ),
    );
    let name_owned = name.clone();
    let repo_id = crate::daemon::observe_at(&daemon, REPO_PARTITION, move |state| {
      state
        .db
        .partition()
        .repositories()
        .repository_named(&name_owned)
        .expect("repo exists on partition 1")
        .id
    });
    (daemon, name, repo_id)
  }

  /// Helper: builds a `Fixture` where each file revision has `file_plain_bytes` highly compressible
  /// bytes (so stored revlog chunks are tiny while expanded plain chunks are large).
  fn build_compressible_fixture(revs: u32, file_plain_bytes: usize) -> Fixture {
    let window = file_plain_bytes
      .saturating_add(1)
      .next_power_of_two()
      .max(1 << 20);
    let capacity = (1_u64 << 26).max(super::to_u64(window).saturating_mul(8));
    let mut content = ContentStore::new(capacity, window).unwrap();
    let mut index = HgIndex::new();
    let mut rows = BTreeMap::new();
    let mut chunks = BTreeMap::new();
    let mut cl_lens = Vec::new();
    let mut mf_lens = Vec::new();
    let mut file_lens: BTreeMap<Vec<u8>, Vec<u32>> = BTreeMap::new();
    let mut prev_cl = NULL_NODE;
    let mut prev_mf = NULL_NODE;
    let mut file_prev: BTreeMap<Vec<u8>, Node> = BTreeMap::new();
    let mut payload_counter = 1u64;

    let mut store_rev = |log_name: &[u8], node: Node, plain: &[u8]| -> StoredRevision {
      let mut stored_chunk = Vec::new();
      let len = revlog_chunk::chunk(plain, Pass::Send, &mut stored_chunk).unwrap();
      let mut payload = [0u8; 32];
      payload[..8].copy_from_slice(&payload_counter.to_le_bytes());
      payload_counter = payload_counter.saturating_add(1);
      let place = StoredPlace {
        payload,
        offset: 0,
        len,
        chunk: true,
      };
      let rev = StoredRevision {
        text: *blake3::hash(plain).as_bytes(),
        base: None,
        place,
      };
      rows.insert((log_name.to_vec(), node), rev);
      chunks.insert((payload, 0), stored_chunk);
      rev
    };

    for rev in 0..revs {
      let cnode = node_for(1, rev);
      let mnode = node_for(2, rev);
      let fpath = format!("dir/file-{}.txt", rev % 4).into_bytes();
      let fnode = node_for(3, rev);
      let fp1 = file_prev.get(&fpath).copied().unwrap_or(NULL_NODE);
      // Compressible 200 KiB payload with unique tail so each rev is distinct while compressing small.
      let mut fbody = vec![b'A'; file_plain_bytes];
      let tag = format!("rev-{rev:06}").into_bytes();
      if let Some(tail) = fbody.get_mut(..tag.len()) {
        tail.copy_from_slice(&tag);
      }
      // Also sprinkle ~320 bytes of deterministic high-entropy bytes so stored chunk batch > 64 KiB.
      let mut seed = u64::from(rev)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(1);
      for slot in fbody.iter_mut().skip(64).take(400) {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        *slot = u8::try_from((seed >> 33) & 0xff).unwrap_or(0);
      }
      let f_stored = store_rev(&fpath, fnode, &fbody);
      file_prev.insert(fpath.clone(), fnode);

      let mut mbody = Vec::new();
      for (path, node) in &file_prev {
        mbody.extend_from_slice(path);
        mbody.push(0);
        mbody.extend_from_slice(encode_hex_node(node).as_bytes());
        mbody.push(b'\n');
      }
      let m_stored = store_rev(b"\0manifest", mnode, &mbody);

      let cbody = format!(
        "{}\nauthor <a@example.com>\n0 0\n{}\n\ncommit {rev}\n",
        encode_hex_node(&mnode),
        String::from_utf8_lossy(&fpath)
      )
      .into_bytes();
      let c_stored = store_rev(b"\0changelog", cnode, &cbody);
      let c_cid = content.put(&cbody).unwrap();
      let _ = index
        .append_changesets(
          &mut content,
          &[NewChangeset {
            node: cnode,
            p1: prev_cl,
            p2: NULL_NODE,
            flags: 0,
            len: cbody.len() as u64,
            text: c_cid,
            manifest: mnode,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      prev_cl = cnode;
      cl_lens.push(u32::try_from(c_stored.place.len).unwrap());

      let m_cid = content.put(&mbody).unwrap();
      let _ = index
        .append_revisions(
          &mut content,
          Log::Manifest,
          &[NewRevision {
            node: mnode,
            p1: prev_mf,
            p2: NULL_NODE,
            link: cnode,
            flags: 0,
            len: mbody.len() as u64,
            bytes: m_cid,
            block: None,
          }],
        )
        .unwrap();
      prev_mf = mnode;
      mf_lens.push(u32::try_from(m_stored.place.len).unwrap());

      let f_cid = content.put(&fbody).unwrap();
      let _ = index
        .append_revisions(
          &mut content,
          Log::File(&fpath),
          &[NewRevision {
            node: fnode,
            p1: fp1,
            p2: NULL_NODE,
            link: cnode,
            flags: 0,
            len: fbody.len() as u64,
            bytes: f_cid,
            block: None,
          }],
        )
        .unwrap();
      file_lens
        .entry(fpath)
        .or_default()
        .push(u32::try_from(f_stored.place.len).unwrap());
    }

    for (path, lens) in &file_lens {
      index
        .keep_sized(
          &mut content,
          Log::File(path),
          ToSize {
            from: 0,
            lengths: lens,
            streamable: true,
          },
        )
        .unwrap();
    }
    index
      .keep_sized(
        &mut content,
        Log::Manifest,
        ToSize {
          from: 0,
          lengths: &mf_lens,
          streamable: true,
        },
      )
      .unwrap();
    index
      .keep_sized(
        &mut content,
        Log::Changelog,
        ToSize {
          from: 0,
          lengths: &cl_lens,
          streamable: true,
        },
      )
      .unwrap();
    Fixture {
      index,
      content,
      rows,
      chunks,
      tip: prev_cl,
    }
  }

  /// R1 Blocker #1 regression test (budget accounting + tight `turn_room` clamp).
  /// Do: (a) check `parallel_zlib_turn_target` under tight `turn_room` (64 KiB and 16 KiB);
  /// (b) on a live shard whose `ShardBudget` is drained down to 1 KiB, invoke `ParallelZlibStream`
  /// flush on a 512 KiB buffer and `decode_batch_with_workers` on a >64 KiB batch.
  /// Expect: `parallel_zlib_turn_target(turn_room, workers) <= turn_room / 4`, `ParallelZlibStream`
  /// refuses cleanly (`503`) instead of allocating uncharged RAM, `decode_batch_with_workers`
  /// defers cleanly with stored data preserved, and `ShardBudget` returns to exact baseline.
  #[test]
  fn r1_b1_parallel_zlib_target_clamps_within_turn_room_and_charges_shard_budget() {
    assert!(
      hg_bundle_parallel::parallel_zlib_turn_target(64 * 1024, 13) <= 16 * 1024,
      "parallel_zlib_turn_target must clamp strictly within turn_room / 4, got {}",
      hg_bundle_parallel::parallel_zlib_turn_target(64 * 1024, 13)
    );
    assert!(
      hg_bundle_parallel::parallel_zlib_turn_target(16 * 1024, 4) <= 4 * 1024,
      "parallel_zlib_turn_target(16 KiB) must clamp strictly within turn_room / 4, got {}",
      hg_bundle_parallel::parallel_zlib_turn_target(16 * 1024, 4)
    );

    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let before_admittable = state.store.admittable();
      let drain = before_admittable.saturating_sub(1024);
      let held = state.store.grow(drain).expect("drain ShardBudget to 1 KiB");
      let _ = slates_rt::futures::spawn_detached(async move {
        let mut zstream = hg_bundle_parallel::ParallelZlibStream::new(1);
        zstream
          .plain_buf_mut()
          .extend_from_slice(&vec![b'Z'; 512 * 1024]);
        let mut out = Vec::new();
        let zlib_refused = zstream.flush_plain(true, &mut out).await.is_err();

        let (mut batch, _) = seed_pending_decode_batch();
        let mut data = Vec::new();
        let mut specs = Vec::new();
        let mut seed = 0x51A7_E501_ABCD_1234_u64;
        for _ in 0..32_usize {
          let mut plain = Vec::with_capacity(4096);
          for _ in 0..4096_usize {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            plain.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
          }
          let start = u32::try_from(data.len()).unwrap();
          revlog_chunk::chunk(&plain, Pass::Send, &mut data).expect("encode valid chunk");
          let end = u32::try_from(data.len()).unwrap();
          specs.push(slates_hg::serve::getbundle::DecodeChunkSpec {
            start,
            end,
            is_chunk: true,
            most: 64 * 1024,
          });
        }
        batch.data = data;
        batch.specs = specs;
        batch.max_total_bytes = 1_048_576;
        batch.step_copy = StepCopy::unlearned(2048, 64);
        let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
        let decode_deferred = decoded.results_len() > 0
          && (0..decoded.results_len()).all(|idx| {
            matches!(
              decoded.outcome(idx),
              Some(slates_hg::serve::getbundle::DecodedOutcome::Deferred)
            )
          });

        let after_admittable = crate::state::with_state(|s| {
          s.store.budget.release(held);
          s.store.admittable()
        })
        .expect("shard state present");
        let _ = tx.send((
          zlib_refused,
          decode_deferred,
          before_admittable,
          after_admittable,
        ));
      });
    });
    let (zlib_refused, decode_deferred, before_admittable, after_admittable) =
      rx.recv().expect("r1_b1 shard check finished");
    assert!(
      zlib_refused,
      "ParallelZlibStream must refuse when ShardBudget cannot admit staging + output"
    );
    assert!(
      decode_deferred,
      "decode_batch_with_workers must defer cleanly when ShardBudget cannot admit parallel work"
    );
    assert_eq!(
      after_admittable, before_admittable,
      "ShardBudget must return to exact baseline after drop"
    );
  }

  /// R1 Blocker #2 regression test (re-entrant `ShardState` `RefCell` borrow drops telemetry).
  /// Do: on a real `StoredDaemon` shard 1 using `ServedViews`, seed fast-link pacing on shard 1,
  /// drive `HgExchange::body_end` for a `comp=zstd,zlib,none` `getbundle` request, and read
  /// `state.counter(HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED)`.
  /// Expect: the shard-level `ShardState` counter advances (`after > before`), proving telemetry
  /// is flushed outside `ServedViews::lend`'s `RefCell<ShardState>` borrow.
  #[test]
  fn r1_b2_served_views_records_single_core_probe_avoided_on_shard() {
    let (daemon, name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let record = state
        .db
        .partition()
        .repositories()
        .repository_named(&name)
        .expect("repo record")
        .clone();
      let before = state
        .refusals
        .get(hg_bundle_parallel::HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED)
        .copied()
        .unwrap_or(0);
      let _ = slates_rt::futures::spawn_detached(async move {
        HG_COMPRESSION.with(|cell| {
          let mut learner = cell.borrow_mut();
          *learner = CompressionLearner::default();
          learner.learn_link((200_000, 2 << 20));
        });
        let raw = format!(
          "GET /{name}?cmd=getbundle HTTP/1.1\r\n\
           Host: localhost\r\n\
           X-HgProto-1: 0.1 0.2 comp=zstd,zlib,none\r\n\
           X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1\r\n\r\n"
        );
        let head = parse_head(raw.as_bytes());
        let mut exchange = HgExchange::new(
          crate::vcs_store::hg_view::ServedViews,
          (record, 1, None, false),
          &head,
          1 << 20,
        )
        .expect("exchange created");
        exchange
          .body_end(ClientGone::never())
          .await
          .expect("body_end succeeds");
        let after = crate::state::with_state(|s| {
          s.refusals
            .get(hg_bundle_parallel::HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED)
            .copied()
            .unwrap_or(0)
        })
        .expect("shard state present");
        HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
        let _ = tx.send((before, after));
      });
    });
    let (before, after) = rx.recv().expect("r1_b2 finished");
    assert!(
      after > before,
      "shard ShardState counter HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED must advance (before={before}, after={after})"
    );
  }

  /// R1 Blocker #3(a) regression test (inverted `others_waiting()` synchronous zlib flush).
  /// Do: on a 4-worker `BulkPool` shard with a sibling ready task so `others_waiting()` is true
  /// and `quantum = 1 ns`, step `HgExchange::reply` ONCE on a paced `comp=zlib` exchange whose
  /// `target` is `512 KiB` while `< target` plain bytes were produced.
  /// Expect: the turn yields immediately WITHOUT inline synchronous zlib compression (`out.len() <= 5`,
  /// only the 5-byte `\x04zlib` wire head), and draining the remaining turns inflates byte-identically
  /// to the serial uncompressed baseline.
  #[test]
  fn r1_b3a_others_waiting_hit_limit_retains_plain_and_yields_without_inline_flush() {
    struct QuantumStores<'f> {
      inner: MockHgStores<'f>,
      quantum_ns: u64,
    }
    impl HgStores for QuantumStores<'_> {
      type Store<'s> = Indexed<'s>;
      type Hold = RepositoryId;
      fn holds(&self, id: RepositoryId) -> bool {
        self.inner.holds(id)
      }
      fn lend<R>(
        &mut self,
        id: RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        self.inner.lend(id, room, step)
      }
      async fn push(
        &mut self,
        id: RepositoryId,
        pushing: Pushing<'_>,
        room: &mut Admission,
      ) -> Option<slates_hg::push::Outcome> {
        self.inner.push(id, pushing, room).await
      }
      fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
        (id == REPO_ID).then_some((self.inner.turn_room, self.quantum_ns))
      }
      fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<RepositoryId> {
        self.inner.hold(id, room)
      }
      fn lend_held<R>(
        &mut self,
        hold: &RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        self.inner.lend_held(hold, room, step)
      }
      async fn answer_wants(
        &mut self,
        ctx: (&RepositoryId, RepositoryId, u64),
        wants: &mut dyn slates_hg::render::StoreWants,
      ) -> bool {
        self.inner.answer_wants(ctx, wants).await
      }
    }

    let fixture = Fixture::build(64);
    let head_hex = encode_hex_node(&fixture.tip);
    let none_req = format!(
      "GET /w13-b3a?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=none\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let zlib_req = format!(
      "GET /w13-b3a?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let serial_none = poll_now(drive_exchange_async(&fixture, none_req.as_bytes(), 8 << 20));

    let (first_turn_len, par_zlib) = run_on_bulk_pool(4, move || async move {
      let fixture = Fixture::build(64);
      HG_COMPRESSION.with(|cell| {
        let mut learner = cell.borrow_mut();
        learner.learn_link((200_000_000, 2 << 20));
        learner.learn_engine(Engine::Zlib, 1_000_000, 1_000_000, 320_000);
      });
      let head = parse_head(zlib_req.as_bytes());
      let stores = QuantumStores {
        inner: MockHgStores {
          fixture: &fixture,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        },
        quantum_ns: 1,
      };
      let mut exchange =
        HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
      exchange.body_end(ClientGone::never()).await.unwrap();
      let _ = exchange.reply_fields().await.unwrap();

      // Queue a sibling ready task so `slates_rt::futures::others_waiting()` is true during turn 1.
      let _ = slates_rt::futures::spawn_detached(async move {
        slates_rt::futures::yield_now().await;
      });
      let mut out = Vec::new();
      let more = exchange.reply(&mut out, ClientGone::never()).await.unwrap();
      let first_turn_len = out.len();
      assert!(
        more,
        "first quantum-limited turn must not finish the stream"
      );
      while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {}
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      (first_turn_len, out)
    });

    assert!(
      first_turn_len <= 5,
      "others_waiting() hit_limit below target must NOT flush inline (expected <= 5 wire-head bytes, got {first_turn_len})"
    );
    let mut inflated = Vec::new();
    let mut room = Admission::new(u64::try_from(serial_none.len()).unwrap() * 2);
    slates_hg::compression::inflate(Engine::Zlib, &par_zlib[5..], &mut room, &mut inflated)
      .expect("stream must inflate cleanly after deferred yield");
    assert_eq!(inflated, &serial_none[5..]);
  }

  /// R1 Blocker #3(b) regression test (single large chunk synchronous decode on Shard 0).
  /// Do: build a `PendingDecodeBatch` containing 1 live 96 KiB stored revlog chunk (`> step_copy.bytes`)
  /// and run `decode_batch_with_workers(batch, 4)` on a live 4-worker `BulkPool`.
  /// Expect: the single large chunk offloads to a `BulkPool` helper (`parallel_decoded_chunks()`
  /// advances by 1) and decodes byte-identically to the serial path.
  #[test]
  fn r1_b3b_single_large_chunk_offloads_to_bulk_pool() {
    let mut large_plain = Vec::with_capacity(128 * 1024);
    let mut seed = 0x1234_5678_9ABC_DEF1_u64;
    for _ in 0..(128 * 1024) {
      seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
      large_plain.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
    }
    let mut stored = Vec::new();
    revlog_chunk::chunk(&large_plain, Pass::Send, &mut stored).expect("encode large chunk");
    assert!(
      stored.len() > 64 * 1024,
      "random 128 KiB payload must exceed 64 KiB stored"
    );

    let (mut batch, _) = seed_pending_decode_batch();
    batch.data = stored;
    batch.specs = vec![slates_hg::serve::getbundle::DecodeChunkSpec {
      start: 0,
      end: u32::try_from(batch.data.len()).unwrap(),
      is_chunk: true,
      most: 256 * 1024,
    }];
    batch.max_total_bytes = 512 * 1024;
    batch.step_copy = StepCopy::unlearned(2048, 64);

    let (delta, decoded_bytes) = run_on_bulk_pool(4, move || async move {
      let before = hg_bundle_parallel::parallel_decoded_chunks();
      let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
      let after = hg_bundle_parallel::parallel_decoded_chunks();
      let got = match decoded.outcome(0) {
        Some(slates_hg::serve::getbundle::DecodedOutcome::Ready(range)) => {
          decoded.plain_slice(0, range.clone()).unwrap().to_vec()
        }
        other => panic!("expected Ready, got {other:?}"),
      };
      (after.saturating_sub(before), got)
    });

    assert_eq!(decoded_bytes, large_plain);
    assert_eq!(
      delta, 1,
      "single large chunk (> step_copy.bytes) must offload to BulkPool instead of stalling Shard 0"
    );
  }

  /// R1 Blocker #3(c) regression test (eager daemon-boot calibration).
  /// Do: start a fresh `StoredDaemon` before touching any Hg exchange or `CompressionLearner`.
  /// Expect: `boot_calibration_is_warm()` is already `true` after daemon startup.
  #[test]
  fn r1_b3c_daemon_start_warms_boot_calibration_before_first_hg_request() {
    let (_daemon, _name, _repo_id) = start_r1_test_daemon();
    assert!(
      super::boot_calibration_is_warm(),
      "Daemon::start_with_fleet must warm boot_calibration before first live Hg request"
    );
  }

  /// R1 Blocker #4 regression test (O(N^2) parallel decode thrashing under tight `turn_room`).
  /// Do: build a 240-changeset fixture with 200 KiB compressible file chunks and stream `getbundle`
  /// (`comp=none`) under tight `turn_room = 1 MiB` on a live 13-worker `BulkPool`, counting how
  /// many times `maybe_parallel_decode_batch` dispatches a batch to `BulkPool`.
  /// Expect: `BulkPool` batch dispatches stay O(1) per batch (`<= 48`, never O(240)) and output
  /// matches serial byte for byte.
  #[test]
  fn r1_b4_tight_turn_room_200k_chunks_stays_o1_bulk_dispatches() {
    let fixture = build_compressible_fixture(240, 200 * 1024);
    let head_hex = encode_hex_node(&fixture.tip);
    let req = format!(
      "GET /w13-b4?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=none\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let serial = poll_now(drive_exchange_async(&fixture, req.as_bytes(), 1 << 20));

    let (par_out, decode_dispatches) = run_on_bulk_pool(13, move || async move {
      let par_fixture = build_compressible_fixture(240, 200 * 1024);
      let head = parse_head(req.as_bytes());
      let stores = MockHgStores {
        fixture: &par_fixture,
        flat_and_prefetch: true,
        turn_room: 1 << 20,
      };
      let mut exchange =
        HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
      let dispatches_before = hg_bundle_parallel::parallel_decode_dispatches();
      let mut out = Vec::new();
      let mut reply_turns = 0u64;
      exchange.body_end(ClientGone::never()).await.unwrap();
      let _ = exchange.reply_fields().await.unwrap();
      while exchange.reply(&mut out, ClientGone::never()).await.unwrap() {
        reply_turns = reply_turns.saturating_add(1);
        assert!(
          reply_turns < 4096,
          "reply loop must not spin unboundedly under tight turn_room"
        );
      }
      let dispatches_after = hg_bundle_parallel::parallel_decode_dispatches();
      (out, dispatches_after.saturating_sub(dispatches_before))
    });

    assert_eq!(par_out, serial, "tight turn_room parallel decode parity");
    assert!(
      decode_dispatches <= 64,
      "tight turn_room (1 MiB, 13 workers, 240x200 KiB chunks) must NOT thrash O(N^2) BulkPool dispatches (saw {decode_dispatches} BulkPool decode dispatches)"
    );
  }

  /// R1 Blocker #5 regression test (helper-thread `KEPT_ZLIB_DECOMPRESS` TLS leak on `BulkPool`).
  /// Do: run `decode_batch_with_workers` over 48 zlib-compressed revlog chunks (> 64 KiB stored)
  /// on a live 4-worker `BulkPool`, then probe `kept_zlib_decompress_count()` on helper threads.
  /// Expect: every helper thread reports `0` retained `flate2::Decompress` instances in TLS.
  #[test]
  fn r1_b5_live_bulk_pool_zlib_decode_leaves_helper_tls_empty() {
    let mut data = Vec::new();
    let mut specs = Vec::new();
    for idx in 0..48_usize {
      let mut plain = Vec::with_capacity(3072);
      let mut seed = u64::try_from(idx)
        .unwrap()
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(7);
      for _ in 0..3072 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        plain.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
      }
      let mut zchunk = Vec::new();
      slates_hg::compression::compress(Engine::Zlib, 1, &plain, &mut zchunk)
        .expect("compress zlib chunk");
      assert_eq!(zchunk.first().copied(), Some(b'x'));
      let start = u32::try_from(data.len()).unwrap();
      data.extend_from_slice(&zchunk);
      let end = u32::try_from(data.len()).unwrap();
      specs.push(slates_hg::serve::getbundle::DecodeChunkSpec {
        start,
        end,
        is_chunk: true,
        most: 64 * 1024,
      });
    }
    assert!(data.len() > 64 * 1024);
    let (mut batch, step) = seed_pending_decode_batch();
    batch.data = data;
    batch.specs = specs;
    batch.max_total_bytes = 1_048_576;
    batch.step_copy = step;

    let max_tls_kept = run_on_bulk_pool(4, move || async move {
      let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
      assert_eq!(decoded.results_len(), 48);
      for idx in 0..48 {
        assert!(matches!(
          decoded.outcome(idx),
          Some(slates_hg::serve::getbundle::DecodedOutcome::Ready(_))
        ));
      }
      let probes: Vec<usize> = (0..64).collect();
      let counts = crate::bulk_pool::run_batch(probes, |_| {
        slates_hg::compression::kept_zlib_decompress_count()
      })
      .await;
      counts.into_iter().max().unwrap_or(0)
    });
    assert_eq!(
      max_tls_kept, 0,
      "BulkPool helper threads must never retain KEPT_ZLIB_DECOMPRESS TLS handles"
    );
  }

  /// R1 Blocker #6 regression test (`CompressionLearner` level-0, inline, and remote poisoning).
  /// Do: (a) run an unpaced `Media::V1` (`application/mercurial-0.1`, zlib level 0) exchange;
  /// (b) run a tiny (`< 128 KiB`) paced `comp=zlib` exchange through `ParallelZlibStream`;
  /// (c) poison a `secure=true` (remote) exchange with slow waited writes, then serve a `secure=false`
  /// (loopback) exchange; then heal a slowed loopback link with fast unblocked writes past 4 MiB.
  /// Expect: (a) level-0 stored zlib does NOT overwrite `Engine::Zlib` seed; (b) single-slice
  /// `< 256 KiB` inline flush does NOT overwrite `Engine::Zlib` parallel timing; (c) remote slow
  /// writes do NOT poison loopback (`comp=none` still wins), and fast unblocked writes past 4 MiB
  /// heal a slowed loopback link back to `Engine::Uncompressed`.
  #[test]
  fn r1_b6_compression_learner_resists_level0_inline_and_remote_poisoning() {
    // (a) Level-0 stored zlib must never poison Engine::Zlib ratio seed.
    HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
    let small_fixture = Fixture::build(16);
    let head_hex = encode_hex_node(&small_fixture.tip);
    let v1_req = format!(
      "GET /w13-b6?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let v1_out = poll_now(drive_exchange_async(
      &small_fixture,
      v1_req.as_bytes(),
      8 << 20,
    ));
    let mut v1_inflated = Vec::new();
    let mut v1_room = Admission::new(1 << 20);
    slates_hg::compression::inflate(Engine::Zlib, &v1_out, &mut v1_room, &mut v1_inflated)
      .expect("non-vacuity: Media::V1 unpaced reply must emit valid RFC 1950 zlib stream");
    assert!(
      v1_out.len() >= v1_inflated.len() && v1_inflated.len() > 1024,
      "non-vacuity: Media::V1 unpaced reply must be level-0 stored zlib (wire={} plain={})",
      v1_out.len(),
      v1_inflated.len()
    );
    let zlib_live_after_level0 =
      HG_COMPRESSION.with(|cell| cell.borrow().live_measured[engine_slot(Engine::Zlib)]);
    assert!(
      !zlib_live_after_level0,
      "level-0 stored zlib turn must NOT set live_measured[Engine::Zlib] or wipe level-1 seed"
    );

    // (b) < 256 KiB single-slice ParallelZlibStream flush must NOT overwrite parallel Zlib timing.
    let zlib_live_after_inline = run_on_bulk_pool(4, move || async move {
      let tiny_fixture = Fixture::build(8);
      let tiny_hex = encode_hex_node(&tiny_fixture.tip);
      let zlib_req = format!(
        "GET /w13-b6?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={tiny_hex}\r\n\r\n"
      );
      HG_COMPRESSION.with(|cell| {
        let mut learner = cell.borrow_mut();
        *learner = CompressionLearner::default();
        learner.learn_link((200_000_000, 2 << 20));
      });
      let out = drive_exchange_async(&tiny_fixture, zlib_req.as_bytes(), 8 << 20).await;
      assert!(out.starts_with(b"\x04zlib"));
      let live = HG_COMPRESSION.with(|cell| cell.borrow().live_measured[engine_slot(Engine::Zlib)]);
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      live
    });
    assert!(
      !zlib_live_after_inline,
      "single-slice (< 256 KiB) inline zlib flush must NOT set live_measured[Engine::Zlib]"
    );

    // (c) Slow remote (TLS) peer must NOT poison loopback, and unblocked fast writes > 4 MiB must
    // heal a slowed loopback link back to Engine::Uncompressed.
    use crate::vcs_http::Site;
    use crate::vcs_http::git::{Authenticator, Located, Proven, Repositories, Unproven};

    struct StaticAuth;
    impl Authenticator for StaticAuth {
      async fn prove(
        &self,
        _credential: &slates_http_edge::credential::Credential,
      ) -> Result<Proven, Unproven> {
        Ok(Proven {
          principal: Principal::Uid {
            host: HostId(0),
            uid: 1,
          },
          bearer_expires_ns: None,
        })
      }
    }
    struct StaticRepos;
    impl Repositories for StaticRepos {
      fn locate(&self, _name: &str) -> Located {
        Located::Here
      }
      fn find(&self, _name: &str) -> Option<RepositoryRecord> {
        Some(repo_record())
      }
    }
    #[derive(Clone)]
    struct CloneableMock<'f> {
      fixture: &'f Fixture,
    }
    impl HgStores for CloneableMock<'_> {
      type Store<'s> = Indexed<'s>;
      type Hold = RepositoryId;
      fn holds(&self, id: RepositoryId) -> bool {
        id == REPO_ID
      }
      fn lend<R>(
        &mut self,
        id: RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        let mut inner = MockHgStores {
          fixture: self.fixture,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        };
        inner.lend(id, room, step)
      }
      async fn push(
        &mut self,
        _id: RepositoryId,
        _pushing: Pushing<'_>,
        _room: &mut Admission,
      ) -> Option<slates_hg::push::Outcome> {
        None
      }
      fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
        (id == REPO_ID).then_some((8 << 20, 0))
      }
      fn hold(&mut self, id: RepositoryId, _room: &mut Admission) -> Option<RepositoryId> {
        (id == REPO_ID).then_some(id)
      }
      fn lend_held<R>(
        &mut self,
        hold: &RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        self.lend(*hold, room, step)
      }
      async fn answer_wants(
        &mut self,
        ctx: (&RepositoryId, RepositoryId, u64),
        wants: &mut dyn slates_hg::render::StoreWants,
      ) -> bool {
        let mut inner = MockHgStores {
          fixture: self.fixture,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        };
        inner.answer_wants(ctx, wants).await
      }
    }

    HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
    let mut site = super::HgSite::new(
      "slates",
      1 << 20,
      StaticAuth,
      StaticRepos,
      CloneableMock {
        fixture: &small_fixture,
      },
    );
    let v2_req = format!(
      "GET /w12-a2?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       Authorization: Bearer tok\r\n\
       X-HgProto-1: 0.1 0.2 comp=zstd,zlib,none\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let head = parse_head(v2_req.as_bytes());
    let crate::vcs_http::Answer::Serve {
      exchange: mut remote_ex,
      ..
    } = poll_now(site.decide(&head, true)).answer
    else {
      panic!("remote decide must serve");
    };
    remote_ex.sent(crate::vcs_store::upload::Sent {
      bytes: 2 << 20,
      ns: 200_000_000,
      waited: true,
    });

    let crate::vcs_http::Answer::Serve {
      exchange: mut loopback_ex,
      ..
    } = poll_now(site.decide(&head, false)).answer
    else {
      panic!("loopback decide must serve");
    };
    poll_now(loopback_ex.body_end(ClientGone::never())).unwrap();
    let mut loopback_out = Vec::new();
    let _ = poll_now(loopback_ex.reply(&mut loopback_out, ClientGone::never())).unwrap();
    assert!(
      loopback_out.starts_with(b"\x04none"),
      "slow remote (TLS) peer must NOT poison loopback into compressing (got {:?})",
      loopback_out.get(..5)
    );

    // Slow loopback once, then drive fast unblocked writes past 4 MiB SO_SNDBUF_CEILING to verify
    // unblocked fast-delivery healing restores Engine::Uncompressed.
    loopback_ex.sent(crate::vcs_store::upload::Sent {
      bytes: 2 << 20,
      ns: 200_000_000,
      waited: true,
    });
    let crate::vcs_http::Answer::Serve {
      exchange: mut fast_loopback,
      ..
    } = poll_now(site.decide(&head, false)).answer
    else {
      panic!("fast loopback decide must serve");
    };
    for _ in 0..160u32 {
      fast_loopback.sent(crate::vcs_store::upload::Sent {
        bytes: 1 << 20,
        ns: 100_000,
        waited: false,
      });
    }
    let crate::vcs_http::Answer::Serve {
      exchange: mut healed_loopback,
      ..
    } = poll_now(site.decide(&head, false)).answer
    else {
      panic!("healed loopback decide must serve");
    };
    poll_now(healed_loopback.body_end(ClientGone::never())).unwrap();
    let mut healed_out = Vec::new();
    let _ = poll_now(healed_loopback.reply(&mut healed_out, ClientGone::never())).unwrap();
    assert!(
      healed_out.starts_with(b"\x04none"),
      "fast unblocked loopback writes past SO_SNDBUF_CEILING must heal link back to Uncompressed (got {:?})",
      healed_out.get(..5)
    );
    HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
  }

  /// R1 Blocker #7 regression test (`ClientGone` disconnect & async `Poll::Pending` drop).
  /// Do: (a) on a live `StoredDaemon` shard with real `ShardBudget` and `BulkPool`, poll an
  /// `HgExchange::reply` future to `Poll::Pending` mid-`BulkPool` batch and drop it immediately;
  /// (b) over a live loopback `TcpStream` pair, close the client socket before/during a `BulkPool`
  /// reply carrying `ClientGone::watching(&server)`.
  /// Expect: (a) `ShardBudget` returns to exact pre-call baseline and a subsequent `reply` succeeds;
  /// (b) `reply` detects `ClientGone` and exits with `Err(Failed(_))` instead of finishing the batch.
  #[test]
  fn r1_b7_client_gone_and_async_drop_cancel_bulk_pool_and_restore_budget() {
    // (a) Mid-BulkPool Poll::Pending drop restores ShardBudget and leaves BulkPool healthy.
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, u64, u64, bool)>(1);
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let before_admittable = state.store.admittable();
      let _ = slates_rt::futures::spawn_detached(async move {
        let fixture = build_compressible_fixture(240, 200 * 1024);
        let head_hex = encode_hex_node(&fixture.tip);
        let req = format!(
          "GET /w13-b7?cmd=getbundle HTTP/1.1\r\n\
           Host: localhost\r\n\
           X-HgProto-1: 0.1 0.2 comp=none\r\n\
           X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
        );
        let head = parse_head(req.as_bytes());
        let mut exchange = HgExchange::new(
          MockHgStores {
            fixture: &fixture,
            flat_and_prefetch: true,
            turn_room: 8 << 20,
          },
          (repo_record(), 1, None, false),
          &head,
          1 << 20,
        )
        .unwrap();
        exchange.body_end(ClientGone::never()).await.unwrap();
        let _ = exchange.reply_fields().await.unwrap();
        let mut out = Vec::new();
        let mut saw_pending = false;
        // Drive turns using the live shard waker (`poll_fn`) until `reply` hits its BulkPool
        // offload and yields `Poll::Pending`, then immediately drop the in-flight future!
        for _ in 0..64u32 {
          let turn_done = {
            let mut fut = Box::pin(exchange.reply(&mut out, ClientGone::never()));
            let mut hit_pending = false;
            let polled = core::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
              Poll::Ready(res) => Poll::Ready(Some(res)),
              Poll::Pending => {
                hit_pending = true;
                Poll::Ready(None)
              }
            })
            .await;
            if hit_pending {
              saw_pending = true;
              true
            } else {
              matches!(polled, Some(Ok(false) | Err(_)))
            }
          };
          if turn_done {
            break;
          }
        }
        drop(exchange);
        let after_admittable =
          crate::state::with_state(|s| s.store.admittable()).expect("shard state present");
        let followup = drive_exchange_async(&fixture, req.as_bytes(), 8 << 20).await;
        let _ = tx.send((
          saw_pending,
          before_admittable,
          after_admittable,
          followup.starts_with(b"\x04none"),
        ));
      });
    });
    let (saw_pending, before_admittable, after_admittable, followup_ok) =
      rx.recv().expect("r1_b7 part (a) finished");
    assert!(
      saw_pending,
      "reply must yield Poll::Pending when offloading to BulkPool"
    );
    assert_eq!(
      after_admittable, before_admittable,
      "dropping mid-BulkPool reply future must restore ShardBudget exactly"
    );
    assert!(
      followup_ok,
      "BulkPool must remain healthy after cancelled reply"
    );

    // (b) Live loopback TcpStream ClientGone cancels mid-BulkPool reply.
    let gone_aborted = run_on_bulk_pool(4, move || async move {
      let listener = slates_rt::tcp::TcpListener::bind(
        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0),
        8,
      )
      .expect("bind loopback listener");
      let addr = listener.local_addr().expect("listener addr");
      let client = std::net::TcpStream::connect(addr).expect("client connects");
      let server = listener.accept().await.expect("server accepts");
      // Close client socket so peer FIN is immediately queued on `server`.
      drop(client);
      let fixture = Fixture::build(240);
      let head_hex = encode_hex_node(&fixture.tip);
      let req = format!(
        "GET /w13-b7-gone?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
      );
      let head = parse_head(req.as_bytes());
      let mut exchange = HgExchange::new(
        MockHgStores {
          fixture: &fixture,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        },
        (repo_record(), 1, None, false),
        &head,
        1 << 20,
      )
      .unwrap();
      exchange
        .body_end(ClientGone::watching(&server))
        .await
        .unwrap();
      let _ = exchange.reply_fields().await.unwrap();
      let mut out = Vec::new();
      exchange
        .reply(&mut out, ClientGone::watching(&server))
        .await
        .is_err()
    });
    assert!(
      gone_aborted,
      "HgExchange::reply must abort cleanly when ClientGone fires during BulkPool offload"
    );
  }

  /// R1 Blocker #8 regression test (out-of-bounds & inverted `!is_chunk` `DecodeChunkSpec` parity).
  /// Do: build a >64 KiB `PendingDecodeBatch` containing OOB empty `!is_chunk`, OOB non-empty
  /// `!is_chunk`, inverted `!is_chunk`, OOB `is_chunk`, and inverted `is_chunk` specs, and run
  /// `decode_batch_with_workers` serially (`workers = 0`) and on a live 4-worker `BulkPool`.
  /// Expect: every malformed spec returns `DecodeRefused::Corrupt` identically in BOTH paths.
  #[test]
  fn r1_b8_oob_and_inverted_non_chunk_specs_corrupt_parity() {
    use slates_hg::revlog_chunk::DecodeRefused;
    use slates_hg::serve::getbundle::{DecodeChunkSpec, DecodedOutcome};

    // Build 32 incompressible high-entropy 4 KiB chunks (> 128 KiB stored) so parallel decode
    // definitely splits across multiple BulkPool workers (`par_delta > 0`).
    let mut data = Vec::new();
    let mut specs = Vec::new();
    let mut seed = 0x51A7_E500_1234_5678_u64;
    for _ in 0..32_usize {
      let mut plain = Vec::with_capacity(4096);
      for _ in 0..4096_usize {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        plain.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
      }
      let start = u32::try_from(data.len()).unwrap();
      revlog_chunk::chunk(&plain, Pass::Send, &mut data).expect("encode valid chunk");
      let end = u32::try_from(data.len()).unwrap();
      specs.push(DecodeChunkSpec {
        start,
        end,
        is_chunk: true,
        most: 64 * 1024,
      });
    }
    let data_len = u32::try_from(data.len()).unwrap();
    let bad_start = specs.len();
    // 0: OOB empty `!is_chunk` (start == end > data.len())
    specs.push(DecodeChunkSpec {
      start: data_len.saturating_add(100),
      end: data_len.saturating_add(100),
      is_chunk: false,
      most: 64 * 1024,
    });
    // 1: OOB non-empty `!is_chunk`
    specs.push(DecodeChunkSpec {
      start: data_len.saturating_add(100),
      end: data_len.saturating_add(200),
      is_chunk: false,
      most: 64 * 1024,
    });
    // 2: inverted `!is_chunk`
    specs.push(DecodeChunkSpec {
      start: 500,
      end: 100,
      is_chunk: false,
      most: 64 * 1024,
    });
    // 3: OOB `is_chunk`
    specs.push(DecodeChunkSpec {
      start: data_len.saturating_add(50),
      end: data_len.saturating_add(150),
      is_chunk: true,
      most: 64 * 1024,
    });
    // 4: inverted `is_chunk`
    specs.push(DecodeChunkSpec {
      start: 500,
      end: 100,
      is_chunk: true,
      most: 64 * 1024,
    });
    assert!(data.len() > 128 * 1024);
    let data_clone = data.clone();
    let specs_clone = specs.clone();

    let (mut serial_batch, step) = seed_pending_decode_batch();
    serial_batch.data = data;
    serial_batch.specs = specs;
    serial_batch.max_total_bytes = 2 << 20;
    serial_batch.step_copy = step;
    let serial_decoded = poll_now(hg_bundle_parallel::decode_batch_with_workers(
      serial_batch,
      0,
    ));

    let (mut par_batch, _) = seed_pending_decode_batch();
    par_batch.data = data_clone;
    par_batch.specs = specs_clone;
    par_batch.max_total_bytes = 2 << 20;
    par_batch.step_copy = step;
    let (par_decoded, par_delta) = run_on_bulk_pool(4, move || async move {
      let before = hg_bundle_parallel::parallel_decoded_chunks();
      let decoded = hg_bundle_parallel::decode_batch_with_workers(par_batch, 4).await;
      let after = hg_bundle_parallel::parallel_decoded_chunks();
      (decoded, after.saturating_sub(before))
    });
    assert!(
      par_delta >= 32,
      "non-vacuity: parallel decode must execute across BulkPool workers (delta={par_delta})"
    );

    for offset in 0..5_usize {
      let idx = bad_start + offset;
      assert!(
        matches!(
          serial_decoded.outcome(idx),
          Some(DecodedOutcome::Refused(DecodeRefused::Corrupt))
        ),
        "serial must return Corrupt at bad spec {offset}, got {:?}",
        serial_decoded.outcome(idx)
      );
      assert!(
        matches!(
          par_decoded.outcome(idx),
          Some(DecodedOutcome::Refused(DecodeRefused::Corrupt))
        ),
        "parallel must return Corrupt at bad spec {offset}, got {:?}",
        par_decoded.outcome(idx)
      );
    }
  }

  /// Helper: wraps `MockHgStores` while counting `lend_held` invocations and recording the
  /// `Admission::left()` seen inside `lend_held`.
  struct CountingLendStores<'f> {
    inner: MockHgStores<'f>,
    lend_held_calls: &'f core::cell::Cell<u64>,
    last_lend_room: &'f core::cell::Cell<u64>,
  }

  impl HgStores for CountingLendStores<'_> {
    type Store<'s> = Indexed<'s>;
    type Hold = RepositoryId;
    fn holds(&self, id: RepositoryId) -> bool {
      self.inner.holds(id)
    }
    fn lend<R>(
      &mut self,
      id: RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      self.inner.lend(id, room, step)
    }
    async fn push(
      &mut self,
      id: RepositoryId,
      pushing: Pushing<'_>,
      room: &mut Admission,
    ) -> Option<slates_hg::push::Outcome> {
      self.inner.push(id, pushing, room).await
    }
    fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
      self.inner.fetch_turn(id)
    }
    fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<RepositoryId> {
      self.inner.hold(id, room)
    }
    fn lend_held<R>(
      &mut self,
      hold: &RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      self
        .lend_held_calls
        .set(self.lend_held_calls.get().saturating_add(1));
      self.last_lend_room.set(room.left());
      self.inner.lend_held(hold, room, step)
    }
    async fn answer_wants(
      &mut self,
      ctx: (&RepositoryId, RepositoryId, u64),
      wants: &mut dyn slates_hg::render::StoreWants,
    ) -> bool {
      self.inner.answer_wants(ctx, wants).await
    }
  }

  /// Helper: builds a `PendingDecodeBatch` with 32 valid high-entropy 4 KiB zstd chunks (> 128 KiB
  /// stored) so parallel decode definitely splits across `BulkPool` helpers.
  fn build_parallel_decode_test_batch() -> slates_hg::serve::getbundle::PendingDecodeBatch {
    let (mut batch, _) = seed_pending_decode_batch();
    let mut data = Vec::new();
    let mut specs = Vec::new();
    let mut seed = 0x51A7_E502_DEAD_BEEF_u64;
    for _ in 0..32_usize {
      let mut plain = Vec::with_capacity(4096);
      for _ in 0..4096_usize {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        plain.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
      }
      let start = u32::try_from(data.len()).unwrap();
      revlog_chunk::chunk(&plain, Pass::Send, &mut data).expect("encode valid chunk");
      let end = u32::try_from(data.len()).unwrap();
      specs.push(slates_hg::serve::getbundle::DecodeChunkSpec {
        start,
        end,
        is_chunk: true,
        most: 64 * 1024,
      });
    }
    batch.data = data;
    batch.specs = specs;
    batch.max_total_bytes = 1_048_576;
    batch.step_copy = StepCopy::unlearned(2048, 64);
    batch
  }

  /// Helper: builds a `Fixture` whose file revisions are genuinely incompressible pseudo-random
  /// bytes (~1.001 zlib ratio) for `r2_b6` learner adaptation tests.
  fn build_incompressible_fixture(revs: u32, file_plain_bytes: usize) -> Fixture {
    let mut content = ContentStore::new(1 << 26, 1 << 20).unwrap();
    let mut index = HgIndex::new();
    let mut rows = BTreeMap::new();
    let mut chunks = BTreeMap::new();
    let mut prev_cl = NULL_NODE;
    let mut prev_mf = NULL_NODE;
    let mut file_prev: BTreeMap<Vec<u8>, Node> = BTreeMap::new();
    let mut payload_counter = 1u64;
    let mut store_rev = |log_name: &[u8], node: Node, plain: &[u8]| -> StoredRevision {
      let mut stored_chunk = Vec::new();
      let len = revlog_chunk::chunk(plain, Pass::Send, &mut stored_chunk).unwrap();
      let mut payload = [0u8; 32];
      payload[..8].copy_from_slice(&payload_counter.to_le_bytes());
      payload_counter = payload_counter.saturating_add(1);
      let rev = StoredRevision {
        text: *blake3::hash(plain).as_bytes(),
        base: None,
        place: StoredPlace {
          payload,
          offset: 0,
          len,
          chunk: true,
        },
      };
      rows.insert((log_name.to_vec(), node), rev);
      chunks.insert((payload, 0), stored_chunk);
      rev
    };
    let mut seed = 0xD1B5_4A32_D192_ED03_u64;
    for rev in 0..revs {
      let cnode = node_for(11, rev);
      let mnode = node_for(12, rev);
      let fpath = format!("bin/blob-{}.bin", rev % 4).into_bytes();
      let fnode = node_for(13, rev);
      let fp1 = file_prev.get(&fpath).copied().unwrap_or(NULL_NODE);
      let mut fbody = Vec::with_capacity(file_plain_bytes);
      for _ in 0..file_plain_bytes {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        fbody.push(u8::try_from((seed >> 33) & 0xff).unwrap_or(0));
      }
      let _ = store_rev(&fpath, fnode, &fbody);
      file_prev.insert(fpath.clone(), fnode);
      let mut mbody = Vec::new();
      for (path, node) in &file_prev {
        mbody.extend_from_slice(path);
        mbody.push(0);
        mbody.extend_from_slice(encode_hex_node(node).as_bytes());
        mbody.push(b'\n');
      }
      let _ = store_rev(b"\0manifest", mnode, &mbody);
      let cbody = format!(
        "{}\nauthor <a@example.com>\n0 0\n{}\n\ncommit {rev}\n",
        encode_hex_node(&mnode),
        String::from_utf8_lossy(&fpath)
      )
      .into_bytes();
      let _ = store_rev(b"\0changelog", cnode, &cbody);
      let c_cid = content.put(&cbody).unwrap();
      let m_cid = content.put(&mbody).unwrap();
      let f_cid = content.put(&fbody).unwrap();
      let _ = index
        .append_changesets(
          &mut content,
          &[NewChangeset {
            node: cnode,
            p1: prev_cl,
            p2: NULL_NODE,
            flags: 0,
            len: cbody.len() as u64,
            text: c_cid,
            manifest: mnode,
            closed: false,
            branch: b"default",
          }],
        )
        .unwrap();
      let _ = index
        .append_revisions(
          &mut content,
          Log::Manifest,
          &[NewRevision {
            node: mnode,
            p1: prev_mf,
            p2: NULL_NODE,
            link: cnode,
            flags: 0,
            len: mbody.len() as u64,
            bytes: m_cid,
            block: None,
          }],
        )
        .unwrap();
      let _ = index
        .append_revisions(
          &mut content,
          Log::File(&fpath),
          &[NewRevision {
            node: fnode,
            p1: fp1,
            p2: NULL_NODE,
            link: cnode,
            flags: 0,
            len: fbody.len() as u64,
            bytes: f_cid,
            block: None,
          }],
        )
        .unwrap();
      prev_cl = cnode;
      prev_mf = mnode;
    }
    Fixture {
      index,
      content,
      rows,
      chunks,
      tip: prev_cl,
    }
  }

  /// R2 Blocker #1(a): `step_plain_turn` must pre-reserve staging headroom against `ShardBudget`
  /// BEFORE entering `stores.lend_held`, refusing `503` with zero uncharged staging under a
  /// drained `ShardBudget`.
  #[test]
  fn r2_b1a_step_plain_turn_pre_reserves_before_lend_held_under_drained_budget() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, u64, usize, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let before_admittable = state.store.admittable();
      let drain = before_admittable.saturating_sub(1024);
      let held = state.store.grow(drain).expect("drain ShardBudget to 1 KiB");
      let _ = slates_rt::futures::spawn_detached(async move {
        let fixture = build_compressible_fixture(32, 32 * 1024);
        let head_hex = encode_hex_node(&fixture.tip);
        let req = format!(
          "GET /r2-b1a?cmd=getbundle HTTP/1.1\r\n\
           Host: localhost\r\n\
           X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
           X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
        );
        let head = parse_head(req.as_bytes());
        HG_COMPRESSION.with(|cell| {
          let mut learner = cell.borrow_mut();
          *learner = CompressionLearner::default();
          learner.learn_link((200_000_000, 2 << 20));
        });
        let lend_calls = core::cell::Cell::new(0_u64);
        let last_room = core::cell::Cell::new(0_u64);
        let stores = CountingLendStores {
          inner: MockHgStores {
            fixture: &fixture,
            flat_and_prefetch: true,
            turn_room: 8 << 20,
          },
          lend_held_calls: &lend_calls,
          last_lend_room: &last_room,
        };
        let mut exchange =
          HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
        exchange.body_end(ClientGone::never()).await.unwrap();
        let Some(super::Made::Streamed(mut streamed)) = exchange.answered.take() else {
          panic!("expected Streamed");
        };
        let mut zstream = exchange
          .parallel_zlib
          .take()
          .expect("paced comp=zlib must enable ParallelZlibStream");
        let target = 512 * 1024;
        let refused = exchange
          .step_plain_turn(&mut streamed, &mut zstream, target)
          .is_err();
        let staged_after = zstream.plain_len();
        drop(zstream);
        drop(streamed);
        drop(exchange);
        HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
        let after_admittable = crate::state::with_state(|s| {
          s.store.budget.release(held);
          s.store.admittable()
        })
        .expect("shard state present");
        let _ = tx.send((
          refused,
          lend_calls.get(),
          staged_after,
          before_admittable,
          after_admittable,
        ));
      });
    });
    let (refused, lend_calls, staged_after, before, after) = rx.recv().expect("r2_b1a finished");
    assert!(
      refused,
      "step_plain_turn must refuse 503 under drained ShardBudget"
    );
    assert_eq!(
      lend_calls, 0,
      "step_plain_turn must refuse BEFORE entering stores.lend_held (saw {lend_calls} calls)"
    );
    assert_eq!(
      staged_after, 0,
      "zero uncharged staging bytes may be allocated under drained ShardBudget (saw {staged_after})"
    );
    assert_eq!(after, before, "ShardBudget must return to exact baseline");
  }

  /// R2 Blocker #1(b) & #1(c): normal uncontended `step_plain_turn` rotates `ready_slices` inside
  /// the loop (`ready_slices.len() > 1`, ZERO Shard-0 `split_plain_into_work` memcpy), and
  /// `take_work_items` splits ANY oversized slice (`> 2 x 128 KiB`) even when `slices.len() > 1`.
  #[test]
  fn r2_b1bc_in_loop_rotation_avoids_shard0_copy_and_splits_oversized_multi_slice() {
    let (ready_after_step, copies_on_normal, oversized_frames) = run_on_bulk_pool(4, || async {
      let fixture = build_compressible_fixture(48, 32 * 1024);
      let head_hex = encode_hex_node(&fixture.tip);
      let req = format!(
        "GET /r2-b1bc?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
      );
      let head = parse_head(req.as_bytes());
      HG_COMPRESSION.with(|cell| {
        let mut learner = cell.borrow_mut();
        *learner = CompressionLearner::default();
        learner.learn_link((200_000_000, 2 << 20));
      });
      let mut exchange = HgExchange::new(
        MockHgStores {
          fixture: &fixture,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        },
        (repo_record(), 1, None, false),
        &head,
        1 << 20,
      )
      .unwrap();
      exchange.body_end(ClientGone::never()).await.unwrap();
      let Some(super::Made::Streamed(mut streamed)) = exchange.answered.take() else {
        panic!("expected Streamed");
      };
      let mut zstream = exchange
        .parallel_zlib
        .take()
        .expect("ParallelZlibStream active");
      let target = hg_bundle_parallel::parallel_zlib_turn_target(8 << 20, 4);
      let mut more = true;
      for _ in 0..32_u32 {
        exchange
          .fulfill_streamed_wants(&mut streamed, ClientGone::never())
          .await
          .expect("fulfill wants");
        let (step_more, _) = exchange
          .step_plain_turn(&mut streamed, &mut zstream, target)
          .expect("step_plain_turn succeeds");
        more = step_more;
        if !more || zstream.plain_len() >= target {
          break;
        }
      }
      assert!(more, "fixture must produce more than one wave");
      let ready_after_step = zstream.ready_slices_len();
      let copies_before = hg_bundle_parallel::split_plain_copies();
      let mut out = Vec::new();
      let report = zstream
        .flush_plain(false, &mut out)
        .await
        .expect("flush_plain succeeds");
      assert!(
        report.used_parallel,
        "normal 4-worker wave must run parallel"
      );
      let copies_on_normal = hg_bundle_parallel::split_plain_copies().saturating_sub(copies_before);

      // Part (c): two slices where slice[0] = 130 KiB and slice[1] = 1 MiB (oversized!).
      let mut multi = hg_bundle_parallel::ParallelZlibStream::new(1);
      multi
        .plain_buf_mut()
        .extend_from_slice(&vec![b'A'; 130 * 1024]);
      multi.commit_staged().expect("rotate slice 0");
      multi
        .plain_buf_mut()
        .extend_from_slice(&vec![b'B'; 1024 * 1024]);
      multi.commit_staged().expect("rotate slice 1");
      let frames_before = hg_bundle_parallel::parallel_zlib_frames();
      let mut multi_out = Vec::new();
      let _ = multi
        .flush_plain(true, &mut multi_out)
        .await
        .expect("multi-slice flush succeeds");
      let oversized_frames =
        hg_bundle_parallel::parallel_zlib_frames().saturating_sub(frames_before);
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      (ready_after_step, copies_on_normal, oversized_frames)
    });
    assert!(
      ready_after_step > 1,
      "step_plain_turn must rotate ready_slices in-loop (expected > 1, got {ready_after_step})"
    );
    assert_eq!(
      copies_on_normal, 0,
      "normal multi-slice wave must incur ZERO Shard-0 split_plain_into_work memcpy (got {copies_on_normal})"
    );
    assert!(
      oversized_frames >= 5,
      "oversized 1 MiB slice among multiple slices must split across 4 workers (1 + 4 = 5 frames, got {oversized_frames})"
    );
  }

  /// R2 Blocker #1(d) & #1(e): `flush_plain` reserves `2x` compressed output bound (`ready + out`),
  /// live `DecodedChunkBatch` stays charged to `ShardBudget` until dropped, and `HgExchange::turn()`
  /// enforces `self.effective_turn_room()`.
  #[test]
  fn r2_b1de_zlib_2x_output_reserve_live_decoded_batch_budget_and_turn_room() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, u64, u64, u64, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |state| {
      let before_admittable = state.store.admittable();
      let _ = slates_rt::futures::spawn_detached(async move {
        // Part (d): stage 256 KiB plain bytes, then drain ShardBudget to 384 KiB (1.5x -> fits
        // 1x output bound, MUST fail 2x `ready + out` output bound).
        let mut zstream = hg_bundle_parallel::ParallelZlibStream::new(1);
        zstream
          .plain_buf_mut()
          .extend_from_slice(&vec![b'Q'; 256 * 1024]);
        zstream.commit_staged().expect("stage 256 KiB plain");
        let drain_for_1_5x = crate::state::with_state(|s| {
          let left = s.store.admittable();
          let drain = left.saturating_sub(384 * 1024);
          s.store.grow(drain).expect("drain to 384 KiB")
        })
        .expect("shard state");
        let mut out = Vec::new();
        let refused_2x = zstream.flush_plain(true, &mut out).await.is_err();
        drop(zstream);
        crate::state::with_state(|s| s.store.budget.release(drain_for_1_5x)).expect("restore");

        // Part (e1): live DecodedChunkBatch remains charged until dropped.
        let before_decode =
          crate::state::with_state(|s| s.store.admittable()).expect("shard state");
        let batch = build_parallel_decode_test_batch();
        let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
        let plain_len = u64::try_from(decoded.plain_bytes_len()).unwrap();
        let during_decode =
          crate::state::with_state(|s| s.store.admittable()).expect("shard state");
        drop(decoded);
        let after_decode = crate::state::with_state(|s| s.store.admittable()).expect("shard state");

        // Part (e2): HgExchange::turn() uses self.effective_turn_room() divided by fetches_live.
        let fixture = Fixture::build(8);
        let head_hex = encode_hex_node(&fixture.tip);
        let req = format!(
          "GET /r2-b1e?cmd=getbundle HTTP/1.1\r\n\
           Host: localhost\r\n\
           X-HgProto-1: 0.1 0.2 comp=none\r\n\
           X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
        );
        let head = parse_head(req.as_bytes());
        let lend_calls = core::cell::Cell::new(0_u64);
        let last_room = core::cell::Cell::new(0_u64);
        let stores = CountingLendStores {
          inner: MockHgStores {
            fixture: &fixture,
            flat_and_prefetch: true,
            turn_room: 8 << 20,
          },
          lend_held_calls: &lend_calls,
          last_lend_room: &last_room,
        };
        let mut exchange =
          HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
        exchange.body_end(ClientGone::never()).await.unwrap();
        let _f1 = crate::vcs_share::Live::fetch(REPO_ID);
        let _f2 = crate::vcs_share::Live::fetch(REPO_ID);
        let _f3 = crate::vcs_share::Live::fetch(REPO_ID);
        let _f4 = crate::vcs_share::Live::fetch(REPO_ID);
        let Some(super::Made::Streamed(mut streamed)) = exchange.answered.take() else {
          panic!("expected Streamed");
        };
        let mut turn_out = Vec::new();
        let _ = exchange
          .turn(&mut streamed, &mut turn_out)
          .expect("turn ok");
        let observed_turn_room = last_room.get();
        drop(streamed);
        drop(exchange);

        let final_admittable =
          crate::state::with_state(|s| s.store.admittable()).expect("shard state");
        assert_eq!(final_admittable, before_admittable);
        let _ = tx.send((
          refused_2x,
          before_decode.saturating_sub(during_decode),
          plain_len,
          before_decode,
          after_decode,
          observed_turn_room,
        ));
      });
    });
    let (refused_2x, charged_while_live, plain_len, before_decode, after_decode, turn_room) =
      rx.recv().expect("r2_b1de finished");
    assert!(
      refused_2x,
      "flush_plain must refuse when ShardBudget has only 1.5x plain (below 2x ready+out reserve)"
    );
    assert!(
      plain_len > 64 * 1024 && charged_while_live >= plain_len,
      "live DecodedChunkBatch must remain charged in ShardBudget until dropped (charged={charged_while_live}, plain_len={plain_len})"
    );
    assert_eq!(
      after_decode, before_decode,
      "dropping DecodedChunkBatch must restore ShardBudget to exact baseline"
    );
    assert!(
      turn_room <= (2 << 20),
      "HgExchange::turn() must use effective_turn_room() (8 MiB / 4 = 2 MiB), observed {turn_room}"
    );
  }

  /// R2 Blocker #3 (`B6`): `CompressionLearner` must learn true ~1.0 ratio and switch to
  /// `Engine::Uncompressed` on incompressible streams both when `workers <= 1` (R8) and when
  /// `turn_room < 1 MiB` (`target < 256 KiB`), instead of freezing on ~0.31 boot calibration.
  #[test]
  fn r2_b6_compression_learner_learns_incompressible_on_single_worker_and_small_turn_room() {
    let fixture = build_incompressible_fixture(16, 24 * 1024);
    let head_hex = encode_hex_node(&fixture.tip);
    let req = format!(
      "GET /r2-b6?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=zlib,none\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let offered = [Engine::Zlib, Engine::Uncompressed];

    // (a) `workers <= 1` (`workers = 0` inline / `workers = 1` single helper, R8).
    let (live_w1, next_w1) = run_on_bulk_pool(1, {
      let req = req.clone();
      move || async move {
        let fx = build_incompressible_fixture(16, 24 * 1024);
        HG_COMPRESSION.with(|cell| {
          let mut learner = cell.borrow_mut();
          *learner = CompressionLearner::default();
          learner.learn_link((200_000_000, 2 << 20));
        });
        let out = drive_exchange_async(&fx, req.as_bytes(), 8 << 20).await;
        assert!(
          out.starts_with(b"\x04zlib"),
          "non-vacuity: boot ~0.31 seed picks Engine::Zlib on first incompressible stream"
        );
        let state = HG_COMPRESSION.with(|cell| {
          let l = cell.borrow();
          (
            l.live_measured[engine_slot(Engine::Zlib)],
            l.choose_for_workers(Media::V2, &offered, 1).engine,
          )
        });
        HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
        state
      }
    });
    assert!(
      live_w1,
      "workers <= 1 host must learn live Engine::Zlib stats on incompressible stream"
    );
    assert_eq!(
      next_w1,
      Engine::Uncompressed,
      "workers <= 1 host must switch to Engine::Uncompressed after learning ~1.0 incompressible ratio"
    );

    // (b) `workers = 4` with tight `turn_room = 512 KiB` (< 1 MiB -> target = 128 KiB < 256 KiB).
    let (live_small_room, next_small_room) = run_on_bulk_pool(4, move || async move {
      let fx = build_incompressible_fixture(16, 24 * 1024);
      HG_COMPRESSION.with(|cell| {
        let mut learner = cell.borrow_mut();
        *learner = CompressionLearner::default();
        learner.learn_link((200_000_000, 2 << 20));
      });
      let out = drive_exchange_async(&fx, req.as_bytes(), 512 * 1024).await;
      assert!(
        out.starts_with(b"\x04zlib"),
        "non-vacuity: boot ~0.31 seed picks Engine::Zlib on first incompressible stream"
      );
      let state = HG_COMPRESSION.with(|cell| {
        let l = cell.borrow();
        (
          l.live_measured[engine_slot(Engine::Zlib)],
          l.choose_for_workers(Media::V2, &offered, 4).engine,
        )
      });
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      state
    });
    assert!(
      live_small_room,
      "turn_room < 1 MiB must learn live Engine::Zlib stats on incompressible stream"
    );
    assert_eq!(
      next_small_room,
      Engine::Uncompressed,
      "turn_room < 1 MiB must switch to Engine::Uncompressed after learning ~1.0 ratio"
    );
  }

  /// R2 P3-1 regression test: a hostile `0..u32::MAX` out-of-bounds `DecodeChunkSpec` must NOT
  /// inflate `ShardBudget` reservation or `build_decode_work_item` allocation, while still
  /// executing parallel decode on valid chunks and returning `DecodeRefused::Corrupt` identically
  /// to serial decode.
  #[test]
  fn r2_p3_1_hostile_u32_max_oob_spec_does_not_inflate_budget_or_alloc() {
    use slates_hg::revlog_chunk::DecodeRefused;
    use slates_hg::serve::getbundle::{DecodeChunkSpec, DecodedOutcome};

    let mut batch = build_parallel_decode_test_batch();
    let bad_idx = batch.specs.len();
    batch.specs.push(DecodeChunkSpec {
      start: 0,
      end: u32::MAX,
      is_chunk: true,
      most: 64 * 1024,
    });
    let mut serial_batch = seed_pending_decode_batch().0;
    serial_batch.data = batch.data.clone();
    serial_batch.specs = batch.specs.clone();
    serial_batch.max_total_bytes = batch.max_total_bytes;
    serial_batch.step_copy = batch.step_copy;
    let serial = poll_now(hg_bundle_parallel::decode_batch_with_workers(
      serial_batch,
      0,
    ));

    let (decoded, par_delta) = run_on_bulk_pool(4, move || async move {
      let before = hg_bundle_parallel::parallel_decoded_chunks();
      let got = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
      let after = hg_bundle_parallel::parallel_decoded_chunks();
      (got, after.saturating_sub(before))
    });
    assert!(
      par_delta >= 32,
      "parallel decode must succeed without OOM/budget blowup on 0..u32::MAX OOB spec (delta={par_delta})"
    );
    assert!(matches!(
      (decoded.outcome(bad_idx), serial.outcome(bad_idx)),
      (
        Some(DecodedOutcome::Refused(DecodeRefused::Corrupt)),
        Some(DecodedOutcome::Refused(DecodeRefused::Corrupt))
      )
    ));
  }

  /// R2 P3-2 & P3-3 regression tests:
  /// (a) `PeerLocality::from_request` + `from_gone` keeps TLS-on-loopback and `X-Forwarded-For`
  ///     reverse-proxied clients in `PeerLocality::Remote` while genuine cleartext loopback stays
  ///     `PeerLocality::Loopback`.
  /// (b) `HgExchange::begin_streamed` races initial `answer_wants` against `ClientGone`, aborting
  ///     immediately with `Err(Failed(503))` when the peer disconnects before initial wants finish.
  #[test]
  fn r2_p3_2_and_p3_3_begin_streamed_client_gone_and_peer_locality_proxy_safety() {
    struct HangingWantStores<'f> {
      inner: MockHgStores<'f>,
    }
    impl HgStores for HangingWantStores<'_> {
      type Store<'s> = Indexed<'s>;
      type Hold = RepositoryId;
      fn holds(&self, id: RepositoryId) -> bool {
        self.inner.holds(id)
      }
      fn lend<R>(
        &mut self,
        id: RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        self.inner.lend(id, room, step)
      }
      async fn push(
        &mut self,
        id: RepositoryId,
        pushing: Pushing<'_>,
        room: &mut Admission,
      ) -> Option<slates_hg::push::Outcome> {
        self.inner.push(id, pushing, room).await
      }
      fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<RepositoryId> {
        self.inner.hold(id, room)
      }
      fn lend_held<R>(
        &mut self,
        hold: &RepositoryId,
        room: &mut Admission,
        step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
      ) -> Option<R> {
        self.inner.lend_held(hold, room, step)
      }
      async fn answer_wants(
        &mut self,
        _ctx: (&RepositoryId, RepositoryId, u64),
        _wants: &mut dyn slates_hg::render::StoreWants,
      ) -> bool {
        core::future::pending::<bool>().await
      }
    }

    let (tls_loc, proxied_loc, plain_loc, begin_aborted) = run_on_bulk_pool(2, || async {
      let listener = slates_rt::tcp::TcpListener::bind(
        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0),
        8,
      )
      .expect("bind loopback");
      let addr = listener.local_addr().expect("listener addr");
      let client = std::net::TcpStream::connect(addr).expect("client connect");
      let server = listener.accept().await.expect("server accept");

      let plain_raw = b"GET /r?cmd=heads HTTP/1.1\r\nHost: localhost\r\n\r\n";
      let proxy_raw =
        b"GET /r?cmd=heads HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 203.0.113.9\r\n\r\n";
      let plain_head = parse_head(plain_raw);
      let proxy_head = parse_head(proxy_raw);
      let gone = ClientGone::watching(&server);
      let tls_loc =
        super::PeerLocality::from_gone(gone, super::PeerLocality::from_request(true, &plain_head));
      let proxied_loc =
        super::PeerLocality::from_gone(gone, super::PeerLocality::from_request(false, &proxy_head));
      let plain_loc =
        super::PeerLocality::from_gone(gone, super::PeerLocality::from_request(false, &plain_head));

      // Build a fixture whose head manifest is let-go so `cmd=lookup&key=v1` emits an immediate
      // initial `Want::Rows` inside `hg_http::begin` and enters `begin_streamed`'s `answer_wants`.
      let mut fx = Fixture::build(2);
      for rev in 0..2_u32 {
        if let Some(m) = fx.index.revision(&fx.content, Log::Manifest, rev) {
          let _ = fx.content.let_go_object_landed(&m.bytes, &|_| None);
        }
      }
      let req = "GET /r2-p32?cmd=lookup&key=v1 HTTP/1.1\r\nHost: localhost\r\n\r\n";
      let head = parse_head(req.as_bytes());
      let stores = HangingWantStores {
        inner: MockHgStores {
          fixture: &fx,
          flat_and_prefetch: true,
          turn_room: 8 << 20,
        },
      };
      let mut exchange =
        HgExchange::new(stores, (repo_record(), 1, None, false), &head, 1 << 20).unwrap();
      // Drop client before `body_end` so `ClientGone` fires immediately during `begin_streamed`.
      drop(client);
      let begin_aborted = exchange
        .body_end(ClientGone::watching(&server))
        .await
        .is_err();
      (tls_loc, proxied_loc, plain_loc, begin_aborted)
    });
    assert_eq!(
      tls_loc,
      super::PeerLocality::Remote,
      "TLS connection on loopback listener must stay Remote"
    );
    assert_eq!(
      proxied_loc,
      super::PeerLocality::Remote,
      "X-Forwarded-For reverse-proxied request on loopback must stay Remote"
    );
    assert_eq!(
      plain_loc,
      super::PeerLocality::Loopback,
      "direct cleartext loopback client with loopback peer_addr must be Loopback"
    );
    assert!(
      begin_aborted,
      "begin_streamed must abort cleanly when ClientGone fires during initial answer_wants"
    );
  }

  /// Mock `HgStores` with real `IndexedState` bookmarks and draft roots so `Indexed::new` charges
  /// realistic filter/pin tables against the admission passed to `lend_held`.
  struct StatefulHgStores<'f> {
    inner: MockHgStores<'f>,
    bookmarks: Vec<(Vec<u8>, Node)>,
    roots: Vec<slates_hg::phases::PhaseHead>,
    lend_rooms: core::cell::RefCell<Vec<u64>>,
  }

  impl HgStores for StatefulHgStores<'_> {
    type Store<'s> = Indexed<'s>;
    type Hold = RepositoryId;

    fn holds(&self, id: RepositoryId) -> bool {
      self.inner.holds(id)
    }

    fn lend<R>(
      &mut self,
      id: RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      if id != REPO_ID {
        return None;
      }
      self.lend_rooms.borrow_mut().push(room.left());
      let state = IndexedState {
        roots: &self.roots,
        bookmarks: &self.bookmarks,
        publishing: false,
        markers: &[],
      };
      let view = Indexed::new(
        &self.inner.fixture.index,
        &self.inner.fixture.content,
        state,
        (StepCopy::unlearned(2048, 64), room),
      )
      .ok()?;
      Some(step(&view, room))
    }

    async fn push(
      &mut self,
      id: RepositoryId,
      pushing: Pushing<'_>,
      room: &mut Admission,
    ) -> Option<slates_hg::push::Outcome> {
      self.inner.push(id, pushing, room).await
    }

    fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
      self.inner.fetch_turn(id)
    }

    fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<RepositoryId> {
      self.inner.hold(id, room)
    }

    fn lend_held<R>(
      &mut self,
      hold: &RepositoryId,
      room: &mut Admission,
      step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
    ) -> Option<R> {
      self.lend(*hold, room, step)
    }

    async fn answer_wants(
      &mut self,
      ctx: (&RepositoryId, RepositoryId, u64),
      wants: &mut dyn slates_hg::render::StoreWants,
    ) -> bool {
      self.inner.answer_wants(ctx, wants).await
    }
  }

  /// Builds `count` distinct bookmark entries pointing at `tip` so `Indexed::new` charges
  /// `count * size_of::<Node>()` bytes into its view `Admission`.
  fn synthetic_bookmarks(count: usize, tip: Node) -> Vec<(Vec<u8>, Node)> {
    (0..count)
      .map(|idx| (format!("bm-{idx:06}").into_bytes(), tip))
      .collect()
  }

  /// Drives a `StatefulHgStores` getbundle `HgExchange` under `ParallelZlibStream` through
  /// `step_plain_turn` until EOF, returning `(decompressed_ok, observed_lend_rooms)`.
  async fn drive_stateful_parallel_zlib_getbundle(
    fixture: &Fixture,
    bookmarks: Vec<(Vec<u8>, Node)>,
    turn_room: u64,
    request_room: u64,
    pre_staged_bytes: usize,
    target: usize,
  ) -> Result<(usize, Vec<u64>), super::Failed> {
    let head_hex = encode_hex_node(&fixture.tip);
    let req = format!(
      "GET /r3-b1?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let head = parse_head(req.as_bytes());
    HG_COMPRESSION.with(|cell| {
      let mut learner = cell.borrow_mut();
      *learner = CompressionLearner::default();
      learner.learn_link((200_000_000, 2 << 20));
    });
    let stores = StatefulHgStores {
      inner: MockHgStores {
        fixture,
        flat_and_prefetch: true,
        turn_room,
      },
      bookmarks,
      roots: vec![slates_hg::phases::PhaseHead {
        phase: slates_hg::phases::Phase::Draft,
        node: fixture.tip,
      }],
      lend_rooms: core::cell::RefCell::new(Vec::new()),
    };
    let mut exchange =
      HgExchange::new(stores, (repo_record(), 1, None, false), &head, request_room)
        .expect("new exchange");
    exchange.body_end(ClientGone::never()).await?;
    let Some(super::Made::Streamed(mut streamed)) = exchange.answered.take() else {
      panic!("expected Streamed");
    };
    let mut zstream = exchange
      .parallel_zlib
      .take()
      .expect("paced comp=zlib must enable ParallelZlibStream");
    if pre_staged_bytes > 0 {
      zstream
        .plain_buf_mut()
        .extend_from_slice(&vec![b'P'; pre_staged_bytes]);
      zstream.commit_staged()?;
    }
    let mut total_staged = 0_usize;
    let mut more = true;
    for _ in 0..64_u32 {
      exchange
        .fulfill_streamed_wants(&mut streamed, ClientGone::never())
        .await?;
      let before = zstream.plain_len();
      let (step_more, hit_admission) =
        exchange.step_plain_turn(&mut streamed, &mut zstream, target)?;
      total_staged = total_staged.saturating_add(zstream.plain_len().saturating_sub(before));
      more = step_more;
      if !more || zstream.plain_len() >= target || (hit_admission && !zstream.is_empty()) {
        let mut sink = Vec::new();
        let _ = zstream.flush_plain(!more, &mut sink).await?;
      }
      if !more {
        break;
      }
    }
    assert!(!more, "stateful getbundle must reach EOF within step bound");
    let rooms = exchange.stores.lend_rooms.borrow().clone();
    HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
    Ok((total_staged, rooms))
  }

  /// R3 P1-1(a): `step_plain_turn` must pass full `effective_turn_room()` (not `staging_pre_reserve`)
  /// into `stores.lend_held`, so repos whose `Indexed::new` draft/bookmark/obsmarker tables exceed
  /// `128 KiB` succeed on continuation turns (`target - plain_len <= 128 KiB`) and single-worker
  /// turns instead of returning unretried `503`.
  #[test]
  fn r3_b1a_step_plain_turn_succeeds_when_indexed_view_exceeds_staging_pre_reserve() {
    let fixture = build_compressible_fixture(4, 16 * 1024);
    let bookmarks = synthetic_bookmarks(12_000, fixture.tip);
    let roots = vec![slates_hg::phases::PhaseHead {
      phase: slates_hg::phases::Phase::Draft,
      node: fixture.tip,
    }];
    let state = IndexedState {
      roots: &roots,
      bookmarks: &bookmarks,
      publishing: false,
      markers: &[],
    };
    let mut tiny = Admission::new(128 * 1024);
    assert!(
      Indexed::new(
        &fixture.index,
        &fixture.content,
        state,
        (StepCopy::unlearned(2048, 64), &mut tiny),
      )
      .is_err(),
      "non-vacuity: Indexed::new with 12k bookmarks must exceed 128 KiB staging_pre_reserve"
    );
    let mut wide = Admission::new(4 << 20);
    assert!(
      Indexed::new(
        &fixture.index,
        &fixture.content,
        state,
        (StepCopy::unlearned(2048, 64), &mut wide),
      )
      .is_ok(),
      "non-vacuity: Indexed::new must fit easily inside 4 MiB turn room"
    );

    let result = run_on_bulk_pool(1, move || async move {
      let fx = build_compressible_fixture(4, 16 * 1024);
      let bms = synthetic_bookmarks(12_000, fx.tip);
      // Continuation turn: `400 KiB` already staged toward `512 KiB` target -> `staging_pre_reserve`
      // is `128 KiB`, smaller than `Indexed::new`'s `240 KiB` bookmark/draft filter tables.
      drive_stateful_parallel_zlib_getbundle(&fx, bms, 4 << 20, 4 << 20, 400 * 1024, 512 * 1024)
        .await
    });
    let (staged, rooms) = result.expect(
      "step_plain_turn must not fail 503 when Indexed::new exceeds 128 KiB staging_pre_reserve",
    );
    assert!(staged > 0, "bundle must emit staged plain bytes");
    assert!(
      rooms.iter().all(|&r| r >= (4 << 20)),
      "lend_held must receive full effective_turn_room (4 MiB), observed {rooms:?}"
    );
  }

  /// R3 P1-1(b): `step_plain_turn` must grow its staging cap monotonically on `PastAdmission` and
  /// never shrink below pass 1's cap even when `Indexed::new` + a large revision (`> 128 KiB`)
  /// triggers a retry under `target = 128 KiB` or `target = 512 KiB`.
  #[test]
  fn r3_b1b_step_plain_turn_past_admission_retry_grows_monotonically_never_shrinks() {
    let (case_a, case_b) = run_on_bulk_pool(1, || async {
      // Case A: 22k bookmarks (`440 KiB` Indexed::new) + `160 KiB` file revision at `target = 512 KiB`.
      // Before fix: pass 1 got `512 KiB`, Indexed::new left `~84 KiB`, 160 KiB rev failed with
      // `past.asked = 160 KiB`, and old retry shrank `step_room` to `288 KiB < 512 KiB` -> 503!
      let fx_a = build_compressible_fixture(2, 160 * 1024);
      let bms_a = synthetic_bookmarks(22_000, fx_a.tip);
      let res_a =
        drive_stateful_parallel_zlib_getbundle(&fx_a, bms_a, 4 << 20, 4 << 20, 0, 512 * 1024).await;

      // Case B: single-worker `target = 128 KiB` + `256 KiB` file revision + 12k bookmarks:
      // forces `step_plain` PastAdmission against the 128 KiB staging cap and monotonic retry grow.
      let fx_b = build_compressible_fixture(2, 256 * 1024);
      let bms_b = synthetic_bookmarks(12_000, fx_b.tip);
      let res_b =
        drive_stateful_parallel_zlib_getbundle(&fx_b, bms_b, 4 << 20, 4 << 20, 0, 128 * 1024).await;
      (res_a, res_b)
    });
    let (staged_a, _) = case_a.expect(
      "22k bookmarks + 160 KiB rev at target=512 KiB must succeed without shrinking step_room",
    );
    assert!(
      staged_a >= 160 * 1024,
      "Case A must stream the full 160 KiB file revision (staged={staged_a})"
    );
    let (staged_b, _) = case_b.expect(
      "256 KiB rev at target=128 KiB with 12k bookmarks must retry with monotonic staging_cap",
    );
    assert!(
      staged_b >= 256 * 1024,
      "Case B must stream the full 256 KiB file revision (staged={staged_b})"
    );
  }

  /// R3 P1-2(a): dropping a live `ParallelBudgetGuard` and a budget-attached `DecodedChunkBatch`
  /// on a fenced shard (`consensus_failure = Some(...)`) must be a clean no-op with zero panics.
  #[test]
  fn r3_b2a_dropping_budget_guard_and_decoded_batch_on_fenced_shard_never_panics() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024).expect("reserve guard");
        let batch = build_parallel_decode_test_batch();
        let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
        let plain_len = u64::try_from(decoded.plain_bytes_len()).unwrap();
        let _ = crate::state::try_with_state(|s| {
          s.consensus_failure = Some(slates_anchor::AnchorError::Layout {
            reason: "test support: fenced shard drop test",
          });
        });
        let guard_panicked =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard))).is_err();
        let batch_panicked =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(decoded))).is_err();
        crate::state::with_state_at_shutdown(|s| {
          s.consensus_failure = None;
          s.store.budget.release(slates_mem::budget::Reservation {
            bytes: (64 * 1024_u64).saturating_add(plain_len),
          });
        });
        let _ = tx.send((guard_panicked, batch_panicked));
      });
    });
    let (guard_panicked, batch_panicked) = rx.recv().expect("r3_b2a finished");
    assert!(
      !guard_panicked,
      "dropping ParallelBudgetGuard on a fenced shard must never panic"
    );
    assert!(
      !batch_panicked,
      "dropping budget-attached DecodedChunkBatch on a fenced shard must never panic"
    );
  }

  /// R3 P1-2(b): dropping a budget-attached `DecodedChunkBatch` inside a `ShardState` borrow,
  /// then calling `state::take()` and installing a fresh `ShardState`, must NEVER let the dead
  /// shard's stale `DEFERRED_BUDGET_RELEASE` corrupt the replacement `ShardState`'s `ShardBudget`.
  #[test]
  fn r3_b2b_stale_deferred_budget_release_does_not_corrupt_replacement_shard_state() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, u64, bool)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let batch = build_parallel_decode_test_batch();
        let decoded = hg_bundle_parallel::decode_batch_with_workers(batch, 4).await;
        let stale_guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(32 * 1024).expect("stale guard");
        let plain_len = u64::try_from(decoded.plain_bytes_len()).unwrap();
        assert!(plain_len > 64 * 1024, "non-vacuity: decoded batch > 64 KiB");

        // Drop `decoded` INSIDE an active `ShardState` borrow -> queues into DEFERRED_BUDGET_RELEASE.
        crate::state::try_with_state(|_s| {
          drop(decoded);
        })
        .expect("borrowed drop succeeds");

        // Swap out the ShardState and install a fresh incarnation holding a 512 KiB sentinel so
        // any erroneous cross-incarnation release visibly inflates `admittable()`.
        let mut taken = crate::state::take().expect("take shard state");
        taken.store.budget.release(slates_mem::budget::Reservation {
          bytes: plain_len.saturating_add(32 * 1024),
        });
        let sentinel = taken
          .store
          .grow(512 * 1024)
          .expect("reserve 512 KiB sentinel on replacement state");
        crate::state::install(taken);

        let before_new =
          crate::state::with_state(|s| s.store.admittable()).expect("replacement state installed");
        let fresh = hg_bundle_parallel::ParallelBudgetGuard::reserve(4096)
          .expect("reserve on fresh ShardState");
        drop(fresh);
        let stale_panicked =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(stale_guard)))
            .is_err();
        hg_bundle_parallel::drain_deferred_budget_releases();
        let after_new = crate::state::with_state(|s| {
          let adm = s.store.admittable();
          s.store.budget.release(sentinel);
          adm
        })
        .expect("replacement state intact");
        let _ = tx.send((before_new, after_new, stale_panicked));
      });
    });
    let (before_new, after_new, stale_panicked) = rx.recv().expect("r3_b2b finished");
    assert!(
      !stale_panicked,
      "dropping a stale ParallelBudgetGuard after state::take/install must never panic"
    );
    assert_eq!(
      after_new, before_new,
      "stale DEFERRED_BUDGET_RELEASE / stale guard from dead shard must NEVER corrupt replacement ShardState budget (before={before_new}, after={after_new})"
    );
  }

  /// R3 P1-2(e) & P3-1:
  /// (a) Dropping a live `ParallelBudgetGuard` inside an active `ShardState` borrow defers into
  ///     `DEFERRED_BUDGET_RELEASE` without panicking and restores `ShardBudget` on drain.
  /// (b) On a multi-worker wide-`request_room` shard, a transient concurrent-clone spike dividing
  ///     `effective_turn_room()` below `1 MiB` classifies single-slice waves as `RatioOnly`, so
  ///     slow single-core `elapsed_ns` never poisons `CompressionLearner`'s parallel `encode_ns`
  ///     while incompressible waves still learn ratio `~1.0` and switch to `Engine::Uncompressed`.
  #[test]
  fn r3_p3_1_and_borrowed_guard_drop() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let before = crate::state::with_state(|s| s.store.admittable()).expect("state");
        let guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024).expect("reserve guard");
        let panicked = crate::state::try_with_state(|_s| {
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard))).is_err()
        })
        .expect("borrow runs");
        hg_bundle_parallel::drain_deferred_budget_releases();
        let after = crate::state::with_state(|s| s.store.admittable()).expect("state");
        let _ = tx.send((panicked, before, after));
      });
    });
    let (panicked, before, after) = rx.recv().expect("borrowed guard drop finished");
    assert!(
      !panicked,
      "dropping ParallelBudgetGuard inside an active ShardState borrow must never panic"
    );
    assert_eq!(
      after, before,
      "draining deferred ParallelBudgetGuard release must restore exact ShardBudget"
    );

    // P3-1: transient 5-clone spike on a 4-worker wide-request_room shard (`request_room = 4 MiB`,
    // `effective_turn_room = 819 KiB` -> `turn_target = 204 KiB < 256 KiB`, `request_target = 512 KiB`).
    let turn_target = hg_bundle_parallel::parallel_zlib_turn_target(819 * 1024, 4);
    let request_target = hg_bundle_parallel::parallel_zlib_turn_target(4 << 20, 4);
    let spike_report = hg_bundle_parallel::ZlibFlushReport {
      elapsed_ns: 500_000_000,
      plain_bytes: 200_000,
      wire_bytes: 60_000,
      used_parallel: false,
    };
    assert_eq!(
      hg_bundle_parallel::classify_zlib_wave_learn(spike_report, 4, turn_target, request_target),
      hg_bundle_parallel::ZlibWaveLearn::RatioOnly,
      "transient concurrent-clone spike on wide-room multi-worker host must classify RatioOnly"
    );
    let mut learner = CompressionLearner::default();
    let parallel_before = learner.effective_stats(Engine::Zlib, 4);
    learner.learn_engine_ratio_only(
      Engine::Zlib,
      4,
      spike_report.plain_bytes,
      spike_report.wire_bytes,
    );
    let parallel_after = learner.effective_stats(Engine::Zlib, 4);
    let before_rate = u128::from(parallel_before.encode_ns)
      .saturating_mul(u128::from(parallel_after.in_bytes.max(1)));
    let after_rate = u128::from(parallel_after.encode_ns)
      .saturating_mul(u128::from(parallel_before.in_bytes.max(1)));
    assert!(
      after_rate <= before_rate.saturating_add(u128::from(parallel_before.in_bytes.max(1))),
      "RatioOnly must preserve parallel encode_ns rate instead of poisoning with single-core 500ms"
    );
    // Incompressible waves under RatioOnly still learn ~1.0 ratio and pick Uncompressed.
    let mut incomp = CompressionLearner::default();
    incomp.learn_link((200_000_000, 2 << 20));
    incomp.learn_engine_ratio_only(Engine::Zlib, 4, 200_000, 200_200);
    assert_eq!(
      incomp
        .choose_for_workers(Media::V2, &[Engine::Zlib, Engine::Uncompressed], 4)
        .engine,
      Engine::Uncompressed,
      "RatioOnly on incompressible wave must still switch to Engine::Uncompressed"
    );
  }

  /// R4 P1 Blocker #1: `step_plain_turn` must grow `staging_cap` exponentially from retry `>= 1`
  /// on streaming `PastAdmission` refusals instead of stepping linearly by `+128 KiB` per pass,
  /// while keeping retry `0` at exact `needed_cap` so exact-size refusals never over-reserve.
  /// Do:
  /// 1. Drive `build_compressible_fixture(2, 4 << 20)` (two 4 MiB compressible revisions) at
  ///    `target = 128 KiB`, `turn_room = 8 MiB` via `drive_stateful_parallel_zlib_getbundle`.
  /// 2. Measure the single 4 MiB revision `step_plain_turn` pass count directly on an empty
  ///    `zstream` (`target = 128 KiB`, `turn_room = 8 MiB`).
  /// 3. Verify a hostile 4 MiB revision exceeding `turn_room = 2 MiB` refuses `500` in logarithmic
  ///    passes and retry `0` never doubles `needed_cap`.
  ///
  /// Expect: full 2-rev stream finishes in `<= 18` total `lend_held` calls (pre-fix `68`, post-fix
  /// `17`), a single 4 MiB revision takes `<= 8` passes (pre-fix `33`, post-fix `7`), and the
  /// hostile >`room` revision aborts in `<= 6` passes.
  #[test]
  fn r4_b1_step_plain_turn_exponential_past_admission_retry() {
    assert_eq!(
      super::next_plain_retry_cap(128 * 1024, 288 * 1024, 8 << 20, 0),
      288 * 1024,
      "retry 0 must use needed_cap directly without over-reserving"
    );
    assert_eq!(
      super::next_plain_retry_cap(256 * 1024, 384 * 1024, 8 << 20, 1),
      512 * 1024,
      "retry >= 1 must double staging_cap exponentially up to room"
    );

    let (two_rev, single_rev_passes, hostile_outcome) = run_on_bulk_pool(1, || async {
      let fx2 = build_compressible_fixture(2, 4 << 20);
      let two_rev =
        drive_stateful_parallel_zlib_getbundle(&fx2, Vec::new(), 8 << 20, 8 << 20, 0, 128 * 1024)
          .await;

      let fx1 = build_compressible_fixture(1, 4 << 20);
      let (mut ex, mut streamed, mut zstream) =
        advance_to_large_file_turn(&fx1, 8 << 20, 0, 128 * 1024).await;
      let mut sink = Vec::new();
      let _ = zstream.flush_plain(false, &mut sink).await.expect("flush");
      let before_single = ex.stores.lend_rooms.borrow().len();
      let _ = ex
        .step_plain_turn(&mut streamed, &mut zstream, 128 * 1024)
        .expect("single 4 MiB revision succeeds");
      let single_passes = ex
        .stores
        .lend_rooms
        .borrow()
        .len()
        .saturating_sub(before_single);

      let (mut hex, mut hstreamed, mut hzstream) =
        advance_to_large_file_turn(&fx1, 2 << 20, 0, 128 * 1024).await;
      let _ = hzstream.flush_plain(false, &mut sink).await.expect("flush");
      let before_hostile = hex.stores.lend_rooms.borrow().len();
      let hostile_res = hex.step_plain_turn(&mut hstreamed, &mut hzstream, 128 * 1024);
      let hostile_passes = hex
        .stores
        .lend_rooms
        .borrow()
        .len()
        .saturating_sub(before_hostile);
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      (two_rev, single_passes, (hostile_res, hostile_passes))
    });

    let (staged, lend_rooms) = two_rev.expect("two 4 MiB compressible revisions must succeed");
    assert!(
      staged >= 8 << 20,
      "must stream both 4 MiB revisions (staged={staged})"
    );
    assert!(
      lend_rooms.len() <= 18,
      "exponential retry must bound total lend_held passes for 2 x 4 MiB revs (expected <= 18, got {}; pre-fix 68)",
      lend_rooms.len()
    );
    assert!(
      single_rev_passes <= 8,
      "exponential retry must bound single 4 MiB revision passes to <= 8 (got {single_rev_passes}; pre-fix 33)"
    );
    assert_eq!(
      hostile_outcome.0,
      Err(super::Failed(
        slates_http::reply::Status::INTERNAL_SERVER_ERROR
      )),
      "chunk expanding past turn_room must refuse 500"
    );
    assert!(
      hostile_outcome.1 <= 6,
      "hostile 4 MiB chunk against 2 MiB room must abort in <= 6 passes (got {})",
      hostile_outcome.1
    );
  }

  /// R4 P3-1: `defer_budget_release` must check the full `(shard, generation)` owner token, not
  /// only the low 48-bit generation, so a `Send` `DecodedChunkBatch` minted on Shard 1
  /// (`generation == 1`) dropping while Shard 0 (`generation == 1`) is borrowed cannot poison
  /// Shard 0's `DEFERRED_BUDGET_RELEASE` slot and leak Shard 0's own deferred release.
  #[test]
  fn r4_p3_1_cross_shard_same_generation_deferred_drop_does_not_poison_slot() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (batch_tx, batch_rx) =
      std::sync::mpsc::sync_channel::<(slates_hg::serve::getbundle::DecodedChunkBatch, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let decoded =
          hg_bundle_parallel::decode_batch_with_workers(build_parallel_decode_test_batch(), 4)
            .await;
        let plain_len = u64::try_from(decoded.plain_bytes_len()).unwrap();
        let _ = batch_tx.send((decoded, plain_len));
      });
    });
    let (foreign_batch, plain_len) = batch_rx.recv().expect("shard 1 decoded batch");
    assert!(plain_len > 64 * 1024, "non-vacuity: decoded batch > 64 KiB");

    let (hand_tx, hand_rx) = std::sync::mpsc::sync_channel::<
      std::sync::mpsc::SyncSender<slates_hg::serve::getbundle::DecodedChunkBatch>,
    >(1);
    let (res_tx, res_rx) = std::sync::mpsc::sync_channel::<(u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 0, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let (in_tx, in_rx) =
          std::sync::mpsc::sync_channel::<slates_hg::serve::getbundle::DecodedChunkBatch>(1);
        let _ = hand_tx.send(in_tx);
        let foreign = loop {
          match in_rx.try_recv() {
            Ok(batch) => break batch,
            Err(std::sync::mpsc::TryRecvError::Empty) => slates_rt::futures::yield_now().await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("sender dropped"),
          }
        };
        let before = crate::state::with_state(|s| s.store.admittable()).expect("shard 0 state");
        let own_guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024).expect("shard 0 guard");
        crate::state::try_with_state(|_s| {
          drop(foreign);
          drop(own_guard);
        })
        .expect("borrowed drop on shard 0");
        hg_bundle_parallel::drain_deferred_budget_releases();
        let after = crate::state::with_state(|s| s.store.admittable()).expect("shard 0 state");
        let _ = res_tx.send((before, after));
      });
    });
    let in_tx = hand_rx.recv().expect("shard 0 ready for foreign batch");
    in_tx.send(foreign_batch).expect("deliver foreign batch");
    let (before, after) = res_rx.recv().expect("shard 0 check finished");
    crate::daemon::observe_at(&daemon, 1, move |state| {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes: plain_len });
    });
    assert_eq!(
      after, before,
      "cross-shard generation-1 DecodedChunkBatch drop must not poison shard 0 DEFERRED_BUDGET_RELEASE (before={before}, after={after})"
    );
  }

  /// R4 P3-2(a): dropping a live `ParallelBudgetGuard` and a budget-attached `DecodedChunkBatch`
  /// after `state::take()` (`StateAccess::Absent`) must never panic and must allow clean
  /// reinstallation of the shard state afterward.
  #[test]
  fn r4_p3_2a_dropping_guard_and_batch_while_absent_never_panics_and_reinstalls() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool, bool, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024).expect("reserve guard");
        let decoded =
          hg_bundle_parallel::decode_batch_with_workers(build_parallel_decode_test_batch(), 4)
            .await;
        let plain_len = u64::try_from(decoded.plain_bytes_len()).unwrap();
        let mut taken = crate::state::take().expect("take shard state");
        let saw_absent = matches!(
          crate::state::try_with_state(|_| ()),
          Err(crate::state::StateAccess::Absent)
        );
        let guard_panicked =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard))).is_err();
        let batch_panicked =
          std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(decoded))).is_err();
        taken.store.budget.release(slates_mem::budget::Reservation {
          bytes: (64 * 1024_u64).saturating_add(plain_len),
        });
        crate::state::install(taken);
        let before = crate::state::with_state(|s| s.store.admittable()).expect("reinstalled");
        let fresh =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(8 * 1024).expect("fresh reserve");
        drop(fresh);
        let after = crate::state::with_state(|s| s.store.admittable()).expect("reinstalled");
        let _ = tx.send((saw_absent, guard_panicked, batch_panicked, before, after));
      });
    });
    let (saw_absent, guard_panicked, batch_panicked, before, after) =
      rx.recv().expect("r4_p3_2a finished");
    assert!(saw_absent, "non-vacuity: state must be Absent after take()");
    assert!(!guard_panicked, "guard drop while Absent must never panic");
    assert!(!batch_panicked, "batch drop while Absent must never panic");
    assert_eq!(
      after, before,
      "reinstalled shard must reserve/release cleanly"
    );
  }

  /// R4 P3-2(b): holding a live `ParallelBudgetGuard` and a budget-attached `DecodedChunkBatch`
  /// inside thread-locals on (1) a live shard thread whose `ShardState` tears down on daemon
  /// shutdown thread exit, and (2) a spawned OS thread where `STATE` destroys BEFORE the holder
  /// (`LocalKey::try_with` -> `Err(AccessError)`), must complete cleanly with zero panics.
  #[test]
  fn r4_p3_2b_thread_exit_tls_teardown_drops_guard_and_batch_without_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SHARD_EXIT_DROPPED: AtomicBool = AtomicBool::new(false);
    static ACCESS_ERR_DROPPED: AtomicBool = AtomicBool::new(false);

    struct ShardExitHolder {
      guard: Option<hg_bundle_parallel::ParallelBudgetGuard>,
      batch: Option<slates_hg::serve::getbundle::DecodedChunkBatch>,
    }
    impl Drop for ShardExitHolder {
      fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.batch.take());
        SHARD_EXIT_DROPPED.store(true, Ordering::SeqCst);
      }
    }
    struct AccessErrorHolder {
      batch: Option<slates_hg::serve::getbundle::DecodedChunkBatch>,
    }
    impl Drop for AccessErrorHolder {
      fn drop(&mut self) {
        let destroyed = crate::state::state_tls_is_destroyed();
        drop(self.batch.take());
        let guard = hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024);
        drop(guard);
        hg_bundle_parallel::drain_deferred_budget_releases();
        if destroyed {
          ACCESS_ERR_DROPPED.store(true, Ordering::SeqCst);
        }
      }
    }
    std::thread_local! {
      static SHARD_TEARDOWN_HOLDER: core::cell::RefCell<Option<ShardExitHolder>> =
        const { core::cell::RefCell::new(None) };
      static SPAWNED_TEARDOWN_HOLDER: core::cell::RefCell<Option<AccessErrorHolder>> =
        const { core::cell::RefCell::new(None) };
    }

    SHARD_EXIT_DROPPED.store(false, Ordering::SeqCst);
    ACCESS_ERR_DROPPED.store(false, Ordering::SeqCst);
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) =
      std::sync::mpsc::sync_channel::<(slates_hg::serve::getbundle::DecodedChunkBatch, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(64 * 1024).expect("shard guard");
        let shard_batch =
          hg_bundle_parallel::decode_batch_with_workers(build_parallel_decode_test_batch(), 4)
            .await;
        let spawned_batch =
          hg_bundle_parallel::decode_batch_with_workers(build_parallel_decode_test_batch(), 4)
            .await;
        let spawned_len = u64::try_from(spawned_batch.plain_bytes_len()).unwrap();
        SHARD_TEARDOWN_HOLDER.with(|cell| {
          *cell.borrow_mut() = Some(ShardExitHolder {
            guard: Some(guard),
            batch: Some(shard_batch),
          });
        });
        let _ = tx.send((spawned_batch, spawned_len));
      });
    });
    let (spawned_batch, spawned_len) = rx.recv().expect("received live decoded batch");
    assert!(spawned_len > 0, "non-vacuity: spawned_batch > 0 bytes");

    let handle = std::thread::spawn(move || {
      // Touch SPAWNED_TEARDOWN_HOLDER BEFORE touching `state::STATE` so LIFO TLS teardown
      // destroys `STATE` first, forcing `STATE.try_with` -> `Err(AccessError)` inside Drop.
      SPAWNED_TEARDOWN_HOLDER.with(|cell| *cell.borrow_mut() = None);
      let _ = crate::state::try_with_state(|_| ());
      SPAWNED_TEARDOWN_HOLDER.with(|cell| {
        *cell.borrow_mut() = Some(AccessErrorHolder {
          batch: Some(spawned_batch),
        });
      });
    });
    handle
      .join()
      .expect("spawned thread TLS teardown must exit cleanly without panicking");
    drop(daemon);
    assert!(
      SHARD_EXIT_DROPPED.load(Ordering::SeqCst),
      "shard-thread TLS teardown must drop live ParallelBudgetGuard and DecodedChunkBatch cleanly"
    );
    assert!(
      ACCESS_ERR_DROPPED.load(Ordering::SeqCst),
      "post-STATE TLS teardown (AccessError) must drop live DecodedChunkBatch without panicking"
    );
  }

  /// Helper: advances a `StatefulHgStores` getbundle exchange past its initial changeset/manifest
  /// turn so the very next `step_plain` call (`taken == false`) lands directly on the large file
  /// revision while `zstream` already holds `pre_staged_bytes` from the earlier turn.
  async fn advance_to_large_file_turn(
    fixture: &Fixture,
    turn_room: u64,
    pre_staged_bytes: usize,
    target: usize,
  ) -> (
    HgExchange<StatefulHgStores<'_>>,
    Box<slates_hg::serve::http::Streamed>,
    hg_bundle_parallel::ParallelZlibStream,
  ) {
    let head_hex = encode_hex_node(&fixture.tip);
    let req = format!(
      "GET /r4-p3-3?cmd=getbundle HTTP/1.1\r\n\
       Host: localhost\r\n\
       X-HgProto-1: 0.1 0.2 comp=zlib\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&heads={head_hex}\r\n\r\n"
    );
    let head = parse_head(req.as_bytes());
    HG_COMPRESSION.with(|cell| {
      let mut learner = cell.borrow_mut();
      *learner = CompressionLearner::default();
      learner.learn_link((200_000_000, 2 << 20));
    });
    let stores = StatefulHgStores {
      inner: MockHgStores {
        fixture,
        flat_and_prefetch: true,
        turn_room,
      },
      bookmarks: Vec::new(),
      roots: Vec::new(),
      lend_rooms: core::cell::RefCell::new(Vec::new()),
    };
    let mut exchange = HgExchange::new(stores, (repo_record(), 1, None, false), &head, turn_room)
      .expect("new exchange");
    exchange
      .body_end(ClientGone::never())
      .await
      .expect("body_end");
    let Some(super::Made::Streamed(mut streamed)) = exchange.answered.take() else {
      panic!("expected Streamed");
    };
    let mut zstream = exchange
      .parallel_zlib
      .take()
      .expect("paced comp=zlib enables ParallelZlibStream");
    // Advance Turn 1 until the changegroup asks for the filelog chunk (`StoreWants`).
    exchange
      .fulfill_streamed_wants(&mut streamed, ClientGone::never())
      .await
      .expect("initial wants");
    let (more, hit) = exchange
      .step_plain_turn(&mut streamed, &mut zstream, target)
      .expect("turn 1 stages header+cl+mf and stops at StoreWants for file");
    assert!(more && !hit, "turn 1 must stop at StoreWants before file");
    assert!(
      slates_hg::render::StoreWants::wants(&*streamed).is_some(),
      "non-vacuity: streamed must now want the file chunk"
    );
    exchange
      .fulfill_streamed_wants(&mut streamed, ClientGone::never())
      .await
      .expect("file wants");
    if pre_staged_bytes > zstream.plain_len() {
      let add = pre_staged_bytes.saturating_sub(zstream.plain_len());
      zstream.plain_buf_mut().extend_from_slice(&vec![b'S'; add]);
      zstream.commit_staged().expect("commit pre-staged bytes");
    }
    (exchange, streamed, zstream)
  }

  /// R4 P3-3: when step 1 (`taken == false`) inside `step_plain_inside_lend` hits `PastAdmission`
  /// with `!zstream.is_empty() && capped_by_staging`, it must yield `Ok(true)` with
  /// `hit_admission = true` so `turn_parallel_zlib` flushes the already-staged bytes first instead
  /// of peaking `turn_start_plain + retry_cap > ShardBudget` into a spurious `503`.
  #[test]
  fn r4_p3_3_step_plain_turn_flushes_prior_staged_bytes_before_growing_on_past_admission() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) =
      std::sync::mpsc::sync_channel::<(Result<(bool, bool), super::Failed>, usize, usize)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let fx = build_compressible_fixture(1, 512 * 1024);
        let turn_room = 2 << 20;
        let target = 512 * 1024;
        let pre_staged = 400 * 1024;
        let (mut exchange, mut streamed, mut zstream) =
          advance_to_large_file_turn(&fx, turn_room, pre_staged, target).await;
        // Drain ShardBudget so 256 KiB remains free while `zstream` holds 400 KiB: enough for
        // `staging_cap = 128 KiB` on pass 1, NOT enough for growing `staging_cap` to `>= 512 KiB`
        // while `400 KiB` stays staged (before P3-3 this returns 503!).
        let drain_res = crate::state::with_state(|s| {
          let keep = 256 * 1024_u64;
          let drain = s.store.admittable().saturating_sub(keep);
          s.store.grow(drain).expect("drain shard budget")
        })
        .expect("shard state");
        let turn2 = exchange.step_plain_turn(&mut streamed, &mut zstream, target);
        crate::state::with_state(|s| s.store.budget.release(drain_res)).expect("release drain");
        let lend_after_turn2 = exchange.stores.lend_rooms.borrow().len();
        let mut total_staged = 0_usize;
        if let Ok((true, true)) = turn2 {
          let mut sink = Vec::new();
          let _ = zstream
            .flush_plain(false, &mut sink)
            .await
            .expect("flush prior staged");
          let mut more = true;
          for _ in 0..8_u32 {
            exchange
              .fulfill_streamed_wants(&mut streamed, ClientGone::never())
              .await
              .expect("next wants");
            let before = zstream.plain_len();
            let (m, h) = exchange
              .step_plain_turn(&mut streamed, &mut zstream, target)
              .expect("retry on empty zstream must succeed");
            total_staged = total_staged.saturating_add(zstream.plain_len().saturating_sub(before));
            more = m;
            if !more || zstream.plain_len() >= target || (h && !zstream.is_empty()) {
              let _ = zstream.flush_plain(!more, &mut sink).await.expect("flush");
            }
            if !more {
              break;
            }
          }
          assert!(!more, "must reach EOF after flushing prior staged bytes");
        }
        HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
        let _ = tx.send((turn2, lend_after_turn2, total_staged));
      });
    });
    let (turn2, _lend_after_turn2, total_staged) = rx.recv().expect("r4_p3_3 finished");
    assert_eq!(
      turn2,
      Ok((true, true)),
      "step 1 PastAdmission with prior staged bytes must yield (more=true, hit_admission=true) to flush first instead of 503"
    );
    assert!(
      total_staged >= 512 * 1024,
      "subsequent empty-zstream turn must stream the full 512 KiB file revision (staged={total_staged})"
    );
  }

  /// R4 P4-1: `ParallelZlibStream::settle_staging` must advance `charged_plain` by `pre_held`
  /// right after `staged_budget.absorb(&mut pre_guard)` and BEFORE `staged_budget.grow(short)?`,
  /// so a `grow` failure preserves `charged_plain == staged_budget.held()` and never double-charges
  /// `pre_held` on a subsequent `commit_staged()`.
  #[test]
  fn r4_p4_1_settle_staging_updates_charged_plain_before_grow_error() {
    let (daemon, _name, _repo_id) = start_r1_test_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, u64, u64, u64)>(1);
    crate::daemon::observe_at(&daemon, 1, move |_state| {
      let _ = slates_rt::futures::spawn_detached(async move {
        let before = crate::state::with_state(|s| s.store.admittable()).expect("state");
        let mut zstream = hg_bundle_parallel::ParallelZlibStream::new(1);
        zstream
          .plain_buf_mut()
          .extend_from_slice(&vec![b'Z'; 96 * 1024]);
        let pre_guard =
          hg_bundle_parallel::ParallelBudgetGuard::reserve(32 * 1024).expect("pre_guard 32 KiB");
        let drain_res = crate::state::with_state(|s| {
          let drain = s.store.admittable().saturating_sub(16 * 1024);
          s.store
            .grow(drain)
            .expect("drain budget below 64 KiB short")
        })
        .expect("state");
        let settle_failed = zstream.settle_staging(pre_guard).is_err();
        crate::state::with_state(|s| s.store.budget.release(drain_res)).expect("release drain");
        zstream.commit_staged().expect("commit remaining short");
        let after_commit = crate::state::with_state(|s| s.store.admittable()).expect("state");
        drop(zstream);
        let after_drop = crate::state::with_state(|s| s.store.admittable()).expect("state");
        let _ = tx.send((settle_failed, before, after_commit, after_drop));
      });
    });
    let (settle_failed, before, after_commit, after_drop) = rx.recv().expect("r4_p4_1 finished");
    assert!(
      settle_failed,
      "non-vacuity: settle_staging must fail when short=64 KiB exceeds remaining ShardBudget"
    );
    assert_eq!(
      before.saturating_sub(after_commit),
      96 * 1024,
      "charged budget after retry commit must equal exact 96 KiB staged (no 32 KiB double-charge)"
    );
    assert_eq!(
      after_drop, before,
      "dropping ParallelZlibStream must release exact ShardBudget"
    );
  }

  fn w13_2_b_deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut produced = 0usize;
    while produced < len {
      state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
      let chunk = state.to_le_bytes();
      let take = (len - produced).min(chunk.len());
      out.extend_from_slice(&chunk[..take]);
      produced += take;
    }
    out
  }

  /// Commit tuple passed to `hg_push::tests::history_of` when seeding store-backed repos.
  type HgSeedCommit = (
    &'static str,
    &'static str,
    &'static [u8],
    Option<usize>,
    &'static str,
  );

  /// Creates a store-backed Mercurial repository with `commit_count` multi-KiB file revisions and
  /// returns `(repo_record, tip_hex)`.
  async fn w13_2_b_seed_store_repo(name: &str, commit_count: usize) -> (RepositoryRecord, String) {
    let owner = Principal::Uid {
      host: HostId(0),
      uid: 1234,
    };
    let hg_id = crate::test_store::created(
      &owner,
      (
        name,
        slates_ipc::protocol::VcsTool::Mercurial,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "branch:default:0",
      ),
    )
    .await
    .0;
    let spec: Vec<HgSeedCommit> = (0..commit_count)
      .map(|idx| {
        let message: &'static str = Box::leak(format!("w13-2-b-rev-{idx:02}").into_boxed_str());
        let path: &'static str = Box::leak(format!("payload_{idx:02}.bin").into_boxed_str());
        let payload: &'static [u8] = Box::leak(
          w13_2_b_deterministic_bytes(16 * 1024 + idx * 173, 500 + idx as u64).into_boxed_slice(),
        );
        (message, path, payload, idx.checked_sub(1), "default")
      })
      .collect();
    let made = crate::repository::hg_push::tests::history_of(&spec);
    let indices: Vec<usize> = (0..commit_count).collect();
    let part = crate::repository::hg_push::tests::changegroup(&made, &indices);
    crate::repository::hg_push::tests::pushed_changegroup(hg_id, part).await;
    let tip_hex = crate::verbs::hex_of(&made[commit_count - 1].node);
    let record = crate::state::with_state(|state| {
      state
        .db
        .partition()
        .repositories()
        .repository(hg_id)
        .cloned()
    })
    .flatten()
    .expect("created Mercurial repository record");
    (record, tip_hex)
  }

  /// Drives `HgExchange::new(ServedViews, ...)` through `body_end` and `reply_into` to EOF.
  async fn w13_2_b_drive_reply_into(
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
  ) -> (Vec<u8>, bool) {
    let head = parse_head(raw_req);
    let epoch = super::hg_cache::current_epoch(record.id);
    let mut exchange = HgExchange::new(
      crate::vcs_store::hg_view::ServedViews,
      (record.clone(), epoch, None, false),
      &head,
      request_room,
    )
    .expect("HgExchange::new");
    exchange
      .body_end(ClientGone::never())
      .await
      .expect("body_end");
    let was_cached = matches!(exchange.answered, Some(super::Made::CachedBulk { .. }));
    let mut scratch = Vec::new();
    let mut out = Vec::new();
    loop {
      let more = exchange
        .reply_into(&mut scratch, ClientGone::never(), |chunk| {
          out.extend_from_slice(chunk);
        })
        .await
        .expect("reply_into");
      if !more {
        break;
      }
    }
    (out, was_cached)
  }

  /// W13.2-B end-to-end test (a + zero-copy `BulkRecorder::push_slab` + warm `BulkLease`):
  /// Do: seed a 10-commit (~160 KiB) Mercurial repository on a real store-backed shard, stream
  /// both `stream2` and `changegroup2` cold via `HgExchange::reply_into` (moving dense slabs
  /// zero-copy into `BulkRecorder::push_slab`), then replay both warm from `HG_BULK_CACHE` via
  /// `BulkLease::with_chunk_slice`.
  /// Expect: both non-vacuity counters `HG_VIEW_PARALLEL_READ_BYTES` > 0 and
  /// `HG_BULK_ZERO_COPY_SLABS` > 0 on cold streaming, and 100% byte-for-byte parity between cold
  /// streaming and warm `BulkLease` replay with zero additional store reads on warm hits.
  #[test]
  fn w13_2_b_hg_exchange_stream2_and_changegroup2_zero_copy_slab_and_warm_lease_oracle() {
    crate::test_store::run_on_stored_shard(|| async move {
      super::hg_cache::clear_local_for_test();
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      let (record, tip_hex) = w13_2_b_seed_store_repo("hg-w13-2-b-http", 10).await;
      let zero_hex = "0".repeat(40);
      let stream2_raw = format!(
        "GET /hg-w13-2-b-http?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={tip_hex}&stream=1\r\n\r\n"
      );
      let cg2_raw = format!(
        "GET /hg-w13-2-b-http?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&common={zero_hex}&heads={tip_hex}\r\n\r\n"
      );

      let par_before = crate::vcs_store::hg_view::hg_view_parallel_read_bytes();
      let zc_before = super::hg_cache::hg_bulk_zero_copy_slabs();

      let (cold_stream2, cached_s2_cold) =
        w13_2_b_drive_reply_into(&record, stream2_raw.as_bytes(), 1 << 20).await;
      let (cold_cg2, cached_cg_cold) =
        w13_2_b_drive_reply_into(&record, cg2_raw.as_bytes(), 1 << 20).await;

      let par_after_cold = crate::vcs_store::hg_view::hg_view_parallel_read_bytes();
      let zc_after_cold = super::hg_cache::hg_bulk_zero_copy_slabs();

      assert!(!cached_s2_cold, "first stream2 request must be a cold miss");
      assert!(
        !cached_cg_cold,
        "first changegroup2 request must be a cold miss"
      );
      assert!(
        cold_stream2.len() > 160_000,
        "non-vacuity: cold stream2 length ({})",
        cold_stream2.len()
      );
      assert!(
        cold_cg2.len() > 160_000,
        "non-vacuity: cold changegroup2 length ({})",
        cold_cg2.len()
      );
      assert!(
        par_after_cold > par_before,
        "non-vacuity: HG_VIEW_PARALLEL_READ_BYTES must advance during cold clones ({par_before} -> {par_after_cold})"
      );
      assert!(
        zc_after_cold > zc_before,
        "non-vacuity: HG_BULK_ZERO_COPY_SLABS must advance during reply_into streaming ({zc_before} -> {zc_after_cold})"
      );

      let (warm_stream2, cached_s2_warm) =
        w13_2_b_drive_reply_into(&record, stream2_raw.as_bytes(), 1 << 20).await;
      let (warm_cg2, cached_cg_warm) =
        w13_2_b_drive_reply_into(&record, cg2_raw.as_bytes(), 1 << 20).await;
      let par_after_warm = crate::vcs_store::hg_view::hg_view_parallel_read_bytes();

      assert!(
        cached_s2_warm,
        "second stream2 request must hit HG_BULK_CACHE"
      );
      assert!(
        cached_cg_warm,
        "second changegroup2 request must hit HG_BULK_CACHE"
      );
      assert_eq!(
        warm_stream2, cold_stream2,
        "warm BulkLease stream2 replay must equal cold streamed bytes byte-for-byte"
      );
      assert_eq!(
        warm_cg2, cold_cg2,
        "warm BulkLease changegroup2 replay must equal cold streamed bytes byte-for-byte"
      );
      assert_eq!(
        par_after_warm, par_after_cold,
        "warm BulkLease hits must perform zero additional parallel store reads"
      );
      super::hg_cache::clear_local_for_test();
    });
  }

  /// Drives `exchange` until at least one zero-copy slab is recorded before EOF (`more == true`).
  async fn w13_2_b_drive_until_zero_copy_slab(
    exchange: &mut HgExchange<crate::vcs_store::hg_view::ServedViews>,
    server: &slates_rt::tcp::TcpStream,
    scratch: &mut Vec<u8>,
    zc_before: u64,
  ) {
    let mut partial_emitted = 0usize;
    loop {
      let more = exchange
        .reply_into(scratch, ClientGone::watching(server), |chunk| {
          partial_emitted += chunk.len();
        })
        .await
        .expect("pre-disconnect turn");
      let recorded = super::hg_cache::bulk_recording_bytes_for_test() > 0
        && super::hg_cache::hg_bulk_zero_copy_slabs() > zc_before;
      if more && recorded {
        return;
      }
      assert!(
        more,
        "non-vacuity: stream must record at least one zero-copy slab before EOF (emitted={partial_emitted})"
      );
    }
  }

  /// Drives `exchange` after peer close until `ClientGone` aborts with `Err(Failed(503))`.
  async fn w13_2_b_drive_until_client_gone(
    exchange: &mut HgExchange<crate::vcs_store::hg_view::ServedViews>,
    server: &slates_rt::tcp::TcpStream,
    scratch: &mut Vec<u8>,
  ) -> Result<bool, super::Failed> {
    loop {
      match exchange
        .reply_into(scratch, ClientGone::watching(server), |_| {})
        .await
      {
        Err(err) => return Err(err),
        Ok(true) => slates_rt::futures::yield_now().await,
        Ok(false) => return Ok(false),
      }
    }
  }

  /// Waits non-blockingly on the D-9 timing wheel for cancelled `BulkPool` helpers to reclaim
  /// `ShardBudget::committed()` down to `target`.
  async fn w13_2_b_wait_for_budget_settle(target: u64) {
    for _ in 0..200_u32 {
      let _ = crate::vcs_store::parallel_read::reclaim_settled_cancellations();
      let current = crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
      if current == target {
        return;
      }
      slates_rt::futures::sleep(1_000_000)
        .await
        .expect("timing-wheel sleep");
    }
  }

  /// Executes one mid-stream `ClientGone` abort cycle over loopback TCP and returns
  /// `(committed_baseline, committed_after_abort)`.
  async fn w13_2_b_run_client_gone_cycle(
    listener: &slates_rt::tcp::TcpListener,
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
  ) -> (u64, u64) {
    let addr = listener.local_addr().expect("listener addr");
    let client = std::net::TcpStream::connect(addr).expect("client connect");
    let server = listener.accept().await.expect("server accept");
    let _ = crate::vcs_store::parallel_read::reclaim_settled_cancellations();
    let baseline = crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
    let zc_before = super::hg_cache::hg_bulk_zero_copy_slabs();
    let head = parse_head(raw_req);
    let epoch = super::hg_cache::current_epoch(record.id);
    let mut exchange = HgExchange::new(
      crate::vcs_store::hg_view::ServedViews,
      (record.clone(), epoch, None, false),
      &head,
      request_room,
    )
    .expect("HgExchange::new");
    exchange
      .body_end(ClientGone::watching(&server))
      .await
      .expect("body_end");
    let mut scratch = Vec::new();
    w13_2_b_drive_until_zero_copy_slab(&mut exchange, &server, &mut scratch, zc_before).await;
    let committed_mid =
      crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
    assert!(
      committed_mid > baseline,
      "non-vacuity: ShardBudget committed must rise while BulkRecorder holds slabs ({baseline} -> {committed_mid})"
    );
    drop(client);
    let abort_result = w13_2_b_drive_until_client_gone(&mut exchange, &server, &mut scratch).await;
    assert!(
      matches!(
        abort_result,
        Err(super::Failed(super::Status::SERVICE_UNAVAILABLE))
      ),
      "mid-stream ClientGone must abort with Failed(503), got {abort_result:?}"
    );
    drop(exchange);
    w13_2_b_wait_for_budget_settle(baseline).await;
    let after = crate::state::with_state(|s| s.store.budget.committed()).expect("shard state");
    (baseline, after)
  }

  /// W13.2-B test (e): mid-stream `ClientGone` abort discards partial `BulkRecorder` slabs without
  /// poisoning `HG_BULK_CACHE` or leaking `ShardBudget`.
  /// Do: seed a multi-turn 16-commit (~290 KiB) repository, start a cold `stream2` `HgExchange`
  /// watching a live loopback TCP socket with `request_room = PIECE_BYTES`, run turns until at
  /// least one zero-copy slab is recorded in `BulkRecorder` while `more == true`, then drop the
  /// client TCP peer and drive the next `reply_into` turn.
  /// Expect: `reply_into` aborts cleanly with `Err(Failed(503))`, `HG_BULK_CACHE` has no partial
  /// entry (`bulk_used_bytes_for_test() == 0`, `bulk_recording_bytes_for_test() == 0`),
  /// `ShardBudget::committed()` returns strictly to its pre-request baseline after cancelled
  /// prefetch helpers settle, and a fresh follow-up `HgExchange` completes cleanly and populates a
  /// byte-exact warm `BulkLease`.
  #[test]
  fn w13_2_b_mid_stream_client_gone_discards_partial_bulk_slabs_and_restores_shard_budget() {
    crate::test_store::run_on_stored_shard(|| async move {
      super::hg_cache::clear_local_for_test();
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      let (record, tip_hex) = w13_2_b_seed_store_repo("hg-w13-2-b-gone", 16).await;
      for _ in 0..32_u32 {
        slates_rt::futures::yield_now().await;
      }
      super::hg_cache::clear_local_for_test();
      let stream2_raw = format!(
        "GET /hg-w13-2-b-gone?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={tip_hex}&stream=1\r\n\r\n"
      );
      let listener = slates_rt::tcp::TcpListener::bind(
        std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0),
        8,
      )
      .expect("bind loopback");
      let room = u64::try_from(slates_store::store::PIECE_BYTES).unwrap();

      let (baseline1, after1) =
        w13_2_b_run_client_gone_cycle(&listener, &record, stream2_raw.as_bytes(), room).await;
      assert_eq!(
        super::hg_cache::bulk_recording_bytes_for_test(),
        0,
        "aborted BulkRecorder must drop all partial recording bytes"
      );
      assert_eq!(
        super::hg_cache::bulk_used_bytes_for_test(),
        0,
        "aborted stream must never poison HG_BULK_CACHE with a partial entry"
      );
      assert!(
        after1 <= baseline1,
        "ShardBudget::committed must never leak after ClientGone abort (baseline={baseline1}, after={after1})"
      );

      let (baseline2, after2) =
        w13_2_b_run_client_gone_cycle(&listener, &record, stream2_raw.as_bytes(), room).await;
      assert_eq!(
        after2, baseline2,
        "settled ClientGone cycle2 must restore exact ShardBudget::committed (zero leak, zero over-release)"
      );

      let (fresh_bytes, fresh_was_cached) =
        w13_2_b_drive_reply_into(&record, stream2_raw.as_bytes(), 1 << 20).await;
      assert!(
        !fresh_was_cached,
        "follow-up request after mid-stream abort must be a cold miss (cache not poisoned)"
      );
      assert!(
        super::hg_cache::bulk_used_bytes_for_test() > 0,
        "completed follow-up stream must commit into HG_BULK_CACHE"
      );
      let (warm_bytes, warm_was_cached) =
        w13_2_b_drive_reply_into(&record, stream2_raw.as_bytes(), 1 << 20).await;
      assert!(warm_was_cached, "subsequent request must hit HG_BULK_CACHE");
      assert_eq!(
        warm_bytes, fresh_bytes,
        "warm replay after recovery must match clean cold stream byte-for-byte"
      );
      super::hg_cache::clear_local_for_test();
    });
  }

  /// Drives an uncapped cold stream via `reply_into` and asserts tight cached RSS (no `1 MiB`
  /// stranded `slabs[0]` and no `1.95x` decimal-growth bloat), returning `(cold_bytes, max_slack)`.
  async fn assert_cold_cached_rss_is_tight(
    label: &str,
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
  ) -> (Vec<u8>, usize) {
    super::hg_cache::clear_local_for_test();
    super::hg_cache::set_bulk_cap_for_test(None);
    let zc_before = super::hg_cache::hg_bulk_zero_copy_slabs();
    let (cold, was_cached) = w13_2_b_drive_reply_into(record, raw_req, request_room).await;
    assert!(!was_cached, "{label}: first clone must be a cold miss");
    assert!(
      cold.len() > 160_000,
      "{label}: non-vacuity payload length ({})",
      cold.len()
    );
    assert!(
      super::hg_cache::hg_bulk_zero_copy_slabs() > zc_before,
      "{label}: cold reply_into must move at least one dense slab zero-copy"
    );
    let used = super::hg_cache::bulk_used_bytes_for_test();
    let max_slack = super::hg_cache::slab_slack_bytes(cold.len()).saturating_mul(2);
    assert!(
      (cold.len()..=cold.len().saturating_add(max_slack)).contains(&used),
      "{label}: cached bulk_used_bytes ({used}) must stay tight around payload len ({}) + slack ({max_slack}) (no 1 MiB slabs[0] stranding or 1.95x bloat)",
      cold.len()
    );
    (cold, max_slack)
  }

  /// Asserts a cold stream admits cleanly under `tight_cap` and records bounded `bulk_used_bytes`.
  async fn assert_tight_cap_admits_cold(
    label: &str,
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
    expected: &[u8],
    tight_cap: usize,
  ) {
    super::hg_cache::clear_local_for_test();
    super::hg_cache::set_bulk_cap_for_test(Some(tight_cap));
    let (tight_cold, tight_was_cached) =
      w13_2_b_drive_reply_into(record, raw_req, request_room).await;
    assert!(!tight_was_cached, "{label}: tight-cap first clone is cold");
    assert_eq!(tight_cold, expected);
    let tight_used = super::hg_cache::bulk_used_bytes_for_test();
    assert!(
      (expected.len()..=tight_cap).contains(&tight_used),
      "{label}: repo near bulk_cache_cap_bytes must admit cleanly (used={tight_used}, cap={tight_cap})"
    );
  }

  /// Asserts a follow-up request under the active tight cap hits `HG_BULK_CACHE` byte-identically.
  async fn assert_tight_cap_replays_warm(
    label: &str,
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
    expected: &[u8],
  ) {
    let (tight_warm, tight_warm_cached) =
      w13_2_b_drive_reply_into(record, raw_req, request_room).await;
    assert!(
      tight_warm_cached,
      "{label}: follow-up clone under tight cap must hit HG_BULK_CACHE"
    );
    assert_eq!(tight_warm, expected);
  }

  /// Helper asserting cold streaming via `reply_into` caches tight RSS (no `1 MiB` stranded
  /// `slabs[0]` and no `1.95x` decimal-growth bloat) and admits cleanly under a tight cap just
  /// above payload size.
  async fn assert_tight_cached_rss_and_cap_admission(
    label: &str,
    record: &RepositoryRecord,
    raw_req: &[u8],
    request_room: u64,
  ) {
    let (cold, max_slack) =
      assert_cold_cached_rss_is_tight(label, record, raw_req, request_room).await;
    // Tight bulk cache cap just above payload length (~108%–112%, far below 1.95x and payload+1MiB).
    let tight_cap = cold.len().saturating_add(max_slack);
    assert_tight_cap_admits_cold(label, record, raw_req, request_room, &cold, tight_cap).await;
    assert_tight_cap_replays_warm(label, record, raw_req, request_room, &cold).await;
    super::hg_cache::set_bulk_cap_for_test(None);
    super::hg_cache::clear_local_for_test();
  }

  /// W13.2-B R1 (`record_owned_slab` / `take_stream_slab` tight cached RSS & tight-cap admission):
  /// Do: (1) verify `take_stream_slab` drops oversized keep-alive `scratch` on recording streams,
  /// reuses right-sized `scratch` with zero allocation, and reserves `0` when `target == 0`
  /// (`ParallelZlibStream`); (2) seed a 12-commit (~200 KiB) store-backed repo and drive cold
  /// `stream2`, `stream_out`, and `changegroup2` via `HgExchange::reply_into` with both multi-turn
  /// (`128 KiB`) and single-window (`1 MiB`) request rooms.
  /// Expect: `bulk_used_bytes_for_test()` stays tight (`<= payload + 2 * slab_slack_bytes`, zero
  /// `1 MiB` stranded `slabs[0]` and zero `1.95x` decimal-growth bloat), and all three endpoints
  /// admit cleanly and serve byte-exact warm hits under a tight cap just above payload size.
  #[test]
  fn w13_2_b_r1_cold_stream2_stream_out_and_changegroup2_cached_rss_stays_tight_under_tight_cap() {
    // Verify oversized keep-alive `scratch` drop, exact reuse, and `target == 0` zlib sizing.
    let mut oversized = Vec::with_capacity(2 << 20);
    let exact_slab = super::hg_stream_parallel::take_stream_slab(&mut oversized, Some(128 * 1024));
    assert_eq!(
      oversized.capacity(),
      0,
      "oversized keep-alive scratch must be dropped on recording streams"
    );
    assert!(
      exact_slab.capacity() >= 128 * 1024 && exact_slab.capacity() <= 144 * 1024,
      "exact binary target reservation must avoid 2x bloat (cap={})",
      exact_slab.capacity()
    );
    let mut reusable = exact_slab;
    let reusable_ptr = reusable.as_ptr();
    let reused = super::hg_stream_parallel::take_stream_slab(&mut reusable, Some(128 * 1024));
    assert_eq!(
      reused.as_ptr(),
      reusable_ptr,
      "right-sized scratch within [target, target + slack] must be reused zero-alloc"
    );
    let mut zlib_scratch = reused;
    let zlib_slab = super::hg_stream_parallel::take_stream_slab(&mut zlib_scratch, Some(0));
    assert_eq!(zlib_scratch.capacity(), 0);
    assert_eq!(
      zlib_slab.capacity(),
      0,
      "ParallelZlibStream target=0 must start with 0 capacity"
    );

    crate::test_store::run_on_stored_shard(|| async move {
      super::hg_cache::clear_local_for_test();
      HG_COMPRESSION.with(|cell| *cell.borrow_mut() = CompressionLearner::default());
      let (record, tip_hex) = w13_2_b_seed_store_repo("hg-w13-2-b-tight-rss", 12).await;
      let zero_hex = "0".repeat(40);
      let stream2_raw = format!(
        "GET /hg-w13-2-b-tight-rss?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={tip_hex}&stream=1\r\n\r\n"
      );
      let stream_out_raw = "GET /hg-w13-2-b-tight-rss?cmd=stream_out HTTP/1.1\r\n\
         Host: localhost\r\n\r\n";
      let cg2_raw = format!(
        "GET /hg-w13-2-b-tight-rss?cmd=getbundle HTTP/1.1\r\n\
         Host: localhost\r\n\
         X-HgProto-1: 0.1 0.2 comp=none\r\n\
         X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&common={zero_hex}&heads={tip_hex}\r\n\r\n"
      );

      for room in [128 * 1024_u64, 1 << 20] {
        assert_tight_cached_rss_and_cap_admission("stream2", &record, stream2_raw.as_bytes(), room)
          .await;
        assert_tight_cached_rss_and_cap_admission(
          "stream_out",
          &record,
          stream_out_raw.as_bytes(),
          room,
        )
        .await;
        assert_tight_cached_rss_and_cap_admission("cg2", &record, cg2_raw.as_bytes(), room).await;
      }
    });
  }
}

#[cfg(test)]
mod owned_push_tests {
  use slates_db::HostId;
  use slates_db::catalog::{Principal, RepositoryId, RepositoryRecord};
  use slates_hg::bundle2::{Bundle2, Event, Param, Part};
  use slates_hg::changegroup::{Changegroup, Version};
  use slates_hg::compression::{Engine, compress_bundle};
  use slates_hg::push::Outcome;
  use slates_hg::push::check::HeadsArgument;
  use slates_hg::serve::Repository;
  use slates_hg::{Admission, Node, http as hg_wire};
  use slates_http::head::{HeadReader, Progress};

  use super::{ClientGone, Exchange, HgExchange, HgStores, PAST_ROOM};
  use crate::repository::hg_push::tests::{
    Commit, Made, changegroup, edited, history_of, pushed_changegroup,
  };
  use crate::vcs_share::{Bound, Live};
  use crate::vcs_store::hg_view::{
    PULL_MANIFEST_DELTA_HITS, PULL_NEW_ONLY_HELD_CALLS, PUSH_OWNED_BODY_BYTES, ServedViews,
  };

  /// Shape: the bytes of a file an edit rewrites whole: a changegroup of several edits outweighs its tip's tree.
  const LONG: usize = 16 * 1024;

  /// Shape: the history pushed: two changesets, one of them long.
  const COMMITS: [Commit; 2] = [
    ("first", "a", b"a\n", None, "default"),
    ("second", "long", &[b'l'; LONG], Some(0), "default"),
  ];

  /// Shape: the bytes of each chunk of the changegroup's part: many chunks, and none a divisor of a split read.
  const CHUNK_BYTES: usize = 1000;

  /// Shape: room enough for any request here.
  const ROOM: u64 = 1 << 24;

  /// Shape: `heads=force`, its value in hexadecimal as 7.2 sends it.
  const FORCED: &str = "heads=666f726365";

  /// Shape: a `heads` argument naming a head no repository here has.
  const RACED: &str = "heads=1111111111111111111111111111111111111111";

  fn owner() -> Principal {
    Principal::Uid {
      host: HostId(0),
      uid: 1234,
    }
  }

  /// `made` whole as a push's bundle, its changegroup's length, and its tip.
  fn bundled(made: &[Made]) -> (Vec<u8>, u64, Node) {
    let every: Vec<usize> = (0..made.len()).collect();
    let payload = changegroup(made, &every).payload;
    let version = Param {
      key: b"version",
      value: b"03",
    };
    let part = Part {
      kind: b"CHANGEGROUP",
      id: 0,
      params: vec![version],
      mandatory_params: 1,
      depth: 0,
    };
    let chunks = payload.chunks(CHUNK_BYTES).map(Event::Chunk);
    let events = core::iter::once(Event::Open(0))
      .chain(chunks)
      .chain([Event::Close]);
    let bundle = Bundle2 {
      params: Vec::new(),
      parts: vec![part],
      events: events.collect(),
    };
    let mut out = Vec::new();
    bundle.encode(&mut out).unwrap();
    let tip = made[made.len() - 1].node;
    (out, u64::try_from(payload.len()).unwrap(), tip)
  }

  /// A file rewritten whole by each of seven changesets after its first.
  fn rewritten() -> Vec<Made> {
    let text = |at: u8| vec![b'a' + at; LONG];
    let first: &'static [u8] = text(0).leak();
    let mut made = history_of(&[("first", "long", first, None, "default")]);
    for at in 1..8 {
      let edit = edited(
        &made,
        made.len() - 1,
        ("long", &text(at), &text(at - 1)),
        "an edit",
      );
      made.push(edit);
    }
    made
  }

  /// An empty Mercurial repository `name`, made on this shard.
  async fn empty(name: &str) -> RepositoryRecord {
    let asked = (
      name,
      slates_ipc::protocol::VcsTool::Mercurial,
      slates_ipc::protocol::ObjectFormat::Sha1,
      "branch:default:0",
    );
    let id = crate::test_store::created(&owner(), asked).await.0;
    crate::state::with_state(|state| state.db.partition().repositories().repository(id).cloned())
      .flatten()
      .unwrap()
  }

  /// Whether repository `id` serves the changeset `node`.
  fn serves(id: RepositoryId, node: &Node) -> bool {
    ServedViews
      .lend(id, &mut Admission::new(ROOM), |view, _| {
        view.rev(node).is_some()
      })
      .unwrap()
  }

  /// What this shard has counted under `name`.
  fn counted(name: &str) -> u64 {
    crate::state::with_state(|state| state.refusals.get(name).copied())
      .flatten()
      .unwrap_or(0)
  }

  /// `body` posted to `record`'s `unbundle` with the header lines `fields`, read `run` bytes at a time within `room`: the
  /// answer's media type and its bytes.
  async fn posted(
    record: &RepositoryRecord,
    (fields, body): (&str, &[u8]),
    (run, room): (usize, u64),
  ) -> (Vec<u8>, Vec<u8>) {
    let raw = format!(
      "POST /{}?cmd=unbundle HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n{fields}\r\n",
      record.name,
      body.len()
    );
    let mut parsing = slates_http::Admission::new(ROOM);
    let mut reader = HeadReader::new();
    let Progress::Complete { value: head, .. } = reader.read(raw.as_bytes(), &mut parsing).unwrap()
    else {
      panic!("a whole head");
    };
    let pushing = (record.clone(), 1, Some(owner()), false);
    let mut exchange = HgExchange::new(ServedViews, pushing, &head, room).unwrap();
    for piece in body.chunks(run) {
      exchange.body(piece).await.unwrap();
    }
    // The exchange's future holds a whole push's state: kept off the shard's stack, as deep here as a connection's.
    Box::pin(exchange.body_end(ClientGone::never()))
      .await
      .unwrap();
    let media_type = exchange.reply_fields().await.unwrap()[0].1.clone();
    let mut answer = Vec::new();
    while exchange
      .reply(&mut answer, ClientGone::never())
      .await
      .unwrap()
    {}
    (media_type, answer)
  }

  /// Each way a client says where its arguments are: pushed, its body split at every size of `runs`, the history lands
  /// or the arguments are refused and nothing does, as `lands` says; and each landing took the changegroup, all of it,
  /// out of the body.
  async fn assert_arguments_are_placed(
    (which, fields, front, lands): (&str, &str, &str, bool),
    (bundle, payload, tip): (&[u8], u64, &Node),
  ) {
    let body = [front.as_bytes(), bundle].concat();
    for run in [7, 4096, body.len()] {
      let record = empty(&format!("{which}-{run}")).await;
      let before = counted(PUSH_OWNED_BODY_BYTES);
      let (media_type, answer) = posted(&record, (fields, &body), (run, ROOM)).await;
      let said = String::from_utf8_lossy(&answer).into_owned();
      let refused = media_type == hg_wire::MEDIA_TYPE_ERROR;
      assert_eq!(refused, !lands, "{which}: {said}");
      assert_eq!(serves(record.id, tip), lands, "{which}: {said}");
      let taken = if lands { payload } else { 0 };
      assert_eq!(counted(PUSH_OWNED_BODY_BYTES) - before, taken, "{which}");
    }
  }

  /// `bundle` behind `arguments`, as a client that sends its arguments in its body posts them, and the header line that
  /// says so.
  fn behind(arguments: &str, bundle: &[u8]) -> (String, Vec<u8>) {
    let fields = format!("X-HgArgs-Post: {}\r\n", arguments.len());
    (fields, [arguments.as_bytes(), bundle].concat())
  }

  /// A raced `heads` argument is answered before the bundle is read, whatever the bundle is.
  async fn assert_a_race_is_judged_before_the_bundle(bundle: &[u8]) {
    let record = empty("raced").await;
    let mut answers = Vec::new();
    for (arguments, sent) in [
      (RACED, bundle),
      (RACED, b"no bundle"),
      (FORCED, b"no bundle"),
    ] {
      let (fields, body) = behind(arguments, sent);
      answers.push(posted(&record, (&fields, &body), (4096, ROOM)).await);
    }
    assert_eq!(answers[1], answers[0], "judged before the bundle is read");
    assert_ne!(answers[1], answers[2], "a bundle read is refused as none");
  }

  /// The room [`posted`]'s request takes before its body: its query and its one Mercurial header, `fields`.
  fn held_before_the_body(fields: &str) -> usize {
    let (name, value) = fields.trim_end().split_once(": ").unwrap();
    "cmd=unbundle".len() + name.len() + value.len()
  }

  /// Whether `answer` is one Mercurial reads a push's refusal in, saying `words`.
  fn refuses_in((media_type, answer): &(Vec<u8>, Vec<u8>), words: &[u8]) -> bool {
    *media_type == hg_wire::MEDIA_TYPE_V1 && answer.windows(words.len()).any(|said| said == words)
  }

  /// A push past its room is answered in slates' words as Mercurial reads a refusal, never as an error of the
  /// transport's: where its first pieces leave room over, and where they leave not a byte.
  async fn assert_past_its_room_in_mercurials_words(bundle: &[u8], tip: &Node) {
    const PIECE: usize = 4096;
    let (fields, body) = behind(FORCED, bundle);
    let filled = held_before_the_body(&fields) + 2 * PIECE;
    assert!(body.len() > 2 * PIECE, "a piece past the room");
    for room in [bundle.len() / 2, filled] {
      let record = empty(&format!("past-room-{room}")).await;
      let room = u64::try_from(room).unwrap();
      let answer = posted(&record, (&fields, &body), (PIECE, room)).await;
      assert!(refuses_in(&answer, PAST_ROOM), "{room}: {answer:?}");
      assert!(!serves(record.id, tip));
    }
  }

  /// A body that is all arguments carries no bundle, and is refused as 7.2 refuses an empty one.
  async fn assert_arguments_alone_bring_no_bundle() {
    let record = empty("arguments-alone").await;
    let (fields, body) = behind(FORCED, b"");
    let answer = posted(&record, (&fields, &body), (7, ROOM)).await;
    let ended = b"stream ended unexpectedly (got 0 bytes, expected 4)";
    assert!(refuses_in(&answer, ended), "{answer:?}");
  }

  /// Every push of `bundles` whose body leaves its room few bytes is refused in `words`, nothing of it landed.
  async fn assert_refused_within(bundles: &[(&str, Vec<u8>)], words: &[u8], tip: &Node) {
    /// Shape: the bytes left: enough to read the `heads` argument in, too few for the list of the bundle's chunks.
    const SPARE: usize = 256;
    for (which, bundle) in bundles {
      let record = empty(&format!("bound-{which}")).await;
      let (fields, body) = behind(FORCED, bundle);
      let room = held_before_the_body(&fields) + body.len() + SPARE;
      let within = (4096, u64::try_from(room).unwrap());
      let answer = posted(&record, (&fields, &body), within).await;
      let said = String::from_utf8_lossy(&answer.1).into_owned();
      assert!(refuses_in(&answer, words), "{which}: {said}");
      assert!(!serves(record.id, tip), "{which}");
    }
  }

  /// Every push of `bundles` lands where its room is more than it needs.
  async fn assert_landed_with_room(bundles: &[(&str, Vec<u8>)], tip: &Node) {
    for (which, bundle) in bundles {
      let record = empty(&format!("retried-{which}")).await;
      let (fields, body) = behind(FORCED, bundle);
      posted(&record, (&fields, &body), (4096, ROOM)).await;
      assert!(serves(record.id, tip), "{which}");
    }
  }

  /// [`COMMITS`] as a push's bundle, plain and compressed as 7.2's client compresses one, by each engine's name; and its
  /// tip.
  fn bundles_of_each_engine() -> (Vec<(&'static str, Vec<u8>)>, Node) {
    let (plain, _, tip) = bundled(&history_of(&COMMITS));
    let compressed = |engine: Engine| {
      let mut out = Vec::new();
      let level = (*engine.levels().start()).max(1);
      compress_bundle(&plain, engine, level, &mut out).unwrap();
      out
    };
    let (zstd, zlib) = (compressed(Engine::Zstd), compressed(Engine::Zlib));
    (vec![("plain", plain), ("zstd", zstd), ("zlib", zlib)], tip)
  }

  /// What bounds the room of repository `id` now.
  fn bound_of(id: RepositoryId) -> Bound {
    crate::state::with_state(|state| crate::vcs_share::room(state, id).bound).unwrap()
  }

  /// A-724, A-997 (the review of 2026-12-10, P2). Do: on a daemon's shard, while another repository's push is under way,
  /// push a history over HTTP, plain and compressed by zstd and by zlib, in a room its body all but fills, so the bundle
  /// is past it once read; then, the other push ended, the same bundles with room. Expect: each refused in
  /// 7.2's `pusherr` naming the repository's share and that a retry may pass, nothing landed; and each landed after.
  #[test]
  fn an_http_push_past_its_share_is_refused_retryably_however_it_is_compressed() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (bundles, tip) = bundles_of_each_engine();
      let other = empty("pushed-meanwhile").await;
      let pushing = Live::begin(other.id);
      let toy = empty("bound").await;
      assert!(matches!(bound_of(toy.id), Bound::Share { .. }));
      assert_refused_within(&bundles, b"while other repositories push: retry once", &tip).await;
      drop(pushing);
      assert_landed_with_room(&bundles, &tip).await;
    });
  }

  /// A-724, A-997 (the review of 2026-12-10, P2). Do: the same pushes to a repository alone on a shard whose partition's
  /// snapshot has less room than the shard's memory. Expect: each refused in 7.2's `pusherr` naming the snapshot's room
  /// and that a retry may pass once it is laid out larger, nothing landed.
  #[test]
  fn an_http_push_past_its_snapshots_room_is_refused_retryably_however_it_is_compressed() {
    crate::git_push::tests::on_stored_shard_configured_awaited(
      ["beside"],
      |config| {
        // As `vcs_share`'s own test of the bound shrinks it: below the shard's admittable room.
        config.geometry.snapshot_bytes = config.geometry.page.saturating_mul(1 << 8);
      },
      |_| async move {
        let (bundles, tip) = bundles_of_each_engine();
        let toy = empty("bound").await;
        assert!(matches!(bound_of(toy.id), Bound::Snapshot { .. }));
        assert_refused_within(&bundles, b"its partition's snapshot had", &tip).await;
      },
    );
  }

  /// A-997. Do: push a history over HTTP, and each time the push waits, as when its client may go away and it be given
  /// up, ask the thread what it took out of bodies and has not counted. Expect: nothing, ever, so a push given up leaves
  /// no bytes to the next one's count; and the push counted whole.
  #[test]
  fn a_push_leaves_no_uncounted_bytes_wherever_it_waits() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (bundle, payload, tip) = bundled(&history_of(&COMMITS));
      let record = empty("given-up").await;
      let before = counted(PUSH_OWNED_BODY_BYTES);
      let (fields, body) = behind(FORCED, &bundle);
      let mut pushing = Box::pin(posted(&record, (&fields, &body), (4096, ROOM)));
      core::future::poll_fn(|context| {
        let polled = pushing.as_mut().poll(context);
        assert_eq!(slates_hg::push::take_owned_body_bytes(), 0);
        polled
      })
      .await;
      assert!(serves(record.id, &tip));
      assert_eq!(counted(PUSH_OWNED_BODY_BYTES) - before, payload);
    });
  }

  /// A file's rewrites pushed in a room their body fills but for half of it again: landed over HTTP, and refused of a
  /// pusher that keeps its bundle, which has to hold the changegroup twice.
  async fn assert_landed_without_a_second_copy() {
    let (bundle, _, tip) = bundled(&rewritten());
    let (bundle, tip) = (&bundle[..], &tip);
    let half = u64::try_from(bundle.len() / 2).unwrap();
    let fields = format!("X-HgArg-1: {FORCED}\r\n");
    let record = empty("tight").await;
    let room = u64::try_from(bundle.len() + fields.len() + record.name.len()).unwrap() + half;
    let (_, answer) = posted(&record, (&fields, bundle), (4096, room)).await;
    let said = String::from_utf8_lossy(&answer).into_owned();
    assert!(serves(record.id, tip), "refused: {said}");

    let record = empty("tight-kept").await;
    let pushing = (&owner(), &HeadsArgument::Force, bundle);
    let mut short = Admission::new(half);
    let outcome = Box::pin(ServedViews.push(record.id, pushing, &mut short)).await;
    assert!(
      matches!(outcome, Some(Outcome::Unprocessed(_))),
      "{outcome:?}"
    );
    assert!(!serves(record.id, tip));
  }

  /// A-997. Do: push a history over HTTP to a daemon's shard, its bundle in many chunks: its arguments in `X-HgArg`
  /// headers with `X-HgArgs-Post` absent and `0`, and at the body's front with it naming their length; with it past the
  /// body's end, the most a length can be, signed, hexadecimal, empty, spaced and sent twice; each body read in pieces of
  /// 7 and 4,096 bytes and whole. Then with arguments and nothing after them; with a head that raced and no bundle at
  /// all; past its room; and in a room with no space for a second changegroup. Expect: the first three land it, the
  /// changegroup taken out of the body byte for byte; every other length refused as arguments that cannot be read,
  /// nothing landed; the arguments alone refused as an empty bundle; the race answered as with a whole bundle; the push
  /// past its room answered in words Mercurial reads; and the last landed, where a push that keeps its bundle is refused.
  #[test]
  fn hg_http_push_owned_x_hgargs_post_absent_zero_valid_overflow_nondecimal_split_reads_and_zero_duplicate_copy()
   {
    crate::test_store::run_on_stored_shard(|| async move {
      let (bundle, payload, tip) = bundled(&history_of(&COMMITS));
      let pushed = (&bundle[..], payload, &tip);
      let headers = format!("X-HgArg-1: {FORCED}\r\n");
      let post = |length: &str| format!("X-HgArgs-Post: {length}\r\n");
      let front = FORCED.len().to_string();
      let past = (FORCED.len() + bundle.len() + 1).to_string();
      for (which, fields, front, lands) in [
        ("absent", headers.clone(), "", true),
        ("zero", format!("{}{headers}", post("0")), "", true),
        ("front", post(&front), FORCED, true),
        ("past", post(&past), FORCED, false),
        ("longest", post(&u64::MAX.to_string()), FORCED, false),
        ("signed", post(&format!("+{front}")), FORCED, false),
        ("negative", post("-1"), FORCED, false),
        ("twice", post(&front).repeat(2), FORCED, false),
        ("hexadecimal", post("0x10"), FORCED, false),
        ("empty", post(""), FORCED, false),
        ("spaced", post("1 6"), FORCED, false),
      ] {
        assert_arguments_are_placed((which, &fields, front, lands), pushed).await;
      }
      assert_arguments_alone_bring_no_bundle().await;
      assert_a_race_is_judged_before_the_bundle(&bundle).await;
      assert_past_its_room_in_mercurials_words(&bundle, &tip).await;
      assert_landed_without_a_second_copy().await;
    });
  }

  /// Shape: the bytes of every file of the long tree but those edited.
  const KEPT: &[u8] = b"kept\n";

  /// A repository of forty files, one a changeset, pushed at once, then two changesets that edit a file each, each pushed
  /// alone as its client pushes it: the repository and its history.
  async fn edited_after_a_long_push(name: &str) -> (RepositoryRecord, Vec<Made>) {
    let record = empty(name).await;
    let path = |at: usize| -> &'static str { format!("dir{}/file{at:02}", at % 4).leak() };
    let commits: Vec<Commit> = (0..40)
      .map(|at: usize| ("bulk", path(at), KEPT, at.checked_sub(1), "default"))
      .collect();
    let mut made = history_of(&commits);
    let bulk: Vec<usize> = (0..made.len()).collect();
    pushed_changegroup(record.id, changegroup(&made, &bulk)).await;
    for (at, text) in [(0, &b"one edit\n"[..]), (1, b"another edit\n")] {
      let parent = made.len() - 1;
      let edit = edited(&made, parent, (path(at), text, KEPT), "an edit");
      made.push(edit);
      pushed_changegroup(record.id, changegroup(&made, &[parent + 1])).await;
    }
    (record, made)
  }

  /// What a client holding `common` is sent when it pulls `head` of `record` over HTTP: the changegroup's bytes.
  async fn pulled(record: &RepositoryRecord, common: &Node, head: &Node) -> Vec<u8> {
    let raw = format!(
      "GET /{}?cmd=getbundle HTTP/1.1\r\nHost: localhost\r\nX-HgProto-1: 0.1 0.2 comp=none\r\n\
       X-HgArg-1: bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02&cg=1&common={}&heads={}\r\n\r\n",
      record.name,
      crate::verbs::hex_of(common),
      crate::verbs::hex_of(head),
    );
    let mut parsing = slates_http::Admission::new(ROOM);
    let mut reader = HeadReader::new();
    let Progress::Complete { value: head, .. } = reader.read(raw.as_bytes(), &mut parsing).unwrap()
    else {
      panic!("a whole head");
    };
    let fetching = (record.clone(), 1, None, false);
    let mut exchange = HgExchange::new(ServedViews, fetching, &head, ROOM).unwrap();
    Box::pin(exchange.body_end(ClientGone::never()))
      .await
      .unwrap();
    let mut answer = Vec::new();
    while Box::pin(exchange.reply(&mut answer, ClientGone::never()))
      .await
      .unwrap()
    {}
    let stream = &answer[1 + usize::from(answer[0])..];
    let bundle = Bundle2::decode(stream, &mut Admission::new(ROOM)).unwrap();
    let (index, _) = bundle
      .top_level()
      .find(|(_, part)| part.is(b"changegroup"))
      .unwrap();
    bundle
      .payload_bytes(index, &mut Admission::new(ROOM))
      .unwrap()
  }

  /// A-997. Do: push a tree of forty files to a daemon's shard and then two edits, each alone; pull the last over HTTP as
  /// a client of the one before it. Expect: that changeset and the revision of the one file it edits, nothing more; and
  /// the shard's status counting the pull once among those that read no history for what their client holds, and its
  /// changeset once among those whose files came from their manifests' deltas.
  #[test]
  fn a_pull_of_what_was_just_pushed_reads_no_history_and_no_whole_manifest() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (record, made) = Box::pin(edited_after_a_long_push("just-pushed")).await;
      let (common, tip) = (&made[made.len() - 2], &made[made.len() - 1]);
      let counts = || [PULL_NEW_ONLY_HELD_CALLS, PULL_MANIFEST_DELTA_HITS].map(counted);
      let before = counts();
      let payload = pulled(&record, &common.node, &tip.node).await;
      let after = counts();
      assert_eq!([after[0] - before[0], after[1] - before[1]], [1, 1]);
      let packed = Changegroup::decode(&payload, Version::V02, &mut Admission::new(ROOM)).unwrap();
      let nodes =
        |range| -> Vec<Node> { packed.group(range).iter().map(|sent| sent.node).collect() };
      assert_eq!(nodes(&packed.changelog), [tip.node]);
      assert_eq!(nodes(&packed.manifests), [tip.manifest.0]);
      let files: Vec<(&[u8], Vec<Node>)> = packed
        .files
        .iter()
        .map(|file| (file.name, nodes(&file.revisions)))
        .collect();
      assert_eq!(files, [(&tip.file.0[..], vec![tip.file.1])]);
    });
  }
}
