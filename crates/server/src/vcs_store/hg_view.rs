//! A Mercurial repository's served view, lent from A-662's map on its owner shard (A-680 part 2; §4.17.3 "Pull and
//! clone" items 1 and 2, "Access" last item and piece 4): the [`HgStores`] both edges reach a repository's store
//! through (the HTTP site, `crate::vcs_http::hg`; the SSH site's `hg serve --stdio`, A-679), made afresh for each step
//! from what the shard holds then, so nothing of the shard is held across a wait, as git's sites are lent theirs.
//!
//! **What a view is made of.** The repository's index and the shard's content store, from its store in the map
//! ([`super::VcsStores::mercurial_ref`]); and its register's state at that instant: its phase roots (the phases log,
//! A-642), its bookmarks (each `bookmark:<label>:` name of its namespace with the node its green's head names, A-657)
//! and whether it publishes. The view is `slates_hg::serve::indexed::Indexed` (A-680 part 1): what 7.2's `served`
//! filter serves of them. The register is the record: an imported repository's phase roots and bookmarks are served
//! once its import records them there (A-687), and every changeset is public until then.
//!
//! **Publishing.** Whether a repository publishes is its policy's `hg_publishing` (7.2's `phases.publish`, §4.17.3
//! decision 3; true by default, as 7.2's is), copied with the register's state, so a view and the push judged over it
//! read the same answer (`Repository::publishing`).
//!
//! **Not lent.** A repository whose store the map does not hold here; one an import is filling, whose index is put in
//! place when the import ends (A-675), so no client is served a history that is half there; and one whose view cannot
//! be made: a marker or a changelog row the store cannot read, or a view past the request's room, each counted
//! ([`UNMADE`]). The site answers each `503`.
//!
//! **Bounds.** The register's roots and bookmarks a view reads are copied, each list charged to the request's room
//! before it is made, as the view charges its own state there.
//!
//! **Pushes** (A-680 part 2b). The lender lands a push too ([`HgStores::push`]): on the same terms (not while an import
//! fills the store, an unmade view counted), the shard's state is handed to `crate::repository::hg_push::unbundle`,
//! which judges the push over the view [`with_view`] makes and lands it into the repository's store in the map, both in
//! one step, so nothing moves between the view the push read and its entry.

use core::mem::size_of;

use slates_db::catalog::RepositoryId;
use slates_hg::index::HgIndex;
use slates_hg::phases::{Phase, PhaseHead};
use slates_hg::push::Outcome;
use slates_hg::push::held::IndexHeld;
use slates_hg::serve::indexed::{Indexed, State};
use slates_hg::{Admission, Node, PastAdmission};

use slates_vcs::ContentStore;

use crate::repository::hg_push::{self, BOOKMARK_TAG, Pushing, bookmark_of};
use crate::state::ShardState;
use crate::vcs_http::hg::HgStores;

/// Counter: a Mercurial repository whose view could not be made (a marker or changelog row its store cannot read, or a
/// view past the request's room), answered as not served. Format: a counter name in the status report.
pub(crate) const UNMADE: &str = "vcs_store.hg_view.unmade";

/// Counter: total verified revlog chunk bytes served through `parallel_read` in `hg_view` (both
/// `Want::Chunks` and active parallel `ChunkPrefetch`; non-vacuity, W13.2-B). Format: a counter
/// name in the status report.
pub(crate) const HG_VIEW_PARALLEL_READ_BYTES: &str = "vcs_store.hg_view_parallel_read_bytes";

/// Cache-line-padded per-shard atomic accumulator avoiding cross-core bouncing (`AGENTS.md` §3).
/// Shape: 128-byte cache-line alignment.
#[repr(align(128))]
struct PaddedCounter(core::sync::atomic::AtomicU64);

/// Process-wide shard-indexed non-vacuity accumulator backing [`HG_VIEW_PARALLEL_READ_BYTES`] for
/// both on-shard and off-shard (`answer_wants_over`) reads.
static PARALLEL_READ_BYTES: [PaddedCounter; slates_rt::registry::MAX_SHARDS] =
  [const { PaddedCounter(core::sync::atomic::AtomicU64::new(0)) }; slates_rt::registry::MAX_SHARDS];

/// Shard slot index for [`PARALLEL_READ_BYTES`].
fn parallel_counter_slot() -> usize {
  slates_rt::futures::shard_id()
    .map_or(0, |id| usize::from(id.0))
    .checked_rem(slates_rt::registry::MAX_SHARDS)
    .unwrap_or(0)
}

/// Records `bytes` verified through `parallel_read` in the shard-indexed atomic accumulator.
fn record_parallel_read_bytes_atomic(bytes: u64) {
  if bytes == 0 {
    return;
  }
  if let Some(slot) = PARALLEL_READ_BYTES.get(parallel_counter_slot()) {
    slot
      .0
      .fetch_add(bytes, core::sync::atomic::Ordering::Relaxed);
  }
}

/// Total verified revlog chunk bytes served through `parallel_read` in `hg_view` across all
/// shards (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn hg_view_parallel_read_bytes() -> u64 {
  PARALLEL_READ_BYTES
    .iter()
    .map(|slot| slot.0.load(core::sync::atomic::Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Converts Mercurial render [`slates_hg::render::StoredPlace`] locators into store [`slates_store::texts::Place`]s.
fn to_store_places(places: &[slates_hg::render::StoredPlace]) -> Vec<slates_store::texts::Place> {
  places
    .iter()
    .map(|place| slates_store::texts::Place {
      payload: place.payload,
      offset: place.offset,
      len: place.len,
    })
    .collect()
}

/// Selects [`ParallelReadBudget::Shard`] only when this thread holds an installed, unfenced,
/// unborrowed `ShardState`, and [`ParallelReadBudget::Cap(step)`] otherwise so recovery paths
/// (`answer_wants_over`) never fail with `StateUnlent`.
fn parallel_read_budget(step: u64) -> super::parallel_read::ParallelReadBudget {
  if crate::state::has_state() {
    super::parallel_read::ParallelReadBudget::Shard
  } else {
    super::parallel_read::ParallelReadBudget::Cap(step)
  }
}

/// Computes `extra_flat_bytes` pre-charged on `execute_verified_plan` so `into_flat_chunks` never
/// needs an extra `ShardBudget` reservation after `BulkPool` completes.
fn precharged_flat_bytes(plan: &slates_store::verify::VerifiedReadPlan) -> usize {
  if plan.extents.len() <= 1 && plan.inline.is_empty() {
    0
  } else {
    plan.total_bytes
  }
}

/// Plans `places` on `StoreOwner` (`< 0.25 ms`, zero payload disk I/O), builds a boxed
/// `execute_verified_plan` future, and polls it ONCE immediately on the shard task so
/// `ShardBudgetGuard` reserves, `BatchCancelHandle` arms, and `BulkPool` dispatches all extent
/// buckets concurrently before returning. Returns `None` immediately when `BulkPool` has zero
/// helper workers (`worker_count() == 0`) so single-core shards never stall synchronously inside
/// the initial `poll_fn`, and preserves poll-1 `Err(_)` outcomes in
/// [`ParallelPrefetchState::Ready`] to avoid redundant planning/reads (R8, R9).
async fn launch_parallel_chunks_prefetch(
  places: Vec<slates_hg::render::StoredPlace>,
  room: u64,
) -> Option<crate::vcs_http::hg::ChunkPrefetch> {
  let workers = crate::bulk_pool::worker_count();
  if workers == 0 {
    return None;
  }
  let cap = room.min(u64::from(u32::MAX));
  let mut admission = Admission::new(cap);
  for place in &places {
    admission.charge(place.len).ok()?;
  }
  let (disk, step_bytes) =
    crate::state::with_state(|state| (state.vcs_disk.clone(), text_bytes_a_step(state)))?;
  let disk = disk?;
  let asked = to_store_places(&places);
  let requested_total: u64 = asked
    .iter()
    .fold(0u64, |acc, place| acc.saturating_add(place.len));
  let max_extent = super::parallel_read::derived_extent_bytes(requested_total, workers, None)
    .ok()?
    .get();
  let asked_at = slates_rt::futures::now_ns();
  let plan = disk
    .plan_verified_spans(asked, cap, max_extent)
    .await
    .ok()?;
  let extra_flat = precharged_flat_bytes(&plan);
  let budget = parallel_read_budget(step_bytes);
  let mut future: crate::vcs_http::hg::ParallelChunksFuture = Box::pin(async move {
    super::parallel_read::execute_verified_plan(
      plan,
      super::parallel_read::ParallelReadOptions::default(),
      budget,
      extra_flat,
    )
    .await
  });
  let first_poll = core::future::poll_fn(|cx| {
    core::task::Poll::Ready(match future.as_mut().poll(cx) {
      core::task::Poll::Pending => None,
      core::task::Poll::Ready(outcome) => Some(outcome),
    })
  })
  .await;
  let state = match first_poll {
    None => crate::vcs_http::hg::ParallelPrefetchState::InFlight(future),
    Some(outcome) => crate::vcs_http::hg::ParallelPrefetchState::Ready(outcome),
  };
  Some(crate::vcs_http::hg::ChunkPrefetch::Parallel {
    places,
    state,
    disk,
    cap,
    asked_at,
    step_bytes,
  })
}

/// Finishes an active parallel [`ChunkPrefetch`], flattening its [`VerifiedBatch`] (falling back
/// to `StoreHandle::places_flat` strictly on `OverBudget`, never on `Corrupt`) and recording
/// [`HG_VIEW_PARALLEL_READ_BYTES`] alongside store wait telemetry.
async fn complete_parallel_chunks_prefetch(
  places: Vec<slates_hg::render::StoredPlace>,
  state: crate::vcs_http::hg::ParallelPrefetchState,
  disk: slates_store::owner::StoreHandle,
  (cap, asked_at, step_bytes): (u64, u64, u64),
) -> Option<slates_hg::render::FlatChunks> {
  let _foreground = super::foreground_turn();
  let outcome = match state {
    crate::vcs_http::hg::ParallelPrefetchState::InFlight(future) => future.await,
    crate::vcs_http::hg::ParallelPrefetchState::Ready(ready) => ready,
  };
  let (flat, parallel_bytes) =
    match outcome.and_then(super::parallel_read::VerifiedBatch::into_flat_chunks) {
      Ok(flat) => {
        let bytes = u64::try_from(flat.data.len()).unwrap_or(u64::MAX);
        record_parallel_read_bytes_atomic(bytes);
        (flat, bytes)
      }
      Err(super::parallel_read::ParallelReadError::OverBudget { .. }) => {
        let flat = disk.places_flat(to_store_places(&places), cap).await.ok()?;
        (flat, 0)
      }
      Err(_) => return None,
    };
  let waited = slates_rt::futures::now_ns().saturating_sub(asked_at);
  let owner = slates_store::owner::take_read_waits();
  let _ = crate::state::with_state(|state| {
    state.count(STORE_ASKS, 1);
    state.count(STORE_ASK_STEP_BYTES, step_bytes);
    state.count(STORE_WAIT_NS, waited);
    count_owner_waits(state, &owner);
    if parallel_bytes > 0 {
      state.count(HG_VIEW_PARALLEL_READ_BYTES, parallel_bytes);
    }
  });
  Some(slates_hg::render::FlatChunks {
    data: flat.data,
    ranges: flat.ranges,
  })
}

/// The daemon's lender (module docs): the served views of the Mercurial repositories this shard's map holds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ServedViews;

impl HgStores for ServedViews {
  type Store<'s> = Indexed<'s>;
  type Hold = Generation;

  fn hold(&mut self, id: RepositoryId, room: &mut Admission) -> Option<Generation> {
    crate::state::with_state(|state| hold_in(state, id, room)).flatten()
  }

  fn lend_held<R>(
    &mut self,
    hold: &Generation,
    room: &mut Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
  ) -> Option<R> {
    crate::state::with_state(|state| lend_held_in(state, hold, room, step)).flatten()
  }

  fn wrote(&mut self, hold: &Generation, bytes: u64) {
    hold.written.set(hold.written.get().saturating_add(bytes));
  }

  fn holds(&self, id: RepositoryId) -> bool {
    crate::state::with_state(|state| held(state, id)).unwrap_or(false)
  }

  fn lend<R>(
    &mut self,
    id: RepositoryId,
    room: &mut Admission,
    step: impl for<'s> FnOnce(&Self::Store<'s>, &mut Admission) -> R,
  ) -> Option<R> {
    crate::state::with_state(|state| lend_in(state, id, room, step)).flatten()
  }

  async fn push(
    &mut self,
    id: RepositoryId,
    pushing: Pushing<'_>,
    room: &mut Admission,
  ) -> Option<Outcome> {
    if !crate::state::with_state(|state| held(state, id)).unwrap_or(false) {
      return None;
    }
    // On the heap: awaited in place, every connection's future would hold a push's whole state, a fetch's with them.
    let outcome = Box::pin(hg_push::unbundle(id, pushing, room)).await;
    if matches!(outcome, Some(Outcome::Accepted(_))) {
      crate::vcs_http::hg::republish_discovery(id);
    }
    if outcome.is_none() {
      crate::state::with_state(|state| {
        crate::fleet::count_refusal_in(state, UNMADE);
      })
      .unwrap_or_default();
    }
    outcome
  }

  fn fast_heads(&mut self, id: RepositoryId) -> Option<Vec<Node>> {
    crate::state::with_state(|state| fast_topological_heads_in(state, id)).flatten()
  }

  fn cache_context(&self) -> Option<(u64, usize, usize)> {
    crate::state::with_state(|state| {
      (
        crate::vcs_http::hg_cache::daemon_namespace(state),
        crate::vcs_http::hg_cache::small_cache_cap_bytes(state),
        crate::vcs_http::hg_cache::bulk_cache_cap_bytes(state),
      )
    })
  }

  fn push_room(&self, id: RepositoryId) -> Option<u64> {
    crate::state::with_state(|state| crate::vcs_share::room(state, id).bytes)
  }

  async fn answer_wants(
    &mut self,
    (_, id, _): (&Generation, RepositoryId, u64),
    wants: &mut dyn slates_hg::render::StoreWants,
  ) -> bool {
    let _foreground = super::foreground_turn();
    answered_store_wants_direct(&mut crate::vcs_http::git::ThisShard, wants, id)
      .await
      .is_ok()
  }

  async fn begin_chunks_prefetch(
    &mut self,
    _hold: &Generation,
    _id: RepositoryId,
    places: Vec<slates_hg::render::StoredPlace>,
    room: u64,
  ) -> Option<crate::vcs_http::hg::ChunkPrefetch> {
    launch_parallel_chunks_prefetch(places, room).await
  }

  async fn finish_chunks_prefetch(
    &mut self,
    prefetch: crate::vcs_http::hg::ChunkPrefetch,
  ) -> Option<slates_hg::render::FlatChunks> {
    match prefetch {
      #[cfg(test)]
      crate::vcs_http::hg::ChunkPrefetch::Ready { chunks, .. } => Some(chunks),
      crate::vcs_http::hg::ChunkPrefetch::Parallel {
        places,
        state,
        disk,
        cap,
        asked_at,
        step_bytes,
      } => {
        complete_parallel_chunks_prefetch(places, state, disk, (cap, asked_at, step_bytes)).await
      }
    }
  }

  fn fetch_turn(&self, id: RepositoryId) -> Option<(u64, u64)> {
    crate::state::with_state(|state| {
      (
        crate::vcs_share::room(state, id).bytes,
        crate::vcs_store::hg_import::quantum_of(state),
      )
    })
  }
}

/// Counter: the turns a fetch's streamed answer took over either edge (A-783's paced turn, [`super::paced_turn`]): a turn
/// yielding at its first quantum took one step, so a stream of hg-src was about 460,000 of them. Format: a counter name
/// in the status report.
pub(crate) const STREAM_TURNS: &str = "vcs_store.hg_stream_turns";
/// Counter: the most revisions one changeset's append walked through other branches to keep its branch's heads
/// (`slates_hg::index::BranchHeads::longest_walk`), read from each index a landing puts in place (main's order of
/// 2026-11-23: a walk down to an old head is one append's work; sliced if it runs past a step's worth). Format: a
/// counter name in the status report.
pub(crate) const BRANCH_HEADS_LONGEST_WALK: &str = "vcs.hg.branch_heads_longest_walk";

/// Notes the longest walk `index`'s branch heads took ([`BRANCH_HEADS_LONGEST_WALK`]), as a landing puts it in place.
pub(crate) fn walks_noted(state: &mut crate::state::ShardState, index: &slates_hg::index::HgIndex) {
  state.count_max(
    BRANCH_HEADS_LONGEST_WALK,
    index.branch_heads().longest_walk(),
  );
}

/// Counter: the asks a fetch's streamed answer made of the node's changeset store ([`answer_store_wants`]), each a
/// batch of rows or of chunks. Format: a counter name in the status report.
pub(crate) const STORE_ASKS: &str = "vcs_store.hg_stream_store_asks";
/// Counter: the step bytes each of those asks was sized by (`text_bytes_a_step`: half the shard's step quantum at the
/// machine's memcpy rate, the quantum the shard's own wake estimate), summed: over [`STORE_ASKS`], the mean, which sizes a
/// fetch's read-ahead and the slices a text made whole is read in, so asks and turns grow as it shrinks (main's 57k table
/// at 459c07141: asks 2,508 and turns 1,326 against 1,140 and 669 with every manifest path the same). Format: a counter
/// name in the status report.
pub(crate) const STORE_ASK_STEP_BYTES: &str = "vcs_store.hg_store_ask_step_bytes";

/// Counter: the file revisions a pull sent whole against the null base, each a text the store made from its chain since
/// its stored base was neither on the client nor sent earlier in the answer (A-767 C1 step 1b, main's ruling of
/// 2026-11-21 08:45; `slates_hg::serve::getbundle::Pull`). Format: a counter name in the status report.
pub(crate) const PULL_WHOLE_TEXTS: &str = "vcs_store.hg_pull_whole_texts";

/// Counter: the changelog's and the manifests' texts a fetch read whole from the node's changeset store, their windows
/// let go once landed (goal 93, C1 (1) P5; `slates_hg::serve::getbundle`'s `LogTexts`): a text a fetch reads to send a
/// changeset or diff a manifest, never a revision it sends whole, so counted apart from [`PULL_WHOLE_TEXTS`]. Format: a
/// counter name in the status report.
pub(crate) const PULL_LOG_TEXTS: &str = "vcs_store.hg_pull_log_texts";

/// Counter: the asks a `lookup` or a `batch` made of the node's changeset store for the heads' `.hgtags` (A-767 C1,
/// main's ruling (A) of 2026-11-21; `slates_hg::serve::lookup::TagsRead`), each a want of rows or of texts. Format: a
/// counter name in the status report.
pub(crate) const LOOKUP_STORE_ASKS: &str = "vcs_store.hg_lookup_store_asks";

/// Counter: the nanoseconds a fetch's streamed answer waited on the changeset store's answers, summed over its asks
/// ([`STORE_ASKS`]). Format: a counter name in the status report.
pub(crate) const STORE_WAIT_NS: &str = "vcs_store.hg_stream_store_wait_ns";

/// Counter: the nanoseconds a stream's count pass spent compressing chunks to size them (goal 93 perf, main's ruling of
/// 2026-11-25: each chunk compressed as stock's, at stream time until the store keeps it so; `slates_hg::revlog_chunk`).
/// Format: a counter name in the status report.
pub(crate) const COMPRESS_COUNT_NS: &str = "vcs_store.hg_stream_compress_count_ns";
/// Counter: the nanoseconds a stream's send pass spent compressing the chunks it wrote ([`COMPRESS_COUNT_NS`]'s
/// second pass). Format: a counter name in the status report.
pub(crate) const COMPRESS_SEND_NS: &str = "vcs_store.hg_stream_compress_send_ns";
/// Counter: the plain bytes of the chunks a stream's send pass compressed. Format: a counter name in the status report.
pub(crate) const COMPRESS_SEND_PLAIN_BYTES: &str = "vcs_store.hg_stream_compress_send_plain_bytes";
/// Counter: the bytes those chunks were stored as, headers in: against [`COMPRESS_SEND_PLAIN_BYTES`], the ratio the
/// stream gained. Format: a counter name in the status report.
pub(crate) const COMPRESS_SEND_STORED_BYTES: &str =
  "vcs_store.hg_stream_compress_send_stored_bytes";
/// Counter: the bytes of the chunks a stream's send pass copied as the changeset store keeps them, compressing nothing
/// (goal 93, main's ruling (b): a place held as a revlog chunk is sent as it lies; `slates_hg::revlog_chunk::count_kept`).
/// Against [`COMPRESS_SEND_PLAIN_BYTES`], the share of a stream the store kept as stock's chunks. Format: a counter name
/// in the status report.
pub(crate) const STREAM_SEND_KEPT_BYTES: &str = "vcs_store.hg_stream_send_kept_bytes";

/// Counter: the nanoseconds a fetch's streamed answer spent inside its turns, summed (main's hg leg at 608930048: a
/// 57k stream's 164 turns about 100 ms apart, its compression 1.6 s of 18 s; what a turn does, against what is between
/// turns). Format: a counter name in the status report.
pub(crate) const STREAM_TURN_NS: &str = "vcs_store.hg_stream_turn_ns";
/// Counter: the nanoseconds the writes of a fetch's streamed answer took, each to its peer taking its last byte, summed.
/// Format: a counter name in the status report.
pub(crate) const STREAM_WRITE_NS: &str = "vcs_store.hg_stream_write_ns";
/// Counter: the longest one such write took, kept as a maximum. Format: a counter name in the status report.
pub(crate) const STREAM_WRITE_MOST_NS: &str = "vcs_store.hg_stream_write_most_ns";
/// Counter: the writes that found the socket full and waited for the peer. Format: a counter name in the status report.
pub(crate) const STREAM_WRITE_WAITS: &str = "vcs_store.hg_stream_write_waits";

/// Counter: the nanoseconds a fetch's streamed answers took on the server, each from its beginning to its last turn,
/// summed: against [`STREAM_TURN_NS`], [`STORE_WAIT_NS`] and [`STREAM_WRITE_NS`], what lies between its turns. Format: a
/// counter name in the status report.
pub(crate) const STREAM_SPAN_NS: &str = "vcs_store.hg_stream_span_ns";

/// Counts a fetch's streamed answer's span ([`STREAM_SPAN_NS`]); nothing off a shard.
pub(crate) fn stream_spanned(ns: u64) {
  let _ = crate::state::with_state(|state| state.count(STREAM_SPAN_NS, ns));
}

/// Counter: the steps a fetch's streamed answer took in its turns, summed (each an index entry, a data chunk, a count
/// of a log, a file's head): against [`STREAM_TURN_NS`], a step's cost. Format: a counter name in the status report.
pub(crate) const STREAM_STEPS: &str = "vcs_store.hg_stream_steps";
/// Counters: a stream clone's steps by the stage they were taken in (`slates_hg::render::StageTally`; goal 93, hg's
/// whole-history gap, main 01a20182's ruling of 2026-11-27 16:23): the count walk's (a row a step, sizing the head), the
/// index rows', the data chunks', the rest's. Against the revisions streamed, the steps a revision costs by stage.
/// Format: counter names in the status report.
pub(crate) const STREAM_STEPS_BY_STAGE: [&str; 4] = [
  "vcs_store.hg_stream_steps.count",
  "vcs_store.hg_stream_steps.index",
  "vcs_store.hg_stream_steps.data",
  "vcs_store.hg_stream_steps.other",
];
/// Counters: the content store's reads during those steps, by the same stages (`ContentStore::reads`). Format: counter
/// names in the status report.
pub(crate) const STREAM_READS_BY_STAGE: [&str; 4] = [
  "vcs_store.hg_stream_reads.count",
  "vcs_store.hg_stream_reads.index",
  "vcs_store.hg_stream_reads.data",
  "vcs_store.hg_stream_reads.other",
];

/// Counts a stream clone's steps and reads by stage taken over a turn ([`STREAM_STEPS_BY_STAGE`],
/// [`STREAM_READS_BY_STAGE`]); nothing off a shard, or for an answer that streams no files.
pub(crate) fn stage_tallied(tally: Option<slates_hg::render::StageTally>) {
  let Some(tally) = tally else {
    return;
  };
  let _ = crate::state::with_state(|state| {
    gathering_noted(state, tally.gathered);
    for (at, stage) in [tally.count, tally.index, tally.data, tally.other]
      .iter()
      .enumerate()
    {
      if let (Some(steps), Some(reads)) =
        (STREAM_STEPS_BY_STAGE.get(at), STREAM_READS_BY_STAGE.get(at))
      {
        state.count(steps, stage.steps);
        state.count(reads, stage.reads);
      }
    }
  });
}

/// Counter: the turns of a fetch's streamed answer that stopped at the pace's ceiling, no one waiting on the shard: a
/// turn as long as the ceiling allows, its work, not a wait. Format: a counter name in the status report.
pub(crate) const STREAM_TURNS_AT_CEILING: &str = "vcs_store.hg_stream_turns_at_ceiling";

/// Counts how long one turn of a fetch's streamed answer took ([`STREAM_TURN_NS`]), its steps ([`STREAM_STEPS`]) and
/// whether its pace stopped it at the ceiling ([`STREAM_TURNS_AT_CEILING`]); nothing off a shard.
pub(crate) fn turn_lasted(ns: u64, report: &slates_pace::Report) {
  let _ = crate::state::with_state(|state| {
    state.count(STREAM_TURN_NS, ns);
    state.count(STREAM_STEPS, report.units);
    if report.stop == Some(slates_pace::Stop::Ceiling) {
      state.count(STREAM_TURNS_AT_CEILING, 1);
    }
  });
}

/// Counts one write of a fetch's streamed answer: how long its peer took it ([`STREAM_WRITE_NS`], the most), and whether
/// it waited for the peer ([`STREAM_WRITE_WAITS`]); nothing off a shard.
pub(crate) fn write_taken(ns: u64, waited: bool) {
  let _ = crate::state::with_state(|state| {
    state.count(STREAM_WRITE_NS, ns);
    state.count_max(STREAM_WRITE_MOST_NS, ns);
    if waited {
      state.count(STREAM_WRITE_WAITS, 1);
    }
  });
}

/// Counter: the nanoseconds a fetch spent decoding the stored chunks it sent as deltas (goal 93, main's ruling (b):
/// content kept as stock's chunks, a pull's changegroup sending them plain; `slates_hg::revlog_chunk::decode_counted`).
/// Format: a counter name in the status report.
pub(crate) const DECOMPRESS_NS: &str = "vcs_store.hg_fetch_decompress_ns";
/// Counter: the bytes those decodes made. Format: a counter name in the status report.
pub(crate) const DECOMPRESS_PLAIN_BYTES: &str = "vcs_store.hg_fetch_decompress_plain_bytes";
/// Counter: the most bytes one decode made, kept as a maximum (main's ruling (b), its condition (1): held to a step's
/// room). Format: a counter name in the status report.
pub(crate) const DECOMPRESS_BYTES_MOST: &str = "vcs_store.hg_fetch_decompress_bytes_most";

/// Counts one turn of a fetch's streamed answer ([`STREAM_TURNS`]) on the shard serving it, and the chunks its thread
/// compressed since the last turn ([`COMPRESS_COUNT_NS`] and its siblings); nothing off a shard.
pub(crate) fn turn_taken() {
  let chunks = slates_hg::revlog_chunk::take_counts();
  let _ = crate::state::with_state(|state| {
    state.count(STREAM_TURNS, 1);
    for (name, by) in [
      (COMPRESS_COUNT_NS, chunks.count.ns),
      (COMPRESS_SEND_NS, chunks.send.ns),
      (COMPRESS_SEND_PLAIN_BYTES, chunks.send.plain_bytes),
      (COMPRESS_SEND_STORED_BYTES, chunks.send.stored_bytes),
      (STREAM_SEND_KEPT_BYTES, chunks.kept.stored_bytes),
      (DECOMPRESS_NS, chunks.decode.ns),
      (DECOMPRESS_PLAIN_BYTES, chunks.decode.plain_bytes),
    ] {
      if by > 0 {
        state.count(name, by);
      }
    }
    if chunks.decode_most > 0 {
      state.count_max(DECOMPRESS_BYTES_MOST, chunks.decode_most);
    }
    let paths = slates_hg::serve::getbundle::take_manifest_paths();
    for (name, by) in [
      (MANIFEST_AT_HAND_DELTA, paths.at_hand_delta),
      (MANIFEST_AT_HAND_WHOLE, paths.at_hand_whole),
      (MANIFEST_STORED_DELTA, paths.stored_delta),
      (MANIFEST_STORED_PARENT_DELTA, paths.stored_parent_delta),
      (MANIFEST_STORED_WHOLE, paths.stored_whole),
      (MANIFEST_STORED_FALLBACK, paths.stored_fallback),
    ] {
      if by > 0 {
        state.count(name, by);
      }
    }
  });
}

/// Answers what a stream's next step needs of the node's changeset store (goal 93 perf: each revision sent as the store
/// keeps it), over the shard's handle, as a task: a log's rows by node (`StoreHandle::texts_by_tool`, the `I` rows) and
/// a batch of chunks (`StoreHandle::places`, read in place). A daemon holding no store keeps no revision, so a rows'
/// want is answered none and the stream is not served (`1\n`). Whether every want was answered; false where the store
/// refused or was gone, which ends the answer.
pub(crate) async fn answer_store_wants(
  wants: &mut dyn slates_hg::render::StoreWants,
  id: RepositoryId,
) -> bool {
  answer_store_wants_on(&mut crate::vcs_http::git::ThisShard, wants, id).await
}

/// [`answer_store_wants`] over the shard's state as `lender` lends it a step at a time: this thread's (`ThisShard`), or
/// one a caller holds already (`vcs_store::HeldShard`, a recovery's).
pub(crate) async fn answer_store_wants_on<L, W>(
  lender: &mut L,
  wants: &mut W,
  id: RepositoryId,
) -> bool
where
  L: crate::vcs_http::git::ShardLender,
  W: slates_hg::render::StoreWants + ?Sized,
{
  answered_store_wants_on(lender, wants, id).await.is_ok()
}

/// Why a want of the node's changeset store went unanswered ([`answered_store_wants_on`]): the caller's typed refusal,
/// never taken for another (a made changeset's intake once answered a store's refusal as its version not the head).
pub(crate) enum StoreUnanswered {
  /// The shard's state could not be lent to read the store's handle.
  ShardGone,
  /// The daemon keeps no changeset store, and the want is one only a store answers.
  NoStore,
  /// The store's owner refused the request, in its own words: busy past its queue's bound, gone, or the store's own
  /// refusal.
  Owner(slates_store::owner::OwnerError),
  /// The store keeps no text of an identity asked.
  Missing,
  /// A text's length or the texts' count past what this platform's sizes hold.
  Unsized,
}

/// Written out rather than derived, as `Unmade`'s is (`vcs_store::hg_made`): a refusal's words are all that read its
/// fields, and dead-code analysis ignores derived impls; the output is the derived one's.
impl std::fmt::Debug for StoreUnanswered {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      StoreUnanswered::ShardGone => formatter.write_str("ShardGone"),
      StoreUnanswered::NoStore => formatter.write_str("NoStore"),
      StoreUnanswered::Owner(refused) => formatter.debug_tuple("Owner").field(refused).finish(),
      StoreUnanswered::Missing => formatter.write_str("Missing"),
      StoreUnanswered::Unsized => formatter.write_str("Unsized"),
    }
  }
}

/// Records telemetry counters for one completed store want into `state`.
fn count_answered_want(
  state: &mut ShardState,
  (step, waited, whole, parallel_bytes): (u64, u64, u64, u64),
  asks: TextAsks,
  owner: &slates_store::owner::AskWaits,
  (tags, bases, logs): (bool, bool, bool),
) {
  state.count(STORE_ASKS, 1);
  state.count(STORE_ASK_STEP_BYTES, step);
  state.count(STORE_WAIT_NS, waited);
  count_owner_waits(state, owner);
  state.count(TEXT_REQUESTS, asks.requests);
  state.count_max(TEXT_COPIED_MOST_BYTES, asks.most_copied);
  if parallel_bytes > 0 {
    state.count(HG_VIEW_PARALLEL_READ_BYTES, parallel_bytes);
  }
  if tags {
    state.count(LOOKUP_STORE_ASKS, 1);
  } else if bases {
    state.count(INTAKE_BASE_ASKS, 1);
  } else if logs {
    state.count(PULL_LOG_TEXTS, whole);
  } else {
    state.count(PULL_WHOLE_TEXTS, whole);
  }
}

/// Answers a `Want::Rows` with empty rows when no changeset store is configured, refusing any
/// other want as [`StoreUnanswered::NoStore`].
fn answer_no_store<W: slates_hg::render::StoreWants + ?Sized>(
  want: slates_hg::render::Want,
  wants: &mut W,
) -> Result<(), StoreUnanswered> {
  let slates_hg::render::Want::Rows { logs } = want else {
    return Err(StoreUnanswered::NoStore);
  };
  wants.give_rows(
    logs
      .iter()
      .map(|(_, nodes)| vec![None; nodes.len()])
      .collect(),
  );
  Ok(())
}

/// [`answer_store_wants_on`] with its refusal typed: every want answered, or why one was not.
///
/// Remains `Send` (required by `virtiofs::BridgeOps::BringBack` via `hg_named::bring_back` ->
/// `hg_push::log_text_read`) by running `!Send` `parallel_read::read_places_flat` on a cancellable
/// same-shard child task when `has_state()` holds.
pub(crate) async fn answered_store_wants_on<L, W>(
  lender: &mut L,
  wants: &mut W,
  id: RepositoryId,
) -> Result<(), StoreUnanswered>
where
  L: crate::vcs_http::git::ShardLender,
  W: slates_hg::render::StoreWants + ?Sized,
{
  let repository = u128::from_be_bytes(id.bytes);
  while let Some(want) = wants.wants().cloned() {
    let asked_at = slates_rt::futures::now_ns();
    let Some((disk, step)) =
      lender.lend(|state| (state.vcs_disk.clone(), text_bytes_a_step(state)))
    else {
      return Err(StoreUnanswered::ShardGone);
    };
    let Some(disk) = disk else {
      answer_no_store(want, wants)?;
      continue;
    };
    let logs = wants.reads_logs();
    let (whole, asks, parallel_bytes) =
      answer_one_send(&disk, repository, (want, step), wants).await?;
    let waited = slates_rt::futures::now_ns().saturating_sub(asked_at);
    let owner = slates_store::owner::take_read_waits();
    let flags = (wants.reads_tags(), wants.reads_bases(), logs);
    let _ = lender.lend(|state| {
      count_answered_want(
        state,
        (step, waited, whole, parallel_bytes),
        asks,
        &owner,
        flags,
      );
    });
  }
  Ok(())
}

/// Direct `!Send` variant used by [`ServedViews::answer_wants`] (HTTP/SSH serving), executing
/// `parallel_read::read_places_flat` directly on the calling task with zero child-task hop.
async fn answered_store_wants_direct<L, W>(
  lender: &mut L,
  wants: &mut W,
  id: RepositoryId,
) -> Result<(), StoreUnanswered>
where
  L: crate::vcs_http::git::ShardLender,
  W: slates_hg::render::StoreWants + ?Sized,
{
  let repository = u128::from_be_bytes(id.bytes);
  while let Some(want) = wants.wants().cloned() {
    let asked_at = slates_rt::futures::now_ns();
    let Some((disk, step)) =
      lender.lend(|state| (state.vcs_disk.clone(), text_bytes_a_step(state)))
    else {
      return Err(StoreUnanswered::ShardGone);
    };
    let Some(disk) = disk else {
      answer_no_store(want, wants)?;
      continue;
    };
    let logs = wants.reads_logs();
    let (whole, asks, parallel_bytes) =
      answer_one_direct(&disk, repository, (want, step), wants).await?;
    let waited = slates_rt::futures::now_ns().saturating_sub(asked_at);
    let owner = slates_store::owner::take_read_waits();
    let flags = (wants.reads_tags(), wants.reads_bases(), logs);
    let _ = lender.lend(|state| {
      count_answered_want(
        state,
        (step, waited, whole, parallel_bytes),
        asks,
        &owner,
        flags,
      );
    });
  }
  Ok(())
}

/// Counter: the requests a fetch's store asks ([`STORE_ASKS`]) made of the node's changeset store's owner, each one
/// trip to the owner's thread and back (goal 93, main's order of 2026-11-25: the clone's store wait split by part; the
/// parts below sum to [`OWNER_TOTAL_NS`], and [`STORE_WAIT_NS`] past it is the asking shard's own work between its
/// requests). Format: a counter name in the status report.
pub(crate) const OWNER_REQUESTS: &str = "vcs_store.hg_owner_requests";

/// Counter: the nanoseconds those requests waited, each from its send to its answer's taking on the asking task.
/// Format: a counter name in the status report.
pub(crate) const OWNER_TOTAL_NS: &str = "vcs_store.hg_owner_total_ns";

/// Counter: of [`OWNER_TOTAL_NS`], the nanoseconds queued behind other requests the owner was serving when each was
/// sent (another repository's landing and its flush, another fetch's asks). Format: a counter name in the status report.
pub(crate) const OWNER_BEHIND_NS: &str = "vcs_store.hg_owner_behind_ns";

/// Counter: of [`OWNER_TOTAL_NS`], the owner thread's wake from waiting for work to taking the request. Format: a
/// counter name in the status report.
pub(crate) const OWNER_WAKE_NS: &str = "vcs_store.hg_owner_wake_ns";

/// Counter: of [`OWNER_TOTAL_NS`], the owner's service but its log reads: making texts from their chains, reading the
/// engine's rows, copying the answer. Format: a counter name in the status report.
pub(crate) const OWNER_SERVE_NS: &str = "vcs_store.hg_owner_serve_ns";

/// Counter: of [`OWNER_TOTAL_NS`], the changeset log's reads within the owner's service (`ChangesetLog::read_ns`).
/// Format: a counter name in the status report.
pub(crate) const OWNER_DISK_NS: &str = "vcs_store.hg_owner_disk_ns";

/// Counter: of [`OWNER_TOTAL_NS`], from the owner's answer to the asking task's taking it: the hop back to the asking
/// shard and that shard's own turn. Format: a counter name in the status report.
pub(crate) const OWNER_BACK_NS: &str = "vcs_store.hg_owner_back_ns";

/// Counter: the longest one request's whole wait ([`OWNER_TOTAL_NS`]'s), kept as a maximum. Format: a counter name in
/// the status report.
pub(crate) const OWNER_MOST_NS: &str = "vcs_store.hg_owner_most_ns";

/// Counter: the requests the store's owner met spinning, no wake (`slates_store::owner::StoreOwner::start`'s spin;
/// main's ruling of 2026-11-25, the 57k clone's wait 86.6% the owner's wake). Format: a counter name in the status report.
pub(crate) const OWNER_SPIN_HITS: &str = "vcs_store.hg_owner_spin_hits";
/// Counter: the requests the owner met parked, woken for them. Format: a counter name in the status report.
pub(crate) const OWNER_PARKS: &str = "vcs_store.hg_owner_parks";
/// Counter: the nanoseconds the owner spun waiting for those requests, hits and misses: the spin's price. Format: a
/// counter name in the status report.
pub(crate) const OWNER_SPIN_NS: &str = "vcs_store.hg_owner_spin_ns";

/// Counts what a want's requests of the store's owner waited on, split by part ([`OWNER_REQUESTS`] and the counters
/// after it).
fn count_owner_waits(state: &mut ShardState, owner: &slates_store::owner::AskWaits) {
  state.count(OWNER_REQUESTS, owner.asks);
  state.count(OWNER_TOTAL_NS, owner.total_ns);
  state.count(OWNER_BEHIND_NS, owner.behind_ns);
  state.count(OWNER_WAKE_NS, owner.wake_ns);
  state.count(OWNER_SERVE_NS, owner.serve_ns);
  state.count(OWNER_DISK_NS, owner.disk_ns);
  state.count(OWNER_BACK_NS, owner.back_ns);
  state.count_max(OWNER_MOST_NS, owner.most_ns);
  state.count(OWNER_SPIN_HITS, owner.spin_hits);
  state.count(OWNER_PARKS, owner.parks);
  state.count(OWNER_SPIN_NS, owner.spin_ns);
}

/// Counter: the requests a fetch's texts made of the node's changeset store's owner, each the texts of one want made
/// whole there (goal 93: a request a text, and a piece a request, before: over 100,000 for hg's 57k clone). Format: a
/// counter name in the status report.
pub(crate) const TEXT_REQUESTS: &str = "vcs_store.hg_text_requests";

/// Counter: the most bytes one request of a fetch's or a replay's texts copied on the store's owner (goal 93, main's
/// ruling of 2026-11-25): held to a step's copy budget ([`text_bytes_a_step`]), a text past it copied in slices; the
/// bytes a want past the step holds on the shard are still its one text, whole, as the changegroup sends it. Format: a
/// counter name in the status report.
pub(crate) const TEXT_COPIED_MOST_BYTES: &str = "vcs_store.hg_text_copied_most_bytes";

/// Counter: the asks a push's intake (or its replay) made of the node's changeset store for a file delta's base landed
/// before the push (A-767 C1, main's ruling (b2); `slates_hg::push::intake::Stepped::Store`), each a want of rows or of
/// texts. Format: a counter name in the status report.
pub(crate) const INTAKE_BASE_ASKS: &str = "vcs_store.hg_intake_base_asks";

/// [`answer_store_wants`] over `disk` alone, touching no shard state (a recovery's replay holds the state across its
/// waits), the owner copying at most `step` bytes a request (the replaying shard's [`text_bytes_a_step`]; goal 93,
/// main's ruling of 2026-11-25, the fetch's rule for a replay's base asks too): what it asked of the owner, all its wants
/// together; none where a want went unanswered.
pub(crate) async fn answer_wants_over(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  wants: &mut dyn slates_hg::render::StoreWants,
  step: u64,
) -> Option<TextAsks> {
  let mut asked = TextAsks::default();
  while let Some(want) = wants.wants().cloned() {
    let (_, asks, _) = answer_one_direct(disk, repository, (want, step), wants)
      .await
      .ok()?;
    asked.requests = asked.requests.saturating_add(asks.requests);
    asked.most_copied = asked.most_copied.max(asks.most_copied);
  }
  Some(asked)
}

/// Cancels a same-shard child task on drop if the `Send` awaiting future is cancelled mid-flight
/// on the originating shard (zero `unsafe`, zero `Arc`/`Mutex`; `TaskId` and `ShardId` are
/// copyable handles).
struct LocalTaskGuard {
  owner_shard: slates_rt::ShardId,
  task: Option<slates_rt::TaskId>,
}

impl LocalTaskGuard {
  fn new(owner_shard: slates_rt::ShardId, task: slates_rt::TaskId) -> Self {
    Self {
      owner_shard,
      task: Some(task),
    }
  }

  fn disarm(&mut self) {
    self.task = None;
  }
}

impl Drop for LocalTaskGuard {
  fn drop(&mut self) {
    if let Some(task) = self.task.take()
      && slates_rt::futures::shard_id() == Some(self.owner_shard)
    {
      let _ = slates_rt::futures::cancel(task);
    }
  }
}

/// Converts a [`super::parallel_read::ParallelReadError`] into `(flat, parallel_bytes)`, falling
/// back to `disk.places_flat` strictly on `OverBudget` and propagating `Corrupt` / owner errors.
async fn finish_parallel_read_outcome(
  outcome: Result<slates_store::texts::FlatChunks, super::parallel_read::ParallelReadError>,
  disk: &slates_store::owner::StoreHandle,
  fallback_places: &[slates_hg::render::StoredPlace],
  flat_cap: u64,
) -> Result<(slates_store::texts::FlatChunks, u64), StoreUnanswered> {
  match outcome {
    Ok(flat) => {
      let bytes = u64::try_from(flat.data.len()).unwrap_or(u64::MAX);
      record_parallel_read_bytes_atomic(bytes);
      Ok((flat, bytes))
    }
    Err(super::parallel_read::ParallelReadError::OverBudget { .. }) => {
      let flat = disk
        .places_flat(to_store_places(fallback_places), flat_cap)
        .await
        .map_err(StoreUnanswered::Owner)?;
      Ok((flat, 0))
    }
    Err(super::parallel_read::ParallelReadError::Owner(err)) => Err(StoreUnanswered::Owner(err)),
    Err(super::parallel_read::ParallelReadError::Store(err)) => Err(StoreUnanswered::Owner(
      slates_store::owner::OwnerError::Store(err),
    )),
  }
}

/// Reads `asked` directly through [`super::parallel_read::read_places_flat`] using
/// [`parallel_read_budget(step)`], falling back cleanly to [`StoreHandle::places_flat`] strictly
/// on `OverBudget` so unlent recovery paths never fail with `StateUnlent` while corrupt/owner
/// refusals still propagate typed. Returns `(flat_chunks, parallel_bytes_read)`.
async fn read_places_flat_direct(
  disk: &slates_store::owner::StoreHandle,
  asked: Vec<slates_store::texts::Place>,
  fallback_places: &[slates_hg::render::StoredPlace],
  flat_cap: u64,
  step: u64,
) -> Result<(slates_store::texts::FlatChunks, u64), StoreUnanswered> {
  let budget = parallel_read_budget(step);
  let outcome = super::parallel_read::read_places_flat(
    disk,
    asked,
    flat_cap,
    super::parallel_read::ParallelReadOptions::default(),
    budget,
  )
  .await;
  finish_parallel_read_outcome(outcome, disk, fallback_places, flat_cap).await
}

/// `Send`-preserving counterpart to [`read_places_flat_direct`]: when `has_state()` is true (so
/// startup `spawn_alone` is inactive), executes `!Send` `parallel_read::read_places_flat` on a
/// cancellable detached child task on the same shard via a 1-slot channel; otherwise falls back to
/// `StoreHandle::places_flat`.
async fn read_places_flat_send(
  disk: &slates_store::owner::StoreHandle,
  asked: Vec<slates_store::texts::Place>,
  fallback_places: &[slates_hg::render::StoredPlace],
  flat_cap: u64,
) -> Result<(slates_store::texts::FlatChunks, u64), StoreUnanswered> {
  let (true, Some(owner_shard), Some(_)) = (
    crate::state::has_state(),
    slates_rt::futures::shard_id(),
    slates_rt::futures::current_task(),
  ) else {
    let flat = disk
      .places_flat(asked, flat_cap)
      .await
      .map_err(StoreUnanswered::Owner)?;
    return Ok((flat, 0));
  };
  let Ok((tx, mut rx)) = slates_rt::sync::channel(1) else {
    let flat = disk
      .places_flat(asked, flat_cap)
      .await
      .map_err(StoreUnanswered::Owner)?;
    return Ok((flat, 0));
  };
  let owned_disk = disk.clone();
  let Ok(task) = slates_rt::futures::spawn_child(async move {
    let outcome = super::parallel_read::read_places_flat(
      &owned_disk,
      asked,
      flat_cap,
      super::parallel_read::ParallelReadOptions::default(),
      super::parallel_read::ParallelReadBudget::Shard,
    )
    .await;
    let _ = tx.try_send(outcome);
  }) else {
    let flat = disk
      .places_flat(to_store_places(fallback_places), flat_cap)
      .await
      .map_err(StoreUnanswered::Owner)?;
    return Ok((flat, 0));
  };
  let _ = slates_rt::futures::detach(task);
  let mut guard = LocalTaskGuard::new(owner_shard, task);
  let outcome = rx
    .recv()
    .await
    .map_err(|_| StoreUnanswered::Owner(slates_store::owner::OwnerError::Gone))?;
  guard.disarm();
  finish_parallel_read_outcome(outcome, disk, fallback_places, flat_cap).await
}

/// Answers a `Want::Rows` want from `disk`.
async fn answer_rows<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  logs: &[(Vec<u8>, Vec<Node>)],
  wants: &mut W,
) -> Result<(), StoreUnanswered> {
  use slates_hg::render::{StoredPlace, StoredRevision};
  let asked = logs
    .iter()
    .map(|(log, nodes)| {
      (
        log.clone(),
        nodes.iter().map(|node| node.to_vec()).collect(),
      )
    })
    .collect();
  let found = disk
    .texts_by_tool(repository, asked)
    .await
    .map_err(StoreUnanswered::Owner)?;
  wants.give_rows(
    found
      .into_iter()
      .map(|log| {
        log
          .into_iter()
          .map(|row| {
            row.map(|(text, row)| StoredRevision {
              text,
              base: row.base,
              place: StoredPlace {
                payload: row.place.payload,
                offset: row.place.offset,
                len: row.place.len,
                chunk: row.form == slates_store::texts::Form::Chunk,
              },
            })
          })
          .collect()
      })
      .collect(),
  );
  Ok(())
}

/// Answers a `Want::Texts` want from `disk`.
async fn answer_texts<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  texts: &[[u8; 32]],
  (most, step): (u64, u64),
  wants: &mut W,
) -> Result<(u64, TextAsks), StoreUnanswered> {
  match texts_made(disk, repository, texts, (most, step)).await? {
    (MadeTexts::Past, asks) => {
      wants.texts_past();
      Ok((0, asks))
    }
    (MadeTexts::Made(made), asks) => {
      let whole = u64::try_from(made.len()).unwrap_or(u64::MAX);
      wants.give_texts(made);
      Ok((whole, asks))
    }
  }
}

/// Answers a `Want::Chunks` batch directly through [`read_places_flat_direct`].
async fn answer_chunks_direct<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  places: &[slates_hg::render::StoredPlace],
  step: u64,
  wants: &mut W,
) -> Result<u64, StoreUnanswered> {
  let asked = to_store_places(places);
  let flat_cap = u64::from(u32::MAX);
  let batches = slates_store::texts::split_flat_places(&asked, flat_cap)
    .map_err(|err| StoreUnanswered::Owner(slates_store::owner::OwnerError::Store(err)))?;
  if batches.len() <= 1 {
    let (flat, parallel_bytes) =
      read_places_flat_direct(disk, asked, places, flat_cap, step).await?;
    wants.give_chunks_flat(slates_hg::render::FlatChunks {
      data: flat.data,
      ranges: flat.ranges,
    });
    return Ok(parallel_bytes);
  }
  let mut all = Vec::with_capacity(asked.len());
  let mut parallel_bytes = 0_u64;
  for range in batches {
    let sub_places = places.get(range.clone()).unwrap_or_default();
    let sub = asked.get(range).unwrap_or_default().to_vec();
    let (flat, batch_parallel) =
      read_places_flat_direct(disk, sub, sub_places, flat_cap, step).await?;
    parallel_bytes = parallel_bytes.saturating_add(batch_parallel);
    all.extend(flat.into_vecs());
  }
  wants.give_chunks(all);
  Ok(parallel_bytes)
}

/// Answers a `Want::Chunks` batch through `Send`-preserving [`read_places_flat_send`].
async fn answer_chunks_send<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  places: &[slates_hg::render::StoredPlace],
  wants: &mut W,
) -> Result<u64, StoreUnanswered> {
  let asked = to_store_places(places);
  let flat_cap = u64::from(u32::MAX);
  let batches = slates_store::texts::split_flat_places(&asked, flat_cap)
    .map_err(|err| StoreUnanswered::Owner(slates_store::owner::OwnerError::Store(err)))?;
  if batches.len() <= 1 {
    let (flat, parallel_bytes) = read_places_flat_send(disk, asked, places, flat_cap).await?;
    wants.give_chunks_flat(slates_hg::render::FlatChunks {
      data: flat.data,
      ranges: flat.ranges,
    });
    return Ok(parallel_bytes);
  }
  let mut all = Vec::with_capacity(asked.len());
  let mut parallel_bytes = 0_u64;
  for range in batches {
    let sub_places = places.get(range.clone()).unwrap_or_default();
    let sub = asked.get(range).unwrap_or_default().to_vec();
    let (flat, batch_parallel) = read_places_flat_send(disk, sub, sub_places, flat_cap).await?;
    parallel_bytes = parallel_bytes.saturating_add(batch_parallel);
    all.extend(flat.into_vecs());
  }
  wants.give_chunks(all);
  Ok(parallel_bytes)
}

/// Answers one `want` of `repository` from `disk` into `wants` directly (`!Send` allowed, safe
/// inside `spawn_alone` startup recovery).
async fn answer_one_direct<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  (want, step): (slates_hg::render::Want, u64),
  wants: &mut W,
) -> Result<(u64, TextAsks, u64), StoreUnanswered> {
  use slates_hg::render::Want;
  match want {
    Want::Rows { logs } => {
      answer_rows(disk, repository, &logs, wants).await?;
      Ok((0, TextAsks::default(), 0))
    }
    Want::Chunks { places } => {
      let parallel_bytes = answer_chunks_direct(disk, &places, step, wants).await?;
      Ok((0, TextAsks::default(), parallel_bytes))
    }
    Want::Texts { texts, most } => {
      let (whole, asks) = answer_texts(disk, repository, &texts, (most, step), wants).await?;
      Ok((whole, asks, 0))
    }
  }
}

/// `Send`-preserving counterpart of [`answer_one_direct`] for `Send`-boxed callers
/// (`virtiofs::BridgeOps::BringBack`).
async fn answer_one_send<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  (want, step): (slates_hg::render::Want, u64),
  wants: &mut W,
) -> Result<(u64, TextAsks, u64), StoreUnanswered> {
  use slates_hg::render::Want;
  match want {
    Want::Rows { logs } => {
      answer_rows(disk, repository, &logs, wants).await?;
      Ok((0, TextAsks::default(), 0))
    }
    Want::Chunks { places } => {
      let parallel_bytes = answer_chunks_send(disk, &places, wants).await?;
      Ok((0, TextAsks::default(), parallel_bytes))
    }
    Want::Texts { texts, most } => {
      let (whole, asks) = answer_texts(disk, repository, &texts, (most, step), wants).await?;
      Ok((whole, asks, 0))
    }
  }
}

/// The full texts of a [`texts_made`] read: each made, or past the bytes they could hold together.
#[derive(Debug)]
pub(crate) enum MadeTexts {
  /// Each text, in the order asked.
  Made(Vec<Vec<u8>>),
  /// The texts held more than the bytes allowed: none read past them.
  Past,
}

/// What a [`texts_made`] read asked of the store's owner: its requests, and the most bytes one of them copied.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextAsks {
  /// The requests made of the owner.
  pub(crate) requests: u64,
  /// The most bytes one request's answer copied.
  pub(crate) most_copied: u64,
}

impl TextAsks {
  /// One request more, whose answer copied `bytes`.
  fn asked(&mut self, bytes: u64) {
    self.requests = self.requests.saturating_add(1);
    self.most_copied = self.most_copied.max(bytes);
  }
}

/// The full texts `texts` (each by its identity) of `repository`, made by the store's owner from their chains (A-767
/// C1: a fetch's let-go changelog and manifest texts, a pull's revision sent whole, a lookup's `.hgtags`), together at
/// most `most` bytes: past them the reading stops, so a hostile or huge text is never held whole ([`MadeTexts::Past`]).
/// The owner copies at most `step` bytes a request (a step's copy budget, [`text_bytes_a_step`]; goal 93, main's ruling
/// of 2026-11-25). What it asked, beside them; refused where the store's owner refused, or keeps no such text
/// ([`StoreUnanswered`]).
pub(crate) async fn texts_made(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  texts: &[[u8; 32]],
  (most, step): (u64, u64),
) -> Result<(MadeTexts, TextAsks), StoreUnanswered> {
  let step = step.max(1);
  let mut asks = TextAsks::default();
  if most <= step {
    // The want within one step (a fetch's batch, `LogTexts::ask_batch`, holds a step's bytes): one request of the
    // store's owner for all of it (goal 93: a request a text and a piece before, over 100,000 trips to the owner for hg's
    // 57k clone), counted ([`TEXT_REQUESTS`]).
    let made = match disk
      .texts(repository, texts.to_vec(), most)
      .await
      .map_err(StoreUnanswered::Owner)?
    {
      slates_store::owner::MadeTexts::Made(made) => made,
      slates_store::owner::MadeTexts::Past => {
        asks.asked(0);
        return Ok((MadeTexts::Past, asks));
      }
      slates_store::owner::MadeTexts::Missing => return Err(StoreUnanswered::Missing),
    };
    let copied = made
      .iter()
      .map(|text| u64::try_from(text.len()).unwrap_or(u64::MAX))
      .fold(0, u64::saturating_add);
    asks.asked(copied);
    return Ok((MadeTexts::Made(made), asks));
  }
  // Past a step: each text copied a step's slice a request, to its end (an empty slice, or one short of the step), each
  // slice appended by the owner to the text's own buffer, handed to it and back a request (goal 93, main's churn ruling
  // of 2026-11-25: each slice a buffer of its own, copied again into the text, 6.2 GB of hg's 57k clone).
  let mut made = Vec::new();
  made
    .try_reserve_exact(texts.len())
    .map_err(|_| StoreUnanswered::Unsized)?;
  let mut total = 0_u64;
  for identity in texts {
    let mut text = Vec::new();
    loop {
      let at = u64::try_from(text.len()).map_err(|_| StoreUnanswered::Unsized)?;
      text = disk
        .text_slice_into(repository, *identity, (at, step), text)
        .await
        .map_err(StoreUnanswered::Owner)?
        .ok_or(StoreUnanswered::Missing)?;
      let len = u64::try_from(text.len())
        .map_err(|_| StoreUnanswered::Unsized)?
        .saturating_sub(at);
      asks.asked(len);
      total = total.saturating_add(len);
      if total > most {
        return Ok((MadeTexts::Past, asks));
      }
      if len < step {
        break;
      }
    }
    made.push(text);
  }
  Ok((MadeTexts::Made(made), asks))
}

/// The most bytes of texts one want of a fetch over the shard's view asks the store's owner to make and copy at once
/// (`slates_hg::serve::getbundle::Store::text_bytes_a_step`; goal 93, main's ruling of 2026-11-25): the copy budget of
/// one step on the calling shard, `copy_slice_bytes` (the machine's measured memcpy rate over the copy share of its
/// step quantum; 94,797 B on main's bench), one byte at least.
pub(crate) fn text_bytes_a_step(state: &ShardState) -> u64 {
  state.config.copy_slice_bytes().max(1)
}

/// What one step of a fetch or a stream over the shard's view may move ([`slates_hg::render::StepCopy`]; main 01a20182's
/// rulings of 2026-11-27 22:13 and 23:39): [`text_bytes_a_step`]; the machine's cache line a read of the content store
/// is charged in (`slates_machine`'s facts, `DaemonConfig::cache_line`); a gathered row's cost the shard learned from its
/// streams' own steps (`VcsStores::hg_row_cost`), the boot probe's before any (`DaemonConfig::hg_gather_row_ns`), at the
/// measured copy rate the step's budget is derived from
/// (`DaemonConfig::memcpy_bytes_per_second`); and the shard's clock, which those steps are timed by.
pub(crate) fn step_copy(state: &ShardState) -> slates_hg::render::StepCopy {
  let (bytes, line) = (
    text_bytes_a_step(state),
    u64::try_from(state.config.cache_line).unwrap_or(u64::MAX),
  );
  slates_hg::render::StepCopy {
    bytes,
    line,
    row: state.vcs_stores.hg_row_cost.row_bytes(
      state.config.hg_gather_row_ns,
      (state.config.memcpy_bytes_per_second, bytes),
    ),
    clock: Some(slates_rt::futures::now_ns),
  }
}

/// Counter: the rows a stream's or a recount's gathering steps walked, which the shard's row cost learns from
/// (`VcsStores::hg_row_cost`). Format: a counter name in the status report.
pub(crate) const GATHERED_ROWS: &str = "vcs_store.hg_gathered_rows";
/// Counter: the nanoseconds those steps took on the shard's clock. Format: a counter name.
pub(crate) const GATHERED_NS: &str = "vcs_store.hg_gathered_ns";

/// Folds a gathering's `rows` and their time `ns` into the shard's learned row cost, counted (non-vacuity).
pub(crate) fn gathering_noted(state: &mut ShardState, (rows, ns): (u64, u64)) {
  state.vcs_stores.hg_row_cost.observe((rows, ns));
  state.count(GATHERED_ROWS, rows);
  state.count(GATHERED_NS, ns);
}

/// [`held`], for the tests.
#[cfg(test)]
pub(crate) fn held_here(state: &ShardState, id: RepositoryId) -> bool {
  held(state, id)
}

/// A shared immutable fork of a Mercurial repository's index as it stood at `stamp`
/// (`(store.generation, index.stamp())`), matching [`super::upload::GitFork`]: shared across every
/// concurrent fetch on that unchanged index state and released when its last holder drops.
#[derive(Debug)]
pub(crate) struct HgFork {
  /// The repository generation and index mutation stamp when this fork was taken.
  stamp: (u64, u64),
  /// The forked index.
  index: HgIndex,
  /// Active [`Generation`] handles referencing this fork.
  holders: u64,
}

/// A fetch's hold on the generation of a repository's index it began on (A-745, §4.17.1 "A fetch's answer" rule 4): a
/// shared reference to the shard's [`HgFork`] at `(store.generation, index.stamp())` and the register's roots,
/// bookmarks and markers as they stood, so every turn of the fetch's answer reads the view its first turn read,
/// whatever lands, is re-based or is rebuilt meanwhile. Given back by its drop, on the shard that holds its store;
/// the fork is released with its last holder and any refused release is counted.
pub(crate) struct Generation {
  /// The repository.
  id: RepositoryId,
  /// The fork stamp held in `VcsStores::hg_forks`, or `None` once explicitly given back.
  stamp: Option<(u64, u64)>,
  /// The register's phase roots, bookmarks and obsolescence markers as they stood.
  register: Register,
  /// The fetch counted live while its streamed answer holds this generation (A-724 piece 3d: a fetch's room is a claim
  /// of its own).
  _fetching: crate::vcs_share::Live,
  /// The bytes its answer has written so far, as its edge reports them (`HgStores::wrote`): learned as the repository's
  /// fetch demand once the answer ends.
  written: core::cell::Cell<u64>,
}

impl Generation {
  /// Gives the fork back on `state`, for a caller that holds the shard's state (the tests), which its drop cannot reach.
  #[cfg(test)]
  pub(crate) fn give_back(mut self, state: &mut ShardState) {
    if let Some(stamp) = self.stamp.take() {
      release_fork(state, self.id, stamp);
    }
  }
}

impl Drop for Generation {
  /// Gives the fork back and, where its answer wrote anything, answers the fetch on its repository's usage row with those
  /// bytes (A-724 piece 3d). A generation held for a batch's lookup writes nothing and teaches nothing.
  fn drop(&mut self) {
    let (id, written) = (self.id, self.written.get());
    let stamp = self.stamp.take();
    crate::state::with_state(|state| {
      if let Some(stamp) = stamp {
        release_fork(state, id, stamp);
      }
      if written > 0 {
        let now = slates_rt::futures::now_ns();
        state
          .vcs_usage
          .answered(&id, slates_vcs::Work::Fetch, written, now);
      }
    })
    .unwrap_or_default();
  }
}

/// Decrements one holder on repository `id`'s shared [`HgFork`] at `stamp`, releasing the forked
/// index when the last holder drops.
fn release_fork(state: &mut ShardState, id: RepositoryId, stamp: (u64, u64)) {
  let Some(forks) = state.vcs_stores.hg_forks.get_mut(&id) else {
    return;
  };
  let Some(at) = forks.iter().position(|fork| fork.stamp == stamp) else {
    return;
  };
  let last = forks.get_mut(at).is_some_and(|fork| {
    fork.holders = fork.holders.saturating_sub(1);
    fork.holders == 0
  });
  if !last {
    return;
  }
  let removed = forks.swap_remove(at);
  if forks.is_empty() {
    state.vcs_stores.hg_forks.remove(&id);
  }
  release_generation(state, removed.index);
}

/// Gives a generation's fork back, a refused release counted.
fn release_generation(state: &mut ShardState, index: HgIndex) {
  let released = super::within_budget(state, 0, |stores| {
    stores
      .content_mut()
      .map_or(Ok(()), |content| index.release(content))
  });
  if released.is_err() {
    state.count(super::RELEASE_REFUSED, 1);
  }
}

/// Counter: the run fences the generations of fetches copied as they forked a repository's index (`Index::fork` copies
/// every run's fences; goal 93, the index seal's reland). Format: a counter name in the status report.
pub(crate) const FORK_FENCES_COPIED: &str = "vcs.hg.fork_fences_copied";

/// Holds repository `id`'s generation as `state` holds it now ([`Generation`]), sharing an existing
/// [`HgFork`] whenever the repository's `(generation, index.stamp())` is unchanged; the register's
/// copies are charged to `room`; none when it is not lent (module docs).
pub(crate) fn hold_in(
  state: &mut ShardState,
  id: RepositoryId,
  room: &mut Admission,
) -> Option<Generation> {
  if !held(state, id) {
    return None;
  }
  let register = register_of(state, id, room).ok()?;
  let stamp = {
    let (_, store) = state.vcs_stores.mercurial_ref(id)?;
    (store.generation, store.index.stamp())
  };
  let kept = state
    .vcs_stores
    .hg_forks
    .get_mut(&id)
    .and_then(|forks| forks.iter_mut().find(|fork| fork.stamp == stamp));
  match kept {
    Some(fork) => fork.holders = fork.holders.saturating_add(1),
    None => {
      let (index, fences) = super::within_budget(state, 0, |stores| {
        let (content, store) = stores.mercurial(id)?;
        let fences = store.index.rows().fences();
        store.index.fork(content).ok().map(|fork| (fork, fences))
      })?;
      state.count(FORK_FENCES_COPIED, fences);
      state
        .vcs_stores
        .hg_forks
        .entry(id)
        .or_default()
        .push(HgFork {
          stamp,
          index,
          holders: 1,
        });
    }
  }
  Some(Generation {
    id,
    stamp: Some(stamp),
    register,
    _fetching: crate::vcs_share::Live::fetch(id),
    written: core::cell::Cell::new(0),
  })
}

/// Runs `step` over the served view of `generation`, made within `room`; none when its store is gone or the view
/// cannot be made, an unmade view counted.
pub(crate) fn lend_held_in<R>(
  state: &mut ShardState,
  generation: &Generation,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&Indexed<'s>, &mut Admission) -> R,
) -> Option<R> {
  let stamp = generation.stamp?;
  let made = super::lent_state(state, |state| {
    let (content, _) = state.vcs_stores.mercurial_ref(generation.id)?;
    let fork = state
      .vcs_stores
      .hg_forks
      .get(&generation.id)?
      .iter()
      .find(|fork| fork.stamp == stamp)?;
    let read = generation.register.state();
    let view = Indexed::new(&fork.index, content, read, (step_copy(state), room)).ok()?;
    let stepped = step(&view, room);
    Some((stepped, view.lends()))
  });
  let Some((made, lends)) = made else {
    crate::fleet::count_refusal_in(state, UNMADE);
    return None;
  };
  if lends.rebuilt > 0 {
    state.count(MANIFESTS_REBUILT, lends.rebuilt);
  }
  Some(made)
}

/// Counter: the manifests a fetch's walk sent at hand as the delta their rows keep on the one it sent before
/// (`slates_hg::serve::getbundle::ManifestPaths`; main's ruling of 2026-11-25). Format: a counter name in the status
/// report.
pub(crate) const MANIFEST_AT_HAND_DELTA: &str = "vcs_store.hg_fetch_manifest_at_hand_delta";
/// Counter: the manifests sent at hand whole (lent, or rebuilt from their chains). Format: a counter name in the status
/// report.
pub(crate) const MANIFEST_AT_HAND_WHOLE: &str = "vcs_store.hg_fetch_manifest_at_hand_whole";
/// Counter: the manifests let go sent as the delta the changeset store keeps on the one sent before: no text made.
/// Format: a counter name in the status report.
pub(crate) const MANIFEST_STORED_DELTA: &str = "vcs_store.hg_fetch_manifest_stored_delta";
/// Counter: the manifests let go sent as the delta the changeset store keeps on a parent sent earlier in the
/// changegroup (a merge's p1, the client's own base; main's ruling of 2026-11-25, the rule's exact form). Format: a counter
/// name in the status report.
pub(crate) const MANIFEST_STORED_PARENT_DELTA: &str =
  "vcs_store.hg_fetch_manifest_stored_parent_delta";
/// Counter: the manifests let go sent as the whole the changeset store keeps. Format: a counter name in the status report.
pub(crate) const MANIFEST_STORED_WHOLE: &str = "vcs_store.hg_fetch_manifest_stored_whole";
/// Counter: the manifests let go sent whole from a text the store made, their stored delta resting on another manifest.
/// Format: a counter name in the status report.
pub(crate) const MANIFEST_STORED_FALLBACK: &str = "vcs_store.hg_fetch_manifest_stored_fallback";

/// Counter: the manifests a fetch's streamed answer sent whole, rebuilt from their chains where it could not send the
/// delta its row keeps (`slates_hg::serve::indexed::Lends::rebuilt`; main's churn at fed0b8164: `object_text` under
/// `revision_text`, 30.7% of a 57k clone's 40.89 GB). Format: a counter name in the status report.
pub(crate) const MANIFESTS_REBUILT: &str = "vcs_store.hg_fetch_manifests_rebuilt";

/// Returns every topological head node of repository `id` newest-first in O(H) when the
/// repository has zero non-public phase roots (so every changeset is public and served, making
/// `HgIndex::topological_head_nodes` exact without scanning the changelog). Returns `None` when
/// the repository has phase roots or its store is unavailable, so callers fall back to full
/// served-view filtering.
pub(crate) fn fast_topological_heads_in(state: &ShardState, id: RepositoryId) -> Option<Vec<Node>> {
  if !held(state, id) {
    return None;
  }
  let repositories = state.db.partition().repositories();
  if repositories.phase_roots(id).next().is_some() || repositories.markers(id).next().is_some() {
    return None;
  }
  let (content, store) = state.vcs_stores.mercurial_ref(id)?;
  store.index.topological_head_nodes(content)
}

/// Whether repository `id`'s Mercurial store is held here with no import filling it.
fn held(state: &ShardState, id: RepositoryId) -> bool {
  state.vcs_stores.mercurial_ref(id).is_some()
    && !state.vcs_stores.importing(id)
    && !state.vcs_stores.rebuilding(id)
}

/// Runs `step` over repository `id`'s view, made within `room` from what `state` holds now; none when it is not lent
/// (module docs), an unmade view counted.
pub(crate) fn lend_in<R>(
  state: &mut ShardState,
  id: RepositoryId,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&Indexed<'s>, &mut Admission) -> R,
) -> Option<R> {
  if !held(state, id) {
    return None;
  }
  let started = slates_rt::futures::now_ns();
  let made = super::lent_state(state, |state| {
    with_view(state, id, room, |view, _, room| step(view, room))
  });
  if made.is_none() {
    crate::fleet::count_refusal_in(state, UNMADE);
  }
  // The lend's lookups over the store's own index, reported to its merge rule (`super::index_upkeep`).
  super::index_upkeep::looked_up(
    state,
    id,
    slates_rt::futures::now_ns().saturating_sub(started),
  );
  made
}

/// The node `name` names in repository `id`'s served view as Mercurial resolves a name (A-575's `--from`;
/// `slates_hg::serve::lookup::resolve_name`), within `room`: none where no view is lent (module docs, "Not lent"),
/// counted as every lend counts it; the view's refusal where it could not resolve one.
pub(crate) fn resolved_in(
  state: &mut ShardState,
  id: RepositoryId,
  name: &[u8],
  room: &mut Admission,
) -> Option<Result<Option<Node>, slates_hg::serve::Refusal>> {
  let tags = match super::hg_tags::owed(state, id, name, room)? {
    Ok(super::hg_tags::Owed::Ready(tags)) => tags,
    // The verb's door reads the tags first (`super::hg_tags`); a dispatch that passed no door cannot wait for them.
    Ok(super::hg_tags::Owed::Read(_)) => {
      return Some(Err(slates_hg::serve::Refusal::Store {
        what: "a .hgtags text not read from the changeset store",
      }));
    }
    Err(refusal) => return Some(Err(refusal)),
  };
  lend_in(state, id, room, |view, room| {
    slates_hg::serve::lookup::resolve_name(view, tags.as_ref(), name, room)
  })
}

/// Runs `step` over repository `id`'s served view, made within `room` from what `shard` holds now, and what its index
/// holds as a push verifies against it (`IndexHeld`); none when its store is not in the map or the view cannot be made
/// (module docs, "Not lent"), which the caller counts.
pub(crate) fn with_view<R>(
  shard: &ShardState,
  id: RepositoryId,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&Indexed<'s>, IndexHeld<'s>, &mut Admission) -> R,
) -> Option<R> {
  let (content, store) = shard.vcs_stores.mercurial_ref(id)?;
  let register = register_of(shard, id, room).ok()?;
  let read = register.state();
  let view = Indexed::new(&store.index, content, read, (step_copy(shard), room)).ok()?;
  Some(step(&view, IndexHeld::new(&store.index, content), room))
}

/// [`with_view`] with the texts read through `over` where it is given (A-720: a push's fork, which holds the
/// repository's revisions and the push's), the served view still the store's index as it is; `step` is handed the
/// content store too.
pub(crate) fn with_view_over<R>(
  shard: &ShardState,
  id: RepositoryId,
  over: Option<&HgIndex>,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&Indexed<'s>, IndexHeld<'s>, &'s ContentStore, &mut Admission) -> R,
) -> Option<R> {
  let (content, store) = shard.vcs_stores.mercurial_ref(id)?;
  let register = register_of(shard, id, room).ok()?;
  let read = register.state();
  let view = Indexed::new(&store.index, content, read, (step_copy(shard), room)).ok()?;
  let held = IndexHeld::new(over.unwrap_or(&store.index), content);
  Some(step(&view, held, content, room))
}

/// `count` values of `T` charged to `room`, before they are made.
fn charge_each<T>(room: &mut Admission, count: usize) -> Result<(), PastAdmission> {
  let each = u64::try_from(size_of::<T>()).unwrap_or(u64::MAX);
  let count = u64::try_from(count).unwrap_or(u64::MAX);
  room.charge(each.saturating_mul(count))
}

/// Bookmarks: each its name and the node it names.
type BookmarkHeads = Vec<(Vec<u8>, Node)>;

/// What a repository's register holds that its served view reads, copied ([`register_of`]).
struct Register {
  /// The phase roots.
  roots: Vec<PhaseHead>,
  /// The bookmarks.
  bookmarks: BookmarkHeads,
  /// The obsolescence markers, each alone in its format, in the markers log's order.
  markers: Vec<Vec<u8>>,
  /// Whether the repository publishes (module docs, "Publishing").
  publishing: bool,
}

impl Register {
  /// The served view's state over these copies.
  fn state(&self) -> State<'_> {
    State {
      roots: &self.roots,
      bookmarks: &self.bookmarks,
      publishing: self.publishing,
      markers: &self.markers,
    }
  }
}

/// The phase roots, bookmarks and obsolescence markers repository `id`'s register holds now and whether it publishes,
/// copied and charged to `room` (module docs): a root whose phase or node Mercurial does not have, a name under the bookmarks' tag that no
/// bookmark's name is, and a bookmark whose green names no head are not read, since the register holds none of them
/// for a push it took.
fn register_of(
  state: &ShardState,
  id: RepositoryId,
  room: &mut Admission,
) -> Result<Register, PastAdmission> {
  let repositories = state.db.partition().repositories();
  charge_each::<PhaseHead>(room, repositories.phase_roots(id).count())?;
  let roots = repositories
    .phase_roots(id)
    .filter_map(|(phase, node)| {
      Some(PhaseHead {
        phase: Phase::from_number(i32::from(phase))?,
        node: Node::try_from(node).ok()?,
      })
    })
    .collect();
  charge_each::<(Vec<u8>, Node)>(room, repositories.branches(id, BOOKMARK_TAG).count())?;
  let mut bookmarks = Vec::new();
  for (name, green) in repositories.branches(id, BOOKMARK_TAG) {
    let head = super::hg_made::head_of(state, green);
    let (Some(bookmark), Some(head)) = (bookmark_of(name), head) else {
      continue;
    };
    room.charge(u64::try_from(bookmark.len()).unwrap_or(u64::MAX))?;
    bookmarks.push((bookmark, head));
  }
  charge_each::<Vec<u8>>(room, repositories.markers(id).count())?;
  let mut markers = Vec::new();
  for marker in repositories.markers(id) {
    room.charge(u64::try_from(marker.len()).unwrap_or(u64::MAX))?;
    markers.push(marker.to_vec());
  }
  // A repository whose record is gone has no store either, so no view reads this; 7.2's default is kept for it.
  let publishing = repositories
    .repository(id)
    .is_none_or(|record| record.policy.hg_publishing);
  Ok(Register {
    roots,
    bookmarks,
    markers,
    publishing,
  })
}

#[cfg(test)]
#[path = "hg_view/tests.rs"]
mod tests;

#[cfg(test)]
mod w13_2_b_tests {
  use std::path::Path;

  use hyper_block::buf::Alignment;
  use hyper_block::file::{CachingRequest, DeviceFile};
  use slates_db::catalog::{Principal, RepositoryId};
  use slates_hg::Admission;
  use slates_hg::render::{FlatChunks, StoreWants, StoredPlace, Want};
  use slates_hg::serve::http::{self as hg_http, Begun, Compression, Compressor, Media};
  use slates_ipc::protocol::{ObjectFormat as WireFormat, VcsTool};
  use slates_machine::derived;
  use slates_rt::runtime::{Runtime, RuntimeConfig};
  use slates_store::log::{Header, LogError, SectionKind, Tool};
  use slates_store::owner::{OwnerError, StoreHandle};
  use slates_store::staging::Identity;
  use slates_store::store::{LOG_FILE, PIECE_BYTES, StoreError};

  use super::*;
  use crate::bulk_pool::{BulkPool, BulkPoolEnd};
  use crate::repository::svn_commit::tests::on;
  use crate::test_store::TestStore;
  use crate::vcs_http::hg::HgStores;

  const TEST_ROOM: u64 = 1 << 24;
  const TEST_TURN_ROOM: u64 = 32 * 1024;

  struct Uncompressed;

  impl Compressor for Uncompressed {
    fn choose(&mut self, _: Media, _: &[slates_hg::compression::Engine], _: u64) -> Compression {
      Compression {
        engine: slates_hg::compression::Engine::Uncompressed,
        level: 0,
      }
    }
  }

  fn test_owner() -> Principal {
    Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    }
  }

  fn deterministic_payload(len: usize, seed: u64) -> Vec<u8> {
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

  fn test_runtime() -> Runtime {
    Runtime::start(&RuntimeConfig {
      shards: 1,
      tasks_per_shard: 32,
      timers_per_shard: 32,
      ring_entries: 128,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 16,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .expect("test runtime starts")
  }

  fn run_uninstalled_shard<R, F, Fut>(
    runtime: &Runtime,
    pool_end: Option<BulkPoolEnd>,
    body: F,
  ) -> R
  where
    R: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: core::future::Future<Output = R> + 'static,
  {
    let shard = runtime.shard_ids()[0];
    let (tx, rx) = std::sync::mpsc::channel();
    runtime
      .spawn_on(shard, async move {
        let task = slates_rt::futures::spawn(async move {
          crate::bulk_pool::install(pool_end);
          let result = body().await;
          crate::bulk_pool::install(None);
          let _ = tx.send(result);
        })
        .expect("spawn local task on shard 0");
        slates_rt::futures::detach(task).expect("detach local task on shard 0");
      })
      .expect("spawn task on shard 0");
    rx.recv_timeout(std::time::Duration::from_secs(30))
      .expect("uninstalled shard task completes")
  }

  async fn land_payload(disk: &StoreHandle, sequence: u64, bytes: Vec<u8>) -> Identity {
    let id = *blake3::hash(&bytes).as_bytes();
    let header = Header {
      tool: Tool::Mercurial,
      repository: 77,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: disk.grant(),
      work: sequence,
      time_ns: sequence,
      sections: 1,
    };
    disk
      .land(header, vec![(SectionKind::Payload, bytes)])
      .await
      .expect("payload lands durably");
    id
  }

  fn flip_bit_on_disk(log_path: &Path, offset: u64) -> u8 {
    let file =
      DeviceFile::open(log_path, false, CachingRequest::Buffered, Alignment::BYTE).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, offset).unwrap();
    let original = byte[0];
    file.write_all_at(&[original ^ 0x01], offset).unwrap();
    original
  }

  fn restore_byte_on_disk(log_path: &Path, offset: u64, original: u8) {
    let file =
      DeviceFile::open(log_path, false, CachingRequest::Buffered, Alignment::BYTE).unwrap();
    file.write_all_at(&[original], offset).unwrap();
  }

  struct SingleChunksWant {
    pending: Option<Want>,
    received: Option<FlatChunks>,
  }

  impl SingleChunksWant {
    fn new(places: Vec<StoredPlace>) -> Self {
      Self {
        pending: Some(Want::Chunks { places }),
        received: None,
      }
    }
  }

  impl StoreWants for SingleChunksWant {
    fn wants(&self) -> Option<&Want> {
      self.pending.as_ref()
    }

    fn give_rows(&mut self, _rows: Vec<Vec<Option<slates_hg::render::StoredRevision>>>) {
      panic!("unexpected Want::Rows");
    }

    fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
      let mut data = Vec::new();
      let mut ranges = Vec::with_capacity(chunks.len());
      for chunk in chunks {
        let start = u32::try_from(data.len()).unwrap();
        data.extend_from_slice(&chunk);
        let end = u32::try_from(data.len()).unwrap();
        ranges.push(start..end);
      }
      self.pending = None;
      self.received = Some(FlatChunks { data, ranges });
    }

    fn give_chunks_flat(&mut self, chunks: FlatChunks) {
      self.pending = None;
      self.received = Some(chunks);
    }
  }

  /// Answers every pending `Want` on `streamed` strictly via serial `StoreHandle` methods
  /// (`places_flat`, `texts_by_tool`, `texts_made`), never calling `parallel_read`.
  async fn answer_wants_serial_oracle(hg: RepositoryId, streamed: &mut hg_http::Streamed) -> usize {
    let repository = u128::from_be_bytes(hg.bytes);
    let mut chunk_wants = 0usize;
    while let Some(want) = StoreWants::wants(streamed).cloned() {
      let (disk, step) = on(|state| {
        (
          state.vcs_disk.clone().expect("vcs_disk"),
          text_bytes_a_step(state),
        )
      });
      match want {
        Want::Rows { logs } => {
          answer_rows(&disk, repository, &logs, streamed)
            .await
            .expect("serial rows");
        }
        Want::Chunks { places } => {
          chunk_wants += 1;
          let flat = disk
            .places_flat(to_store_places(&places), u64::from(u32::MAX))
            .await
            .expect("serial places_flat");
          StoreWants::give_chunks_flat(
            streamed,
            FlatChunks {
              data: flat.data,
              ranges: flat.ranges,
            },
          );
        }
        Want::Texts { texts, most } => {
          answer_texts(&disk, repository, &texts, (most, step), streamed)
            .await
            .expect("serial texts");
        }
      }
    }
    chunk_wants
  }

  /// Drives a `getbundle` request (`stream2` or `changegroup2`) using serial `places_flat` alone.
  async fn drive_serial_oracle(
    hg: RepositoryId,
    request: &slates_hg::http::Request<'_>,
  ) -> (Vec<u8>, usize) {
    let (mut streamed, hold) = on(|state| {
      let begun = lend_in(state, hg, &mut Admission::new(TEST_ROOM), |view, left| {
        hg_http::begin(view, request, 0, &mut Uncompressed, left)
      })
      .expect("begun");
      let Begun::Streamed(streamed) = begun else {
        panic!("expected Streamed");
      };
      let hold = hold_in(state, hg, &mut Admission::new(TEST_ROOM)).expect("hold");
      (streamed, hold)
    });
    let mut out = Vec::new();
    let mut chunk_wants = 0usize;
    loop {
      chunk_wants += answer_wants_serial_oracle(hg, &mut streamed).await;
      let more = on(|state| {
        lend_held_in(
          state,
          &hold,
          &mut Admission::new(TEST_TURN_ROOM),
          |view, left| streamed.step(view, left, &mut out),
        )
      })
      .expect("step")
      .expect("slice");
      if !more {
        break;
      }
    }
    on(|state| hold.give_back(state));
    (out, chunk_wants)
  }

  /// Reads this shard's `ShardState` counter for [`HG_VIEW_PARALLEL_READ_BYTES`].
  fn shard_parallel_read_bytes() -> u64 {
    on(|state| {
      state
        .refusals
        .get(HG_VIEW_PARALLEL_READ_BYTES)
        .copied()
        .unwrap_or(0)
    })
  }

  /// Drives `request` through `drive_served_views_parallel`, returning
  /// `(bytes, prefetch_hits, atomic_parallel_delta, shard_parallel_delta)`.
  async fn run_parallel_and_measure(
    hg: RepositoryId,
    request: &slates_hg::http::Request<'_>,
  ) -> (Vec<u8>, usize, u64, u64) {
    let atomic_before = hg_view_parallel_read_bytes();
    let shard_before = shard_parallel_read_bytes();
    let (bytes, prefetch_hits) = drive_served_views_parallel(hg, request).await;
    let atomic_delta = hg_view_parallel_read_bytes().saturating_sub(atomic_before);
    let shard_delta = shard_parallel_read_bytes().saturating_sub(shard_before);
    (bytes, prefetch_hits, atomic_delta, shard_delta)
  }

  /// Consumes a matching in-flight prefetch if `streamed` wants a prefix of it, returning whether
  /// the prefetch satisfied the want.
  async fn consume_test_prefetch(
    views: &mut ServedViews,
    streamed: &mut hg_http::Streamed,
    prefetch: &mut Option<crate::vcs_http::hg::ChunkPrefetch>,
  ) -> bool {
    let Some(Want::Chunks { places }) = StoreWants::wants(&*streamed) else {
      return false;
    };
    let Some(active) = prefetch.take() else {
      return false;
    };
    if !active.places().starts_with(places.as_slice()) {
      return false;
    }
    let wanted_len = places.len();
    let exact = active.places().len() == wanted_len;
    let mut flat = views
      .finish_chunks_prefetch(active)
      .await
      .expect("finish_chunks_prefetch");
    if !exact {
      flat.ranges.truncate(wanted_len);
    }
    StoreWants::give_chunks_flat(&mut *streamed, flat);
    true
  }

  /// Launches a 1-deep test prefetch when none is active and `peek_next_chunks` yields places.
  async fn maybe_launch_test_prefetch(
    views: &mut ServedViews,
    hold: &Generation,
    hg: RepositoryId,
    streamed: &hg_http::Streamed,
    batch_cap: u64,
  ) -> Option<crate::vcs_http::hg::ChunkPrefetch> {
    let next_places = streamed.peek_next_chunks(batch_cap)?;
    if next_places.is_empty() {
      return None;
    }
    views
      .begin_chunks_prefetch(hold, hg, next_places, TEST_TURN_ROOM)
      .await
  }

  /// Commit tuple passed to `hg_push::tests::history_of` when seeding test Mercurial repositories.
  type HgSeedCommit = (
    &'static str,
    &'static str,
    &'static [u8],
    Option<usize>,
    &'static str,
  );

  /// Begins a `Streamed` response for `request` on `hg` inside shard state.
  fn start_test_streamed(
    hg: RepositoryId,
    request: &slates_hg::http::Request<'_>,
  ) -> Box<hg_http::Streamed> {
    on(|state| {
      let begun = lend_in(state, hg, &mut Admission::new(TEST_ROOM), |view, left| {
        hg_http::begin(view, request, 0, &mut Uncompressed, left)
      })
      .expect("begun");
      let Begun::Streamed(streamed) = begun else {
        panic!("expected Streamed");
      };
      streamed
    })
  }

  /// Consumes any matching active prefetch, satisfies remaining wants via `answer_wants`, and
  /// arms the next 1-deep prefetch batch when idle; returns whether a prefetch hit occurred.
  async fn prepare_parallel_test_turn(
    views: &mut ServedViews,
    (hold, hg, batch_cap): (&Generation, RepositoryId, u64),
    streamed: &mut hg_http::Streamed,
    prefetch: &mut Option<crate::vcs_http::hg::ChunkPrefetch>,
  ) -> bool {
    let hit = consume_test_prefetch(views, streamed, prefetch).await;
    if StoreWants::wants(streamed).is_some() {
      assert!(
        views.answer_wants((hold, hg, TEST_ROOM), streamed).await,
        "ServedViews::answer_wants"
      );
    }
    if prefetch.is_none() {
      *prefetch = maybe_launch_test_prefetch(views, hold, hg, streamed, batch_cap).await;
    }
    hit
  }

  /// Drives a `getbundle` request (`stream2` or `changegroup2`) through `ServedViews`, exercising
  /// both `ServedViews::answer_wants` (`parallel_read::read_places_flat`) and active overlapped
  /// `ServedViews::begin_chunks_prefetch` + `ChunkPrefetch::poll_progress` +
  /// `ServedViews::finish_chunks_prefetch` with bounded `PIECE_BYTES` batch pacing so multi-batch
  /// prefetch triggers on both `stream2` and `changegroup2`.
  async fn drive_served_views_parallel(
    hg: RepositoryId,
    request: &slates_hg::http::Request<'_>,
  ) -> (Vec<u8>, usize) {
    let mut views = ServedViews;
    let mut streamed = start_test_streamed(hg, request);
    let batch_cap = u64::try_from(PIECE_BYTES).unwrap();
    streamed.set_stream_pacing(None, Some(batch_cap));
    let hold = views
      .hold(hg, &mut Admission::new(TEST_ROOM))
      .expect("ServedViews::hold");
    let mut out = Vec::new();
    let mut prefetch: Option<crate::vcs_http::hg::ChunkPrefetch> = None;
    let mut prefetch_hits = 0usize;
    loop {
      prefetch_hits += usize::from(
        prepare_parallel_test_turn(
          &mut views,
          (&hold, hg, batch_cap),
          &mut streamed,
          &mut prefetch,
        )
        .await,
      );
      let more = views
        .lend_held(&hold, &mut Admission::new(TEST_TURN_ROOM), |view, left| {
          streamed.step(view, left, &mut out)
        })
        .expect("lend_held")
        .expect("step");
      if let Some(active) = prefetch.as_mut() {
        active.poll_progress().await;
      }
      if !more {
        break;
      }
    }
    drop(prefetch);
    drop(hold);
    (out, prefetch_hits)
  }

  /// W13.2-B test (a): differential oracle comparing `ServedViews` parallel `read_places_flat` +
  /// active overlapped `ChunkPrefetch` against serial `StoreHandle::places_flat` for BOTH
  /// `stream2` and `changegroup2`.
  /// Do: push 12 multi-KiB revisions to a store-backed Mercurial repository, generate serial
  /// reference streams for `stream2` and `changegroup2`, then serve both through `ServedViews`
  /// with active `begin_chunks_prefetch` / `finish_chunks_prefetch` and `answer_wants`.
  /// Expect: 100% byte-for-byte parity on both `stream2` and `changegroup2`, active prefetch hits
  /// > 0, and non-vacuity `HG_VIEW_PARALLEL_READ_BYTES` > 0 matching shard telemetry.
  #[test]
  fn w13_2_b_stream2_and_changegroup2_parallel_oracle_matches_serial() {
    crate::test_store::run_on_stored_shard(|| async move {
      let hg = crate::test_store::created(
        &test_owner(),
        (
          "hg-w13-2-b-oracle",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;

      let commit_count = 12usize;
      let spec: Vec<HgSeedCommit> = (0..commit_count)
        .map(|idx| {
          let message: &'static str = Box::leak(format!("commit-{idx:02}").into_boxed_str());
          let path: &'static str = Box::leak(format!("blob_{idx:02}.bin").into_boxed_str());
          let payload: &'static [u8] = Box::leak(
            deterministic_payload(16 * 1024 + idx * 137, 100 + idx as u64).into_boxed_slice(),
          );
          (message, path, payload, idx.checked_sub(1), "default")
        })
        .collect();
      let made = crate::repository::hg_push::tests::history_of(&spec);
      let indices: Vec<usize> = (0..commit_count).collect();
      let part = crate::repository::hg_push::tests::changegroup(&made, &indices);
      crate::repository::hg_push::tests::pushed_changegroup(hg, part).await;

      let tip_hex = crate::verbs::hex_of(&made[commit_count - 1].node);
      let zero_hex = "0".repeat(40);
      let stream2_args = format!(
        "bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={tip_hex}&stream=1"
      );
      let cg2_args = format!(
        "bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&common={zero_hex}&heads={tip_hex}"
      );
      let stream2_headers: [(&[u8], &[u8]); 2] = [
        (b"X-HgArg-1", stream2_args.as_bytes()),
        (b"X-HgProto-1", b"0.1 0.2 comp=none"),
      ];
      let cg2_headers: [(&[u8], &[u8]); 2] = [
        (b"X-HgArg-1", cg2_args.as_bytes()),
        (b"X-HgProto-1", b"0.1 0.2 comp=none"),
      ];
      let stream2_req = slates_hg::http::Request {
        query: b"cmd=getbundle",
        headers: &stream2_headers,
        body: &[],
      };
      let cg2_req = slates_hg::http::Request {
        query: b"cmd=getbundle",
        headers: &cg2_headers,
        body: &[],
      };

      let (serial_stream2, stream2_wants) = drive_serial_oracle(hg, &stream2_req).await;
      let (serial_cg2, cg2_wants) = drive_serial_oracle(hg, &cg2_req).await;
      assert!(
        stream2_wants > 0,
        "non-vacuity: stream2 issued Want::Chunks"
      );
      assert!(
        cg2_wants > 0,
        "non-vacuity: changegroup2 issued Want::Chunks"
      );
      assert!(
        serial_stream2.len() > 190_000,
        "non-vacuity: stream2 body size"
      );
      assert!(
        serial_cg2.len() > 190_000,
        "non-vacuity: changegroup2 body size"
      );

      let (parallel_stream2, stream2_prefetch_hits, s2_atomic, s2_shard) =
        run_parallel_and_measure(hg, &stream2_req).await;
      let (parallel_cg2, cg2_prefetch_hits, cg2_atomic, cg2_shard) =
        run_parallel_and_measure(hg, &cg2_req).await;

      assert_eq!(
        parallel_stream2, serial_stream2,
        "stream2 parallel output must match serial oracle byte-for-byte"
      );
      assert_eq!(
        parallel_cg2, serial_cg2,
        "changegroup2 parallel output must match serial oracle byte-for-byte"
      );
      assert!(
        stream2_prefetch_hits > 0,
        "non-vacuity: stream2 active parallel prefetch must hit ({stream2_prefetch_hits})"
      );
      assert!(
        cg2_prefetch_hits > 0,
        "non-vacuity: paced changegroup2 active parallel prefetch must hit ({cg2_prefetch_hits})"
      );
      assert!(
        s2_atomic >= 190_000,
        "non-vacuity: stream2 HG_VIEW_PARALLEL_READ_BYTES must cover payload (delta={s2_atomic})"
      );
      assert_eq!(
        s2_shard, s2_atomic,
        "stream2 ShardState HG_VIEW_PARALLEL_READ_BYTES must match atomic accumulator"
      );
      assert!(
        cg2_atomic >= 190_000,
        "non-vacuity: changegroup2 HG_VIEW_PARALLEL_READ_BYTES must cover payload (delta={cg2_atomic})"
      );
      assert_eq!(
        cg2_shard, cg2_atomic,
        "changegroup2 ShardState HG_VIEW_PARALLEL_READ_BYTES must match atomic accumulator"
      );
    });
  }

  /// W13.2-B R1 (`workers == 0` prefetch guard + R8 parity):
  /// Do: seed a 10-commit (~160 KiB) Mercurial repository on a stored shard, capture serial
  /// reference outputs for `stream2` and `changegroup2`, then activate `TestInlineGuard::disable()`
  /// (`worker_count() == 0`) and invoke both `ServedViews::begin_chunks_prefetch` directly and
  /// full `drive_served_views_parallel` for `stream2` and `changegroup2`.
  /// Expect: `begin_chunks_prefetch` returns `None` immediately without blocking or advancing
  /// `hg_view_parallel_read_bytes()`, `prefetch_hits == 0` for both streams under `workers == 0`,
  /// and both outputs still match the serial oracle byte-for-byte on the unified `answer_wants`
  /// path.
  #[test]
  fn w13_2_b_r1_zero_workers_skips_synchronous_prefetch_and_preserves_oracle_parity() {
    crate::test_store::run_on_stored_shard(|| async move {
      let hg = crate::test_store::created(
        &test_owner(),
        (
          "hg-w13-2-b-zero-workers",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;

      let commit_count = 10usize;
      let spec: Vec<HgSeedCommit> = (0..commit_count)
        .map(|idx| {
          let message: &'static str = Box::leak(format!("zw-commit-{idx:02}").into_boxed_str());
          let path: &'static str = Box::leak(format!("zw_blob_{idx:02}.bin").into_boxed_str());
          let payload: &'static [u8] = Box::leak(
            deterministic_payload(16 * 1024 + idx * 101, 200 + idx as u64).into_boxed_slice(),
          );
          (message, path, payload, idx.checked_sub(1), "default")
        })
        .collect();
      let made = crate::repository::hg_push::tests::history_of(&spec);
      let indices: Vec<usize> = (0..commit_count).collect();
      let part = crate::repository::hg_push::tests::changegroup(&made, &indices);
      crate::repository::hg_push::tests::pushed_changegroup(hg, part).await;

      let tip_hex = crate::verbs::hex_of(&made[commit_count - 1].node);
      let zero_hex = "0".repeat(40);
      let stream2_args = format!(
        "bundlecaps=HG20%2Cbundle2%3DHG20%250Abookmarks%250Astream%253Dv2%250A&cg=0&heads={tip_hex}&stream=1"
      );
      let cg2_args = format!(
        "bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%250A&cg=1&common={zero_hex}&heads={tip_hex}"
      );
      let stream2_headers: [(&[u8], &[u8]); 2] = [
        (b"X-HgArg-1", stream2_args.as_bytes()),
        (b"X-HgProto-1", b"0.1 0.2 comp=none"),
      ];
      let cg2_headers: [(&[u8], &[u8]); 2] = [
        (b"X-HgArg-1", cg2_args.as_bytes()),
        (b"X-HgProto-1", b"0.1 0.2 comp=none"),
      ];
      let stream2_req = slates_hg::http::Request {
        query: b"cmd=getbundle",
        headers: &stream2_headers,
        body: &[],
      };
      let cg2_req = slates_hg::http::Request {
        query: b"cmd=getbundle",
        headers: &cg2_headers,
        body: &[],
      };

      let (serial_stream2, _) = drive_serial_oracle(hg, &stream2_req).await;
      let (serial_cg2, _) = drive_serial_oracle(hg, &cg2_req).await;

      let _inline = crate::bulk_pool::TestInlineGuard::disable();
      assert_eq!(crate::bulk_pool::worker_count(), 0);

      let mut views = ServedViews;
      let hold = views
        .hold(hg, &mut Admission::new(TEST_ROOM))
        .expect("hold under zero workers");
      let probe_places = vec![StoredPlace {
        payload: [0x11; 32],
        offset: 0,
        len: 4096,
        chunk: true,
      }];
      let par_before_probe = hg_view_parallel_read_bytes();
      let launched = views
        .begin_chunks_prefetch(&hold, hg, probe_places, TEST_TURN_ROOM)
        .await;
      assert!(
        launched.is_none(),
        "workers == 0 must skip launch_parallel_chunks_prefetch immediately"
      );
      assert_eq!(
        hg_view_parallel_read_bytes(),
        par_before_probe,
        "skipped prefetch must perform zero synchronous reads"
      );
      drop(hold);

      let (zw_stream2, s2_hits) = drive_served_views_parallel(hg, &stream2_req).await;
      let (zw_cg2, cg2_hits) = drive_served_views_parallel(hg, &cg2_req).await;
      assert_eq!(s2_hits, 0, "workers == 0 must never hit parallel prefetch");
      assert_eq!(cg2_hits, 0, "workers == 0 must never hit parallel prefetch");
      assert_eq!(
        zw_stream2, serial_stream2,
        "workers == 0 stream2 must match serial oracle"
      );
      assert_eq!(
        zw_cg2, serial_cg2,
        "workers == 0 changegroup2 must match serial oracle"
      );
    });
  }

  /// W13.2-B R1 (`launch_parallel_chunks_prefetch` preserves poll-1 `Err(_)`):
  /// Do: land a multi-piece payload on a stored shard with `workers > 0`, drain `ShardBudget`
  /// below `peak_bytes` so `execute_verified_plan` returns `Poll::Ready(Err(OverBudget))` on poll
  /// 1, invoke `launch_parallel_chunks_prefetch`, release the drain, and finish the prefetch.
  /// Expect: `launch_parallel_chunks_prefetch` returns `Some(ChunkPrefetch::Parallel { state:
  /// Ready(Err(OverBudget)), .. })` (not `None`) and `finish_chunks_prefetch` falls back cleanly
  /// to `disk.places_flat` returning exact payload bytes.
  #[test]
  fn w13_2_b_r1_launch_prefetch_preserves_poll1_error_state() {
    crate::test_store::run_on_stored_shard(|| async move {
      assert!(
        crate::bulk_pool::worker_count() > 0,
        "precondition: BulkPool must have live helpers"
      );
      let disk = on(|state| state.vcs_disk.clone()).expect("vcs_disk");
      let payload = deterministic_payload(PIECE_BYTES * 2 + 257, 404);
      let id = land_payload(&disk, 1, payload.clone()).await;
      let places = vec![StoredPlace {
        payload: id,
        offset: 0,
        len: u64::try_from(payload.len()).unwrap(),
        chunk: true,
      }];
      let drain = on(|state| {
        let leave = 1024_u64;
        let take = state.store.admittable().saturating_sub(leave);
        state.store.grow(take).expect("drain shard budget")
      });
      let launched = launch_parallel_chunks_prefetch(places, u64::from(u32::MAX)).await;
      on(|state| state.store.budget.release(drain));
      let prefetch =
        launched.expect("poll-1 OverBudget must preserve ParallelPrefetchState::Ready");
      let is_ready_overbudget = matches!(
        &prefetch,
        crate::vcs_http::hg::ChunkPrefetch::Parallel {
          state: crate::vcs_http::hg::ParallelPrefetchState::Ready(Err(
            super::super::parallel_read::ParallelReadError::OverBudget { .. }
          )),
          ..
        }
      );
      assert!(
        is_ready_overbudget,
        "poll-1 error must be stored in ParallelPrefetchState::Ready(Err(OverBudget))"
      );
      let mut views = ServedViews;
      let flat = views
        .finish_chunks_prefetch(prefetch)
        .await
        .expect("OverBudget prefetch falls back cleanly to places_flat");
      assert_eq!(flat.data, payload);
    });
  }

  /// W13.2-B test (b): recovery-path (`!has_state()`) `answer_wants_over` and `Want::Chunks`.
  /// Do: run on a shard WITHOUT `state::install` (`!has_state()`), land two multi-piece payloads,
  /// invoke `answer_wants_over` with sufficient `step` (`ParallelReadBudget::Cap(step)`) and with
  /// `step = 1` forcing `OverBudget`, and verify `parallel_read_budget` selection both off-state
  /// and inside/outside `with_state`.
  /// Expect: zero `StateUnlent` failures, exact byte parity with serial `places_flat`, parallel
  /// counter increments on the in-budget run and stays flat on the `OverBudget` fallback run.
  #[test]
  fn w13_2_b_recovery_unlent_answer_wants_over_no_state_unlent_and_overbudget_fallback() {
    let store = TestStore::start("hg-view-w13-2-b-recovery");
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(4usize, "w13.2-b recovery test workers", ["test"]),
      derived!(32usize, "w13.2-b recovery test waiters", ["test"]),
    );
    let runtime = test_runtime();

    let (ok_bytes, fallback_bytes, serial_bytes, ok_delta, fallback_delta) =
      run_uninstalled_shard(&runtime, pool.end(), move || async move {
        assert!(
          !crate::state::has_state(),
          "precondition: recovery shard must have no installed ShardState"
        );
        assert_eq!(
          parallel_read_budget(4096),
          super::super::parallel_read::ParallelReadBudget::Cap(4096),
          "unlent recovery path must select ParallelReadBudget::Cap(step)"
        );

        let payload_a = deterministic_payload(PIECE_BYTES * 3 + 517, 701);
        let payload_b = deterministic_payload(PIECE_BYTES * 2 + 111, 702);
        let id_a = land_payload(&disk, 1, payload_a.clone()).await;
        let id_b = land_payload(&disk, 2, payload_b.clone()).await;

        let places = vec![
          StoredPlace {
            payload: id_a,
            offset: 313,
            len: u64::try_from(PIECE_BYTES * 2 + 999).unwrap(),
            chunk: true,
          },
          StoredPlace {
            payload: id_b,
            offset: 0,
            len: u64::try_from(payload_b.len()).unwrap(),
            chunk: true,
          },
          StoredPlace {
            payload: id_a,
            offset: u64::try_from(PIECE_BYTES * 3).unwrap(),
            len: 517,
            chunk: false,
          },
        ];

        let serial = disk
          .places_flat(to_store_places(&places), u64::from(u32::MAX))
          .await
          .expect("serial places_flat");

        let before_ok = hg_view_parallel_read_bytes();
        let mut wanted_ok = SingleChunksWant::new(places.clone());
        let _asks_ok = answer_wants_over(&disk, 77, &mut wanted_ok, 16 * 1024 * 1024)
          .await
          .expect("recovery answer_wants_over must succeed without StateUnlent");
        let ok_delta = hg_view_parallel_read_bytes().saturating_sub(before_ok);
        let ok_flat = wanted_ok.received.expect("ok received");

        let before_fallback = hg_view_parallel_read_bytes();
        let mut wanted_over = SingleChunksWant::new(places);
        let _asks_over = answer_wants_over(&disk, 77, &mut wanted_over, 1)
          .await
          .expect("OverBudget under Cap(1) must fall back cleanly to places_flat");
        let fallback_delta = hg_view_parallel_read_bytes().saturating_sub(before_fallback);
        let fallback_flat = wanted_over.received.expect("fallback received");

        (
          (ok_flat.data, ok_flat.ranges),
          (fallback_flat.data, fallback_flat.ranges),
          (serial.data, serial.ranges),
          ok_delta,
          fallback_delta,
        )
      });

    pool.stop();
    drop(runtime);
    drop(store);

    assert_eq!(
      ok_bytes, serial_bytes,
      "recovery parallel path must match serial places_flat"
    );
    assert_eq!(
      fallback_bytes, serial_bytes,
      "OverBudget fallback path must match serial places_flat"
    );
    assert_eq!(
      ok_delta,
      u64::try_from(serial_bytes.0.len()).unwrap(),
      "in-budget recovery run must advance HG_VIEW_PARALLEL_READ_BYTES by exact total bytes"
    );
    assert_eq!(
      fallback_delta, 0,
      "OverBudget fallback run must not increment HG_VIEW_PARALLEL_READ_BYTES"
    );

    // Also verify `parallel_read_budget` picks `Shard` on an installed unborrowed shard and
    // falls back to `Cap(step)` while `ShardState` is actively borrowed (`with_state`).
    crate::test_store::run_on_stored_shard(|| async move {
      assert_eq!(
        parallel_read_budget(4096),
        super::super::parallel_read::ParallelReadBudget::Shard
      );
      let inside = on(|_| parallel_read_budget(4096));
      assert_eq!(
        inside,
        super::super::parallel_read::ParallelReadBudget::Cap(4096)
      );
    });
  }

  /// W13.2-B test (d): hostile corrupt store block bit-flip -> typed `Corrupt` refusal.
  /// Do: land a multi-piece payload in a `TestStore`, flip one bit in its first extent inside
  /// `LOG_FILE` on disk, then read via both `answer_one_direct` (`Want::Chunks`) and
  /// `complete_parallel_chunks_prefetch` (`execute_verified_plan`), then restore the byte.
  /// Expect: `answer_one_direct` returns typed `StoreUnanswered::Owner(OwnerError::Store(StoreError::Corrupt))`
  /// (never masked as `OverBudget`), `complete_parallel_chunks_prefetch` fails closed (`None`),
  /// and restoring the flipped bit recovers exact payload bytes.
  #[test]
  fn w13_2_b_hostile_corrupt_store_block_refuses_typed_corrupt() {
    let store = TestStore::start("hg-view-w13-2-b-corrupt");
    let log_path = store.dir().join(LOG_FILE);
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(4usize, "w13.2-b corrupt test workers", ["test"]),
      derived!(32usize, "w13.2-b corrupt test waiters", ["test"]),
    );
    let runtime = test_runtime();

    let (direct_err, prefetch_outcome, recovered_bytes, expected_bytes) =
      run_uninstalled_shard(&runtime, pool.end(), move || async move {
        let payload = deterministic_payload(PIECE_BYTES * 2 + 333, 909);
        let id = land_payload(&disk, 1, payload.clone()).await;
        let places = vec![StoredPlace {
          payload: id,
          offset: 0,
          len: u64::try_from(payload.len()).unwrap(),
          chunk: true,
        }];
        let plan = disk
          .plan_verified_spans(to_store_places(&places), u64::from(u32::MAX), PIECE_BYTES)
          .await
          .expect("plan_verified_spans");
        assert!(
          !plan.extents.is_empty(),
          "non-vacuity: multi-piece payload must produce on-disk extents"
        );
        let corrupt_offset = plan.extents[0].log_offset;
        let original_byte = flip_bit_on_disk(&log_path, corrupt_offset);

        let mut wants_corrupt = SingleChunksWant::new(places.clone());
        let direct_err = answer_one_direct(
          &disk,
          77,
          (
            Want::Chunks {
              places: places.clone(),
            },
            16 * 1024 * 1024,
          ),
          &mut wants_corrupt,
        )
        .await;

        let extra_flat = precharged_flat_bytes(&plan);
        let prefetch_fut: crate::vcs_http::hg::ParallelChunksFuture = Box::pin(async move {
          super::super::parallel_read::execute_verified_plan(
            plan,
            super::super::parallel_read::ParallelReadOptions::default(),
            super::super::parallel_read::ParallelReadBudget::Cap(16 * 1024 * 1024),
            extra_flat,
          )
          .await
        });
        let prefetch_outcome = complete_parallel_chunks_prefetch(
          places.clone(),
          crate::vcs_http::hg::ParallelPrefetchState::InFlight(prefetch_fut),
          disk.clone(),
          (
            u64::from(u32::MAX),
            slates_rt::futures::now_ns(),
            16 * 1024 * 1024,
          ),
        )
        .await;

        restore_byte_on_disk(&log_path, corrupt_offset, original_byte);
        let mut wants_restored = SingleChunksWant::new(places.clone());
        let _ = answer_one_direct(
          &disk,
          77,
          (Want::Chunks { places }, 16 * 1024 * 1024),
          &mut wants_restored,
        )
        .await
        .expect("restored block reads cleanly");
        let recovered = wants_restored.received.expect("restored flat").data;
        (direct_err, prefetch_outcome, recovered, payload)
      });

    pool.stop();
    drop(runtime);
    drop(store);

    assert!(
      matches!(
        direct_err,
        Err(StoreUnanswered::Owner(OwnerError::Store(StoreError::Log(
          LogError::Corrupt(_)
        ))))
      ),
      "hostile bit-flip must refuse with typed StoreError::Log(LogError::Corrupt) (got {direct_err:?})"
    );
    assert!(
      prefetch_outcome.is_none(),
      "corrupt parallel prefetch must fail closed (None), never falling back to places_flat"
    );
    assert_eq!(
      recovered_bytes, expected_bytes,
      "restoring the flipped bit must recover exact payload bytes"
    );
  }
}

#[cfg(test)]
mod post_push_cache_tests {
  use slates_db::catalog::{Principal, RepositoryEntry, RepositoryId, StateChange};
  use slates_db::op::Op;
  use slates_hg::Admission;
  use slates_hg::push::Outcome;
  use slates_hg::push::check::HeadsArgument;
  use slates_ipc::protocol::{ObjectFormat, VcsTool};
  use slates_vfs::clock::Clock as _;

  use super::ServedViews;
  use crate::repository::hg_push::tests::{Commit, history_of};
  use crate::repository::svn_commit::tests::on;
  use crate::vcs_http::hg::HgStores;
  use crate::vcs_http::hg_cache::{self, SmallEntry, WireCmd, WireKey};

  const REPOSITORY: &str = "hg-post-push-cache";
  const CAPABILITIES: &[u8] = b"batch branchmap getbundle known lookup streamreqs=generaldelta";

  fn owner() -> Principal {
    Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    }
  }

  fn key(cmd: WireCmd) -> WireKey {
    WireKey {
      namespace: on(|state| hg_cache::daemon_namespace(state)),
      repo_name: REPOSITORY.to_owned(),
      cmd,
      args: Vec::new(),
    }
  }

  /// The cached reply to `cmd`, read as another shard reads it: from the shared table alone.
  fn shared_reply(cmd: WireCmd) -> Option<String> {
    hg_cache::clear_local_for_test();
    let reply = hg_cache::lookup_small(&key(cmd)).map(|(_, _, body, _)| body);
    hg_cache::clear_local_for_test();
    reply.map(|body| String::from_utf8(body).expect("a text reply"))
  }

  /// Publishes `capabilities` as a request answered now would, then drops this shard's own copy, as its LRU does under
  /// pressure.
  fn capabilities_cached_elsewhere(repository: RepositoryId, capabilities: &[u8]) {
    let key = key(WireCmd::Capabilities);
    let (record, cap) = on(|state| {
      let repositories = state.db.partition().repositories();
      let record = repositories
        .repository(repository)
        .expect("the record")
        .clone();
      (record, hg_cache::small_cache_cap_bytes(state))
    });
    let entry = SmallEntry::new(
      &key,
      repository,
      hg_cache::current_epoch(repository),
      record,
      slates_hg::http::MEDIA_TYPE_V1,
      capabilities.to_vec(),
    );
    assert!(hg_cache::publish_small(key, entry, cap, usize::MAX));
    hg_cache::clear_local_for_test();
  }

  /// The changesets `repository`'s index holds.
  fn changesets_held(repository: RepositoryId) -> u32 {
    on(|state| {
      state
        .vcs_stores
        .mercurial_ref(repository)
        .map_or(0, |(content, store)| {
          store.index.len(content, slates_hg::index::Log::Changelog)
        })
    })
  }

  /// `bundle` pushed as either edge pushes one, accepted; no reader answered the `heads` it replaced from the moment its
  /// index is in place, at any wait of the push.
  async fn push(repository: RepositoryId, bundle: &[u8]) {
    let (principal, mut room) = (owner(), Admission::new(u64::MAX));
    let (held, stale) = (changesets_held(repository), shared_reply(WireCmd::Heads));
    let mut views = ServedViews;
    let mut pushing = Box::pin(views.push(
      repository,
      (&principal, &HeadsArgument::Force, bundle),
      &mut room,
    ));
    let mut committed_waits = 0;
    let outcome = core::future::poll_fn(|context| {
      let polled = pushing.as_mut().poll(context);
      if polled.is_pending() && changesets_held(repository) > held {
        committed_waits += 1;
        let served = shared_reply(WireCmd::Heads);
        assert!(
          served.is_none() || served != stale,
          "the heads replaced were answered {committed_waits} waits after the commit"
        );
      }
      polled
    })
    .await;
    assert!(matches!(outcome, Some(Outcome::Accepted(_))), "{outcome:?}");
    assert!(committed_waits > 0, "a push waits once it is committed");
  }

  /// `op` taken by the shard's register, as another path's entry is, no cache told of it.
  fn registered(op: &Op) {
    on(|state| {
      let now = state.clock.monotonic_ns();
      state
        .db
        .mutate(&mut state.segment, op, now)
        .expect("the register takes the entry");
    });
  }

  /// `change` made to `repository`'s register.
  fn changed(repository: RepositoryId, change: StateChange) {
    registered(&Op::RepositoryAdvanced {
      entry: RepositoryEntry {
        repository,
        state: vec![change],
        ..RepositoryEntry::default()
      },
    });
  }

  fn republished() -> u64 {
    let counter = crate::vcs_http::hg::HG_DISCOVERY_REPUBLISHED;
    on(|state| state.refusals.get(counter).copied().unwrap_or(0))
  }

  /// W13.2-F's post-push cache. Do: push changesets one at a time, a `capabilities` reply cached on the shared table
  /// alone before each but the first: one made now; one made before the repository's policy was set again; one made now,
  /// a changeset secret; and one made while it was, the changeset public again. Expect: the first two pushes and the last
  /// leave `heads` and `branchmap` answered from the shared table with the pushed tip and no request made, two replies
  /// counted cached for each; the cached `capabilities` served on after the first alone. Pushed under another policy, or
  /// over a secret changeset, it is gone, and so is one made without `streamreqs` while a changeset was secret; over the
  /// secret changeset neither discovery reply is cached.
  #[test]
  fn hg_view_push_preserves_capabilities_and_republishes_public_heads_only() {
    crate::test_store::run_on_stored_shard(|| async move {
      let asked = (
        REPOSITORY,
        VcsTool::Mercurial,
        ObjectFormat::Sha1,
        "branch:default:0",
      );
      let repository = crate::test_store::created(&owner(), asked).await.0;
      let commits: [Commit; 5] = [
        ("one", "one.txt", b"one\n", None, "default"),
        ("two", "two.txt", b"two\n", Some(0), "default"),
        ("three", "three.txt", b"three\n", Some(1), "default"),
        ("four", "four.txt", b"four\n", Some(2), "default"),
        ("five", "five.txt", b"five\n", Some(3), "default"),
      ];
      let made = history_of(&commits);
      let bundle = |at: usize| crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[at]);
      let tip = |at: usize| crate::verbs::hex_of(&made[at].node);
      let discovery = || {
        (
          shared_reply(WireCmd::Heads),
          shared_reply(WireCmd::Branchmap),
        )
      };
      let answered = |at: usize| {
        (
          Some(format!("{}\n", tip(at))),
          Some(format!("default {}", tip(at))),
        )
      };

      push(repository, &bundle(0)).await;
      assert_eq!(discovery(), answered(0));

      assert_eq!(republished(), 2);

      capabilities_cached_elsewhere(repository, CAPABILITIES);
      let policy = hg_cache::current_policy_epoch(repository);
      push(repository, &bundle(1)).await;
      assert_eq!(discovery(), answered(1));
      assert_eq!(hg_cache::current_policy_epoch(repository), policy);
      assert_eq!(
        shared_reply(WireCmd::Capabilities).as_deref(),
        Some(std::str::from_utf8(CAPABILITIES).expect("a text reply"))
      );
      assert_eq!(republished(), 4);

      let set_again = on(|state| {
        let repositories = state.db.partition().repositories();
        let policy = &repositories.repository(repository).expect("it").policy;
        slates_db::catalog::RepositoryPolicy {
          version: policy.version + 1,
          ..policy.clone()
        }
      });
      registered(&Op::RepositoryPolicySet {
        repository,
        policy: set_again,
      });
      assert!(shared_reply(WireCmd::Capabilities).is_some());
      push(repository, &bundle(2)).await;
      assert_eq!(discovery(), answered(2));
      assert_eq!(shared_reply(WireCmd::Capabilities), None);

      let root = |node: &[u8]| (2, node.to_vec());
      let (phase, node) = root(&made[1].node);
      changed(repository, StateChange::PhaseRootAdded { phase, node });
      capabilities_cached_elsewhere(repository, CAPABILITIES);
      let before = republished();
      push(repository, &bundle(3)).await;
      assert_eq!(discovery(), (None, None));
      assert_eq!(shared_reply(WireCmd::Capabilities), None);
      assert_eq!(republished(), before);

      capabilities_cached_elsewhere(repository, b"batch branchmap getbundle known lookup");
      let (phase, node) = root(&made[1].node);
      changed(repository, StateChange::PhaseRootRemoved { phase, node });
      push(repository, &bundle(4)).await;
      assert_eq!(discovery(), answered(4));
      assert_eq!(shared_reply(WireCmd::Capabilities), None);
      assert_eq!(republished(), before + 2);
    });
  }
}
