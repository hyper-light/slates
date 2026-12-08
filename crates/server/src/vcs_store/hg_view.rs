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

use core::cell::{Cell, RefCell};
use core::mem::size_of;
use std::borrow::Cow;
use std::collections::VecDeque;

use slates_db::catalog::RepositoryId;
use slates_hg::index::{HgIndex, Log};
use slates_hg::phases::{Phase, PhaseHead};
use slates_hg::push::Outcome;
use slates_hg::push::held::IndexHeld;
use slates_hg::serve::getbundle::{
  CachedStreamCaches, CachedStreamLookup, ChangelogEntry, FileEntry, Given, Linked, LogRowEntry,
  Logged, Store, StoredDelta, WholeLog,
};
use slates_hg::serve::indexed::{Indexed, State};
use slates_hg::serve::{Refusal as ServeRefusal, Repository as HgRepository, Rev};
use slates_hg::{Admission, Node, PastAdmission};

use slates_vcs::ContentStore;

use crate::repository::hg_push::{self, BOOKMARK_TAG, Pushing, bookmark_of};
use crate::state::ShardState;
use crate::vcs_http::hg::HgStores;

/// Counter: a Mercurial repository whose view could not be made (a marker or changelog row its store cannot read, or a
/// view past the request's room), answered as not served. Format: a counter name in the status report.
pub(crate) const UNMADE: &str = "vcs_store.hg_view.unmade";

/// The daemon's lender (module docs): the served views of the Mercurial repositories this shard's map holds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ServedViews;

impl HgStores for ServedViews {
  type Store<'s> = ServedView<'s>;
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
    crate::state::with_state(|state| lend_served_held_in(state, hold, room, step)).flatten()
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
    crate::state::with_state(|state| lend_served_in(state, id, room, step)).flatten()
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
    let outcome = hg_push::unbundle(id, pushing, room).await;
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
    answer_store_wants(wants, id).await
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
/// Counter: zstd revlog frames decoded on a fetch by reusing `Walk`'s `DCtx` (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const DECODE_DCTX_REUSES: &str = "vcs_store.hg_fetch_decode_dctx_reuses";
/// Counter: compressed revlog chunks decoded on a fetch into a reused scratch buffer (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const DECODE_SCRATCH_REUSES: &str = "vcs_store.hg_fetch_decode_scratch_reuses";
/// Counter: `stream2` clones that reused a generation-keyed `[c]` cache snapshot (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const STREAM_CACHE_HITS: &str = "vcs_store.hg_stream_cache_hits";
/// Counter: `stream2` clones that missed the generation-keyed `[c]` cache memo.
/// Format: a counter name in the status report.
pub(crate) const STREAM_CACHE_MISSES: &str = "vcs_store.hg_stream_cache_misses";
/// Counter: `Want::Texts` log reads answered directly from the committed tip-log BLAKE3 cache
/// without round-tripping to `slates-store` (non-vacuity). Format: a counter name in the status
/// report.
pub(crate) const TIP_LOG_CACHE_HITS: &str = "vcs_store.hg_tip_log_cache_hits";
/// Counter: `Want::Texts` asks that missed the committed tip-log cache and queried `slates-store`.
/// Format: a counter name in the status report.
pub(crate) const TIP_LOG_CACHE_MISSES: &str = "vcs_store.hg_tip_log_cache_misses";

/// Counts one turn of a fetch's streamed answer ([`STREAM_TURNS`]) on the shard serving it, and the chunks its thread
/// compressed since the last turn ([`COMPRESS_COUNT_NS`] and its siblings); nothing off a shard.
pub(crate) fn turn_taken() {
  let chunks = slates_hg::revlog_chunk::take_counts();
  let decoded = slates_hg::serve::getbundle::take_decode_counts();
  let _ = crate::state::with_state(|state| {
    state.count(STREAM_TURNS, 1);
    let decompress_ns = chunks.decode.ns.saturating_add(decoded.ns);
    let decompress_plain = chunks
      .decode
      .plain_bytes
      .saturating_add(decoded.plain_bytes);
    for (name, by) in [
      (COMPRESS_COUNT_NS, chunks.count.ns),
      (COMPRESS_SEND_NS, chunks.send.ns),
      (COMPRESS_SEND_PLAIN_BYTES, chunks.send.plain_bytes),
      (COMPRESS_SEND_STORED_BYTES, chunks.send.stored_bytes),
      (STREAM_SEND_KEPT_BYTES, chunks.kept.stored_bytes),
      (DECOMPRESS_NS, decompress_ns),
      (DECOMPRESS_PLAIN_BYTES, decompress_plain),
      (DECODE_DCTX_REUSES, decoded.dctx_reuses),
      (DECODE_SCRATCH_REUSES, decoded.scratch_reuses),
    ] {
      if by > 0 {
        state.count(name, by);
      }
    }
    let decode_most = chunks.decode_most.max(decoded.most_bytes);
    if decode_most > 0 {
      state.count_max(DECOMPRESS_BYTES_MOST, decode_most);
    }
    flush_stream_cache_counts(state);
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

/// [`answer_store_wants_on`] with its refusal typed: every want answered, or why one was not.
pub(crate) async fn answered_store_wants_on<L, W>(
  lender: &mut L,
  wants: &mut W,
  id: RepositoryId,
) -> Result<(), StoreUnanswered>
where
  L: crate::vcs_http::git::ShardLender,
  W: slates_hg::render::StoreWants + ?Sized,
{
  use slates_hg::render::Want;
  let repository = u128::from_be_bytes(id.bytes);
  while let Some(want) = wants.wants().cloned() {
    let asked_at = slates_rt::futures::now_ns();
    let Some((disk, step, namespace)) = lender.lend(|state| {
      (
        state.vcs_disk.clone(),
        text_bytes_a_step(state),
        crate::vcs_http::hg_cache::daemon_namespace(state),
      )
    }) else {
      return Err(StoreUnanswered::ShardGone);
    };
    let Some(disk) = disk else {
      // A daemon holding no store keeps no revision: a rows' want is answered none, any other refused.
      let Want::Rows { logs } = want else {
        return Err(StoreUnanswered::NoStore);
      };
      wants.give_rows(
        logs
          .iter()
          .map(|(_, nodes)| vec![None; nodes.len()])
          .collect(),
      );
      continue;
    };
    // Read before the answer, which ends the want it names.
    let logs = wants.reads_logs();
    let (tags, bases) = (wants.reads_tags(), wants.reads_bases());
    let (whole, asks, cache_hit) =
      answer_want_cached(&disk, (namespace, repository), (want, step), wants).await?;
    let waited = slates_rt::futures::now_ns().saturating_sub(asked_at);
    let owner = slates_store::owner::take_read_waits();
    let _ = lender.lend(|state| {
      count_answered_want(
        state,
        (step, waited, &owner),
        (whole, asks, cache_hit),
        (tags, bases, logs),
      );
    });
  }
  Ok(())
}

/// Answers one `want`, serving `Want::Texts` directly from the bounded BLAKE3 tip-log cache when
/// every requested identity is resident, else delegating to [`answer_one`] on `disk`.
async fn answer_want_cached<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  (namespace, repository): (u64, u128),
  (want, step): (slates_hg::render::Want, u64),
  wants: &mut W,
) -> Result<(u64, TextAsks, Option<bool>), StoreUnanswered> {
  if let slates_hg::render::Want::Texts { ref texts, most } = want {
    if let Some(whole) = try_answer_tip_log_cache((namespace, repository), texts, most, wants) {
      return Ok((whole, TextAsks::default(), Some(true)));
    }
    let (whole, asks) = answer_one(disk, repository, (want, step), wants).await?;
    return Ok((whole, asks, Some(false)));
  }
  let (whole, asks) = answer_one(disk, repository, (want, step), wants).await?;
  Ok((whole, asks, None))
}

/// Records shard counters for one answered store want.
fn count_answered_want(
  state: &mut ShardState,
  (step, waited, owner): (u64, u64, &slates_store::owner::AskWaits),
  (whole, asks, cache_hit): (u64, TextAsks, Option<bool>),
  (tags, bases, logs): (bool, bool, bool),
) {
  state.count(STORE_ASKS, 1);
  state.count(STORE_ASK_STEP_BYTES, step);
  state.count(STORE_WAIT_NS, waited);
  count_owner_waits(state, owner);
  state.count(TEXT_REQUESTS, asks.requests);
  state.count_max(TEXT_COPIED_MOST_BYTES, asks.most_copied);
  match cache_hit {
    Some(true) => state.count(TIP_LOG_CACHE_HITS, 1),
    Some(false) => state.count(TIP_LOG_CACHE_MISSES, 1),
    None => {}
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
    let (_, asks) = answer_one(disk, repository, (want, step), wants)
      .await
      .ok()?;
    asked.requests = asked.requests.saturating_add(asks.requests);
    asked.most_copied = asked.most_copied.max(asks.most_copied);
  }
  Some(asked)
}

/// Answers one `want` of `repository` from `disk` into `wants`, the owner copying at most `step` bytes a request: the
/// whole texts it gave (zero for any other want) and what it asked of the owner, or none where the store refused or
/// was gone.
async fn answer_one<W: slates_hg::render::StoreWants + ?Sized>(
  disk: &slates_store::owner::StoreHandle,
  repository: u128,
  (want, step): (slates_hg::render::Want, u64),
  wants: &mut W,
) -> Result<(u64, TextAsks), StoreUnanswered> {
  use slates_hg::render::{StoredPlace, StoredRevision, Want};
  match want {
    Want::Rows { logs } => {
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
      Ok((0, TextAsks::default()))
    }
    Want::Chunks { places } => {
      let asked = places
        .iter()
        .map(|place| slates_store::texts::Place {
          payload: place.payload,
          offset: place.offset,
          len: place.len,
        })
        .collect();
      let chunks = disk.places(asked).await.map_err(StoreUnanswered::Owner)?;
      wants.give_chunks(chunks);
      Ok((0, TextAsks::default()))
    }
    Want::Texts { texts, most } => {
      match texts_made(disk, repository, &texts, (most, step)).await? {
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
  /// Repository cache epoch captured synchronously at `hold_in` (`hg_cache::current_epoch`),
  /// preventing a stale pre-policy/pre-phase/pre-obsmarker `stream2` clone from evicting a newer
  /// post-mutation `STREAM_CACHE_MEMO` entry.
  cache_epoch: u64,
  /// Lazily computed `stream2` `[c]` cache key cached once across every turn of this held fetch.
  stream_cache_key: Cell<Option<StreamCacheKey>>,
  /// Exclusive in-flight `stream2` `[c]` capture claim held by this fetch, released on save or drop.
  stream_capture_claim: Cell<Option<StreamCacheKey>>,
}

impl Generation {
  /// Gives the fork back on `state`, for a caller that holds the shard's state (the tests), which its drop cannot reach.
  #[cfg(test)]
  pub(crate) fn give_back(mut self, state: &mut ShardState) {
    if let Some(claim) = self.stream_capture_claim.take() {
      release_stream_cache_claim(&claim);
    }
    if let Some(stamp) = self.stamp.take() {
      release_fork(state, self.id, stamp);
    }
  }
}

impl Drop for Generation {
  /// Gives the fork back and, where its answer wrote anything, answers the fetch on its repository's usage row with those
  /// bytes (A-724 piece 3d). A generation held for a batch's lookup writes nothing and teaches nothing.
  fn drop(&mut self) {
    if let Some(claim) = self.stream_capture_claim.take() {
      release_stream_cache_claim(&claim);
    }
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
  let cache_epoch = crate::vcs_http::hg_cache::current_epoch(id);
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
    cache_epoch,
    stream_cache_key: Cell::new(None),
    stream_capture_claim: Cell::new(None),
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

/// Exact version key for a repository's synthesized `stream2` `[c]` cache files (`branch2-base`,
/// optional `branch2-served`, `rbc-names-v2`, `rbc-revs-v2`): any push, index mutation, phase
/// root move, obsolescence marker addition, publishing toggle, visibility change, or host-epoch
/// rotation produces a distinct key and invalidates automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StreamCacheKey {
  /// Active daemon instance + `host_epoch` namespace (`hg_cache::daemon_namespace`).
  namespace: u64,
  /// Repository id.
  repository: RepositoryId,
  /// Repository generation (`store.generation`) + index mutation stamp (`index.stamp()`).
  stamp: (u64, u64),
  /// Whether the repository publishes (`record.policy.hg_publishing`).
  publishing: bool,
  /// BLAKE3 digest over the register's ordered phase roots.
  phases_digest: [u8; 32],
  /// BLAKE3 digest over the register's obsolescence markers and index marker bytes length.
  markers_digest: [u8; 32],
  /// Hidden changeset count (`changelog_len - served_count`).
  hidden_count: u64,
}

/// Deterministic BLAKE3 digest of `roots` (`(phase, node)` pairs).
fn hash_phase_roots(roots: &[PhaseHead]) -> [u8; 32] {
  let mut hasher = blake3::Hasher::new();
  hasher.update(&(u64::try_from(roots.len()).unwrap_or(u64::MAX)).to_le_bytes());
  for root in roots {
    hasher.update(&root.phase.number().to_le_bytes());
    hasher.update(&root.node);
  }
  *hasher.finalize().as_bytes()
}

/// Deterministic BLAKE3 digest of `markers` and the index's stored marker byte length.
fn hash_markers(markers: &[Vec<u8>], index_markers_len: u64) -> [u8; 32] {
  let mut hasher = blake3::Hasher::new();
  hasher.update(&index_markers_len.to_le_bytes());
  hasher.update(&(u64::try_from(markers.len()).unwrap_or(u64::MAX)).to_le_bytes());
  for marker in markers {
    hasher.update(&(u64::try_from(marker.len()).unwrap_or(u64::MAX)).to_le_bytes());
    hasher.update(marker);
  }
  *hasher.finalize().as_bytes()
}

/// Stored record inside [`StreamCacheMemo`] with exact accounted struct + heap-capacity bytes.
struct StreamCacheMemoEntry {
  key: StreamCacheKey,
  value: CachedStreamCaches,
  accounted_bytes: usize,
}

/// Bounded per-shard LRU memo of synthesized `stream2` `[c]` cache snapshots and active in-flight
/// capture claims (R2: thread-local, zero `Arc`/`Mutex`; R3: capped by
/// `hg_cache::small_cache_cap_bytes`).
#[derive(Default)]
struct StreamCacheMemo {
  entries: VecDeque<StreamCacheMemoEntry>,
  bytes: usize,
  in_flight: Vec<(StreamCacheKey, usize)>,
  in_flight_bytes: usize,
  claims_granted: u64,
  completed_saves: u64,
  #[cfg(test)]
  clones: u64,
}

impl StreamCacheMemo {
  /// Exact inline + heap-capacity byte footprint of one [`StreamCacheMemoEntry`].
  fn entry_bytes(value: &CachedStreamCaches) -> usize {
    size_of::<StreamCacheMemoEntry>().saturating_add(value.heap_capacity_bytes())
  }

  /// Byte footprint reserved for one active in-flight capture of `payload_bytes`.
  fn claim_bytes(payload_bytes: u64) -> usize {
    size_of::<(StreamCacheKey, usize)>()
      .saturating_add(usize::try_from(payload_bytes).unwrap_or(usize::MAX))
  }

  /// Returns the cached snapshot for `key` and promotes it to MRU when its admission footprint
  /// fits within `max_bytes`; returns [`CachedStreamLookup::TooLarge`] without cloning when an
  /// entry exists but exceeds `max_bytes`, or [`CachedStreamLookup::Miss`] when absent.
  fn get(&mut self, key: &StreamCacheKey, max_bytes: u64) -> CachedStreamLookup {
    let Some(pos) = self.entries.iter().position(|entry| entry.key == *key) else {
      return CachedStreamLookup::Miss;
    };
    let fits = self
      .entries
      .get(pos)
      .and_then(|entry| entry.value.admission_bytes())
      .is_some_and(|needed| needed <= max_bytes);
    if !fits {
      return CachedStreamLookup::TooLarge;
    }
    let Some(found) = self.entries.remove(pos) else {
      return CachedStreamLookup::Miss;
    };
    let cloned = found.value.clone();
    #[cfg(test)]
    {
      self.clones = self.clones.saturating_add(1);
    }
    self.entries.push_back(found);
    CachedStreamLookup::Hit(cloned)
  }

  /// Claims exclusive in-flight capture rights for `key` within `cap_bytes`; returns `false` if
  /// `key` is already being captured on this shard or total in-flight capture bytes exceed `cap_bytes`.
  fn try_claim(&mut self, key: StreamCacheKey, payload_bytes: u64, cap_bytes: usize) -> bool {
    if self.in_flight.iter().any(|(active, _)| active == &key) {
      return false;
    }
    let claim_len = Self::claim_bytes(payload_bytes);
    if self.in_flight_bytes.saturating_add(claim_len) > cap_bytes {
      return false;
    }
    self.in_flight_bytes = self.in_flight_bytes.saturating_add(claim_len);
    self.in_flight.push((key, claim_len));
    self.claims_granted = self.claims_granted.saturating_add(1);
    true
  }

  /// Releases the in-flight capture claim for `key`, if active.
  fn release_claim(&mut self, key: &StreamCacheKey) {
    if let Some(pos) = self.in_flight.iter().position(|(active, _)| active == key) {
      let (_, claim_len) = self.in_flight.swap_remove(pos);
      self.in_flight_bytes = self.in_flight_bytes.saturating_sub(claim_len);
    }
  }

  /// Inserts `(key, value)` within `cap_bytes` after shrinking excess capacity, replacing any
  /// older entry for `(namespace, repository)` and evicting LRU entries while above budget.
  fn put(&mut self, key: StreamCacheKey, mut value: CachedStreamCaches, cap_bytes: usize) {
    value.shrink_to_fit();
    let len = Self::entry_bytes(&value);
    if len > cap_bytes {
      return;
    }
    self.remove_repo(key.namespace, key.repository);
    while self.bytes.saturating_add(len) > cap_bytes {
      let Some(old) = self.entries.pop_front() else {
        break;
      };
      self.bytes = self.bytes.saturating_sub(old.accounted_bytes);
    }
    self.bytes = self.bytes.saturating_add(len);
    self.completed_saves = self.completed_saves.saturating_add(1);
    self.entries.push_back(StreamCacheMemoEntry {
      key,
      value,
      accounted_bytes: len,
    });
  }

  /// Evicts all entries belonging to `(namespace, repository)`.
  fn remove_repo(&mut self, namespace: u64, repository: RepositoryId) {
    let mut idx = 0usize;
    while let Some(entry) = self.entries.get(idx) {
      if entry.key.namespace == namespace && entry.key.repository == repository {
        if let Some(removed) = self.entries.remove(idx) {
          self.bytes = self.bytes.saturating_sub(removed.accounted_bytes);
        }
      } else {
        idx = idx.saturating_add(1);
      }
    }
  }

  /// Evicts all cached entries for `repository` across every namespace (delete/takeover/readmission).
  fn remove_all_for_repo(&mut self, repository: RepositoryId) {
    let mut idx = 0usize;
    while let Some(entry) = self.entries.get(idx) {
      if entry.key.repository == repository {
        if let Some(removed) = self.entries.remove(idx) {
          self.bytes = self.bytes.saturating_sub(removed.accounted_bytes);
        }
      } else {
        idx = idx.saturating_add(1);
      }
    }
  }
}

/// Thread-local hit/miss deltas for [`STREAM_CACHE_MEMO`], flushed into shard counters.
#[derive(Clone, Copy, Default)]
struct StreamCacheDeltas {
  hits: u64,
  misses: u64,
}

/// One committed head changelog or manifest text cached by its cryptographic BLAKE3 identity.
pub(crate) struct TipLogEntry {
  /// Manifest node when this entry is a manifest text (`None` for changelog texts), enabling
  /// 1-hop delta reconstruction of subsequent incremental push manifests before `settle_run`.
  pub(crate) manifest_node: Option<Node>,
  /// Plain BLAKE3 identity of `text` (matching `slates-store` `TextEntry::text`).
  pub(crate) identity: [u8; 32],
  /// Full decoded changelog or manifest text bytes.
  pub(crate) text: Vec<u8>,
}

/// Stored record inside [`TipLogCache`] with exact accounted struct + text-capacity bytes.
struct CachedTipLog {
  namespace: u64,
  repository: u128,
  manifest_node: Option<Node>,
  identity: [u8; 32],
  text: Vec<u8>,
  accounted_bytes: usize,
}

/// Bounded per-shard LRU cache of committed tip changelog/manifest texts keyed by cryptographic
/// `(daemon_namespace, repository, blake3_identity)` (R2: thread-local, zero `Arc`/`Mutex`; R3:
/// capped by `hg_cache::small_cache_cap_bytes`). Eliminates cold delta-chain reconstruction in
/// `slates-store` on the first incremental push after a large push while keeping zero windows
/// resident in `ContentStore` (Goal 93 C1 (1) P5).
#[derive(Default)]
struct TipLogCache {
  entries: VecDeque<CachedTipLog>,
  bytes: usize,
}

impl TipLogCache {
  /// Exact inline + heap-capacity byte footprint of one [`CachedTipLog`].
  fn entry_bytes(capacity: usize) -> usize {
    size_of::<CachedTipLog>().saturating_add(capacity)
  }

  /// Removes all cached tip logs for `(namespace, repository)`.
  fn remove_repo(&mut self, namespace: u64, repository: u128) {
    let mut idx = 0usize;
    while let Some(entry) = self.entries.get(idx) {
      if entry.namespace == namespace && entry.repository == repository {
        if let Some(removed) = self.entries.remove(idx) {
          self.bytes = self.bytes.saturating_sub(removed.accounted_bytes);
        }
      } else {
        idx = idx.saturating_add(1);
      }
    }
  }

  /// Removes all cached tip logs for `repository` across every namespace (delete/takeover/readmission).
  fn remove_all_for_repo(&mut self, repository: u128) {
    let mut idx = 0usize;
    while let Some(entry) = self.entries.get(idx) {
      if entry.repository == repository {
        if let Some(removed) = self.entries.remove(idx) {
          self.bytes = self.bytes.saturating_sub(removed.accounted_bytes);
        }
      } else {
        idx = idx.saturating_add(1);
      }
    }
  }

  /// Replaces `(namespace, repository)`'s tip-log entries with `entries`, shrinking each text and
  /// charging struct + capacity bytes strictly within `cap_bytes` (so 0-byte manifests remain
  /// bounded by eviction).
  fn replace_repo(
    &mut self,
    (namespace, repository): (u64, u128),
    entries: Vec<TipLogEntry>,
    cap_bytes: usize,
  ) {
    self.remove_repo(namespace, repository);
    for mut item in entries {
      item.text.shrink_to_fit();
      let len = Self::entry_bytes(item.text.capacity());
      if len > cap_bytes {
        continue;
      }
      while self.bytes.saturating_add(len) > cap_bytes {
        let Some(old) = self.entries.pop_front() else {
          break;
        };
        self.bytes = self.bytes.saturating_sub(old.accounted_bytes);
      }
      self.bytes = self.bytes.saturating_add(len);
      self.entries.push_back(CachedTipLog {
        namespace,
        repository,
        manifest_node: item.manifest_node,
        identity: item.identity,
        text: item.text,
        accounted_bytes: len,
      });
    }
  }

  /// Whether every BLAKE3 identity in `texts` is currently cached for `(namespace, repository)`.
  fn contains_all(&self, namespace: u64, repository: u128, texts: &[[u8; 32]]) -> bool {
    texts.iter().all(|identity| {
      self.entries.iter().any(|entry| {
        entry.namespace == namespace
          && entry.repository == repository
          && entry.identity == *identity
      })
    })
  }

  /// Looks up `(namespace, repository, identity)` and promotes it to MRU.
  fn get_by_identity(
    &mut self,
    namespace: u64,
    repository: u128,
    identity: &[u8; 32],
  ) -> Option<&[u8]> {
    let pos = self.entries.iter().position(|entry| {
      entry.namespace == namespace && entry.repository == repository && entry.identity == *identity
    })?;
    let found = self.entries.remove(pos)?;
    self.entries.push_back(found);
    self.entries.back().map(|entry| entry.text.as_slice())
  }

  /// Looks up a cached committed manifest text by `(namespace, repository, manifest_node)`.
  fn get_manifest_by_node(&self, namespace: u64, repository: u128, node: Node) -> Option<Vec<u8>> {
    self
      .entries
      .iter()
      .find(|entry| {
        entry.namespace == namespace
          && entry.repository == repository
          && entry.manifest_node == Some(node)
      })
      .map(|entry| entry.text.clone())
  }
}

thread_local! {
  static STREAM_CACHE_MEMO: RefCell<StreamCacheMemo> = RefCell::new(StreamCacheMemo::default());
  static STREAM_CACHE_DELTAS: Cell<StreamCacheDeltas> = const {
    Cell::new(StreamCacheDeltas { hits: 0, misses: 0 })
  };
  static TIP_LOG_CACHE: RefCell<TipLogCache> = RefCell::new(TipLogCache::default());
}

/// Evicts all shard-local [`STREAM_CACHE_MEMO`] and [`TIP_LOG_CACHE`] entries belonging to
/// repository `id` (wired into `hg_cache::invalidate_repo` and `hg_cache::invalidate_repo_in`).
pub(crate) fn invalidate_repo_caches(id: RepositoryId) {
  STREAM_CACHE_MEMO.with(|cell| {
    if let Ok(mut memo) = cell.try_borrow_mut() {
      memo.remove_all_for_repo(id);
    }
  });
  let repo = u128::from_be_bytes(id.bytes);
  TIP_LOG_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.remove_all_for_repo(repo);
    }
  });
}

/// Releases an in-flight stream-cache capture claim on this shard.
fn release_stream_cache_claim(key: &StreamCacheKey) {
  STREAM_CACHE_MEMO.with(|cell| {
    if let Ok(mut memo) = cell.try_borrow_mut() {
      memo.release_claim(key);
    }
  });
}

/// Flushes accumulated thread-local `StreamCacheMemo` hit/miss deltas into `state`.
fn flush_stream_cache_counts(state: &mut ShardState) {
  let deltas = STREAM_CACHE_DELTAS.with(|cell| cell.replace(StreamCacheDeltas::default()));
  if deltas.hits > 0 {
    state.count(STREAM_CACHE_HITS, deltas.hits);
  }
  if deltas.misses > 0 {
    state.count(STREAM_CACHE_MISSES, deltas.misses);
  }
}

/// Records one `StreamCacheMemo` hit or miss in thread-local deltas.
fn note_stream_cache_lookup(hit: bool) {
  STREAM_CACHE_DELTAS.with(|cell| {
    let mut now = cell.get();
    if hit {
      now.hits = now.hits.saturating_add(1);
    } else {
      now.misses = now.misses.saturating_add(1);
    }
    cell.set(now);
  });
}

/// Replaces `id`'s cached committed tip changelog and manifest texts in the shard-local BLAKE3
/// tip-log cache, bounded by `hg_cache::small_cache_cap_bytes(state)`.
pub(crate) fn replace_repo_tip_logs(
  state: &ShardState,
  id: RepositoryId,
  entries: Vec<TipLogEntry>,
) {
  let namespace = crate::vcs_http::hg_cache::daemon_namespace(state);
  let repo = u128::from_be_bytes(id.bytes);
  let cap = crate::vcs_http::hg_cache::small_cache_cap_bytes(state);
  TIP_LOG_CACHE.with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      cache.replace_repo((namespace, repo), entries, cap);
    }
  });
}

/// Returns a previously cached committed manifest text for `(id, node)` if present on this shard.
pub(crate) fn cached_manifest_text_by_node(
  state: &ShardState,
  id: RepositoryId,
  node: Node,
) -> Option<Vec<u8>> {
  let namespace = crate::vcs_http::hg_cache::daemon_namespace(state);
  let repo = u128::from_be_bytes(id.bytes);
  TIP_LOG_CACHE.with(|cell| {
    cell
      .try_borrow()
      .ok()
      .and_then(|cache| cache.get_manifest_by_node(namespace, repo, node))
  })
}

/// Serves `Want::Texts { texts, most }` directly from [`TIP_LOG_CACHE`] when every requested
/// BLAKE3 identity is cached; probes before allocating so misses perform zero heap allocations.
fn try_answer_tip_log_cache<W: slates_hg::render::StoreWants + ?Sized>(
  (namespace, repository): (u64, u128),
  texts: &[[u8; 32]],
  most: u64,
  wants: &mut W,
) -> Option<u64> {
  if texts.is_empty() {
    return None;
  }
  let resolved = TIP_LOG_CACHE.with(|cell| {
    let mut cache = cell.try_borrow_mut().ok()?;
    if !cache.contains_all(namespace, repository, texts) {
      return None;
    }
    let mut total = 0_u64;
    let mut out = Vec::with_capacity(texts.len());
    for identity in texts {
      let bytes = cache.get_by_identity(namespace, repository, identity)?;
      let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
      total = total.saturating_add(len);
      if total > most {
        return Some(MadeTexts::Past);
      }
      out.push(bytes.to_vec());
    }
    Some(MadeTexts::Made(out))
  })?;
  match resolved {
    MadeTexts::Past => {
      wants.texts_past();
      Some(0)
    }
    MadeTexts::Made(made) => {
      let whole = u64::try_from(made.len()).unwrap_or(u64::MAX);
      wants.give_texts(made);
      Some(whole)
    }
  }
}

/// Lifetime backing of [`LazyStreamCache`]: either a held [`Generation`] (spanning all turns of
/// a streamed fetch and owning an RAII in-flight capture claim) or an ephemeral single-step view
/// (which may read existing memo snapshots but never claims an in-flight capture).
enum StreamCacheSlots<'s> {
  /// Backed by a held [`Generation`] across streamed turns.
  Held {
    key: &'s Cell<Option<StreamCacheKey>>,
    claim: &'s Cell<Option<StreamCacheKey>>,
  },
  /// Single-step ephemeral lend; never acquires an in-flight capture claim.
  Ephemeral { key: Cell<Option<StreamCacheKey>> },
}

/// Lazy `stream2` `[c]` cache memo context attached to [`ServedView`]: avoids eager BLAKE3 hashing
/// on non-`stream2` commands and caches the computed [`StreamCacheKey`] once per [`Generation`].
struct LazyStreamCache<'s> {
  namespace: u64,
  repository: RepositoryId,
  stamp: (u64, u64),
  is_current_stamp: bool,
  register: &'s Register,
  index: &'s HgIndex,
  content: &'s ContentStore,
  cap: usize,
  slots: StreamCacheSlots<'s>,
}

impl LazyStreamCache<'_> {
  /// Returns the key slot (held across turns when lent via [`Generation`], else view-local).
  fn key_slot(&self) -> &Cell<Option<StreamCacheKey>> {
    match &self.slots {
      StreamCacheSlots::Held { key, .. } => key,
      StreamCacheSlots::Ephemeral { key } => key,
    }
  }

  /// Returns the capture claim slot owned by [`Generation`], or `None` on ephemeral views.
  fn claim_slot(&self) -> Option<&Cell<Option<StreamCacheKey>>> {
    match &self.slots {
      StreamCacheSlots::Held { claim, .. } => Some(claim),
      StreamCacheSlots::Ephemeral { .. } => None,
    }
  }

  /// Computes [`StreamCacheKey`] once on first `stream2` demand and caches it in [`Self::key_slot`].
  fn key(&self, served_count: Rev) -> StreamCacheKey {
    if let Some(cached) = self.key_slot().get() {
      return cached;
    }
    let cl_len = u64::from(self.index.len(self.content, Log::Changelog));
    let key = StreamCacheKey {
      namespace: self.namespace,
      repository: self.repository,
      stamp: self.stamp,
      publishing: self.register.publishing,
      phases_digest: hash_phase_roots(&self.register.roots),
      markers_digest: hash_markers(&self.register.markers, self.index.markers_len(self.content)),
      hidden_count: cl_len.saturating_sub(u64::from(served_count)),
    };
    self.key_slot().set(Some(key));
    key
  }
}

/// Served Mercurial view lent by [`ServedViews`], pairing [`Indexed<'s>`] with its lazy
/// generation-keyed `stream2` `[c]` cache memo context.
pub(crate) struct ServedView<'s> {
  inner: Indexed<'s>,
  stream_cache: LazyStreamCache<'s>,
}

impl HgRepository for ServedView<'_> {
  fn count(&self) -> Rev {
    self.inner.count()
  }

  fn node(&self, rev: Rev) -> Option<Node> {
    self.inner.node(rev)
  }

  fn rev(&self, node: &Node) -> Option<Rev> {
    self.inner.rev(node)
  }

  fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
    self.inner.parents(rev)
  }

  fn branch(&self, rev: Rev) -> &[u8] {
    self.inner.branch(rev)
  }

  fn closes(&self, rev: Rev) -> bool {
    self.inner.closes(rev)
  }

  fn maintained_branch_heads(&self) -> Option<Vec<Rev>> {
    self.inner.maintained_branch_heads()
  }

  fn maintained_topological_heads(&self) -> Option<Vec<Rev>> {
    self.inner.maintained_topological_heads()
  }

  fn changesets_prefixed(&self, prefix: (&[u8], Option<u8>), most: usize) -> Option<Vec<Node>> {
    self.inner.changesets_prefixed(prefix, most)
  }

  fn phase(&self, rev: Rev) -> Phase {
    self.inner.phase(rev)
  }

  fn publishing(&self) -> bool {
    self.inner.publishing()
  }

  fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
    self.inner.bookmarks()
  }

  fn draft_roots(&self) -> impl Iterator<Item = Node> {
    self.inner.draft_roots()
  }

  fn tags_file(&self, rev: Rev, admission: &mut Admission) -> Result<Option<Node>, ServeRefusal> {
    self.inner.tags_file(rev, admission)
  }

  fn manifest_not_at_hand(&self, rev: Rev) -> Option<(Node, u64)> {
    self.inner.manifest_not_at_hand(rev)
  }

  fn markers(&self) -> impl Iterator<Item = slates_hg::obsmarkers::Marker<'_>> {
    self.inner.markers()
  }
}

impl Store for ServedView<'_> {
  fn rows_a_step(&self) -> u64 {
    self.inner.rows_a_step()
  }

  fn text_bytes_a_step(&self) -> u64 {
    self.inner.text_bytes_a_step()
  }

  fn step_copy(&self) -> slates_hg::render::StepCopy {
    self.inner.step_copy()
  }

  fn changeset_text(
    &self,
    rev: Rev,
    room: &mut Admission,
  ) -> Result<Option<Cow<'_, [u8]>>, PastAdmission> {
    self.inner.changeset_text(rev, room)
  }

  fn manifest(
    &self,
    node: &Node,
    room: &mut Admission,
  ) -> Result<Option<Logged<'_>>, PastAdmission> {
    self.inner.manifest(node, room)
  }

  fn file_entry(&self, path: &[u8], node: &Node) -> Option<FileEntry> {
    self.inner.file_entry(path, node)
  }

  fn stored_now(&self, want: &slates_hg::render::Want) -> Option<Given> {
    self.inner.stored_now(want)
  }

  fn manifest_linked(&self, position: u64) -> Option<Linked> {
    self.inner.manifest_linked(position)
  }

  fn file_linked_from(&self, from: (&[u8], u64)) -> Option<(Vec<u8>, u64, Linked)> {
    self.inner.file_linked_from(from)
  }

  fn manifest_delta(
    &self,
    position: u64,
    room: &mut Admission,
  ) -> Result<Option<StoredDelta<'_>>, PastAdmission> {
    self.inner.manifest_delta(position, room)
  }

  fn holds_manifest(&self, node: &Node) -> bool {
    self.inner.holds_manifest(node)
  }

  fn log_text_len(&self, log: WholeLog, node: &Node) -> Option<u64> {
    self.inner.log_text_len(log, node)
  }

  fn manifest_entry(&self, node: &Node) -> Option<FileEntry> {
    self.inner.manifest_entry(node)
  }

  fn serves_every_changeset(&self) -> bool {
    self.inner.serves_every_changeset()
  }

  fn streams(&self) -> bool {
    self.inner.streams()
  }

  fn revlogs(&self) -> Option<(&HgIndex, &ContentStore)> {
    self.inner.revlogs()
  }

  fn cached_stream_caches(&self, max_bytes: u64) -> CachedStreamLookup {
    let key = self.stream_cache.key(self.inner.count());
    STREAM_CACHE_MEMO.with(|cell| {
      cell
        .try_borrow_mut()
        .map_or(CachedStreamLookup::Miss, |mut memo| {
          memo.get(&key, max_bytes)
        })
    })
  }

  fn stream_cache_capture_cap(&self) -> u64 {
    u64::try_from(self.stream_cache.cap).unwrap_or(u64::MAX)
  }

  fn note_stream_cache_result(&self, hit: bool) {
    note_stream_cache_lookup(hit);
  }

  fn try_claim_stream_cache_capture(&self, bytes: u64) -> bool {
    if !self.stream_cache.is_current_stamp {
      return false;
    }
    let Some(slot) = self.stream_cache.claim_slot() else {
      return false;
    };
    if slot.get().is_some() {
      return false;
    }
    let key = self.stream_cache.key(self.inner.count());
    let claimed = STREAM_CACHE_MEMO.with(|cell| {
      cell
        .try_borrow_mut()
        .ok()
        .is_some_and(|mut memo| memo.try_claim(key, bytes, self.stream_cache.cap))
    });
    if claimed {
      slot.set(Some(key));
    }
    claimed
  }

  fn abort_stream_cache_capture(&self) {
    if let Some(claim) = self.stream_cache.claim_slot().and_then(Cell::take) {
      release_stream_cache_claim(&claim);
    }
  }

  fn save_stream_caches(&self, cached: CachedStreamCaches) {
    let Some(slot) = self.stream_cache.claim_slot() else {
      return;
    };
    if let Some(claim) = slot.take() {
      release_stream_cache_claim(&claim);
    }
    if !self.stream_cache.is_current_stamp {
      return;
    }
    let key = self.stream_cache.key(self.inner.count());
    let cap = self.stream_cache.cap;
    STREAM_CACHE_MEMO.with(|cell| {
      if let Ok(mut memo) = cell.try_borrow_mut() {
        memo.put(key, cached, cap);
      }
    });
  }

  fn changeset_meta(&self, rev: Rev) -> Option<(Node, u16)> {
    self.inner.changeset_meta(rev)
  }

  fn changelog_batch_from(
    &self,
    from: Rev,
    limit: usize,
    out: &mut Vec<ChangelogEntry>,
  ) -> Result<(), ServeRefusal> {
    self.inner.changelog_batch_from(from, limit, out)
  }

  fn manifest_batch_from(
    &self,
    from: u64,
    limit: usize,
    out: &mut Vec<LogRowEntry>,
  ) -> Result<(), ServeRefusal> {
    self.inner.manifest_batch_from(from, limit, out)
  }

  fn file_batch_from(
    &self,
    from: (&[u8], u64),
    limit: usize,
    out: &mut Vec<(Vec<u8>, Vec<LogRowEntry>)>,
  ) -> Result<usize, ServeRefusal> {
    self.inner.file_batch_from(from, limit, out)
  }
}

/// Runs `step` over repository `id`'s [`ServedView`] on `generation`, flushing memo counters.
fn lend_served_held_in<R>(
  state: &mut ShardState,
  generation: &Generation,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&ServedView<'s>, &mut Admission) -> R,
) -> Option<R> {
  let stamp = generation.stamp?;
  let made = super::lent_state(state, |state| {
    let (content, store) = state.vcs_stores.mercurial_ref(generation.id)?;
    let is_current_stamp = (store.generation, store.index.stamp()) == stamp
      && crate::vcs_http::hg_cache::current_epoch(generation.id) == generation.cache_epoch;
    let fork = state
      .vcs_stores
      .hg_forks
      .get(&generation.id)?
      .iter()
      .find(|fork| fork.stamp == stamp)?;
    let read = generation.register.state();
    let inner = Indexed::new(&fork.index, content, read, (step_copy(state), room)).ok()?;
    let view = ServedView {
      inner,
      stream_cache: LazyStreamCache {
        namespace: crate::vcs_http::hg_cache::daemon_namespace(state),
        repository: generation.id,
        stamp,
        is_current_stamp,
        register: &generation.register,
        index: &fork.index,
        content,
        cap: crate::vcs_http::hg_cache::small_cache_cap_bytes(state),
        slots: StreamCacheSlots::Held {
          key: &generation.stream_cache_key,
          claim: &generation.stream_capture_claim,
        },
      },
    };
    let stepped = step(&view, room);
    Some((stepped, view.inner.lends()))
  });
  flush_stream_cache_counts(state);
  let Some((made, lends)) = made else {
    crate::fleet::count_refusal_in(state, UNMADE);
    return None;
  };
  if lends.rebuilt > 0 {
    state.count(MANIFESTS_REBUILT, lends.rebuilt);
  }
  Some(made)
}

/// Runs `step` over repository `id`'s current [`ServedView`], flushing memo counters.
fn lend_served_in<R>(
  state: &mut ShardState,
  id: RepositoryId,
  room: &mut Admission,
  step: impl for<'s> FnOnce(&ServedView<'s>, &mut Admission) -> R,
) -> Option<R> {
  if !held(state, id) {
    return None;
  }
  let started = slates_rt::futures::now_ns();
  let made = super::lent_state(state, |state| {
    let (content, store) = state.vcs_stores.mercurial_ref(id)?;
    let register = register_of(state, id, room).ok()?;
    let read = register.state();
    let inner = Indexed::new(&store.index, content, read, (step_copy(state), room)).ok()?;
    let stamp = (store.generation, store.index.stamp());
    let view = ServedView {
      inner,
      stream_cache: LazyStreamCache {
        namespace: crate::vcs_http::hg_cache::daemon_namespace(state),
        repository: id,
        stamp,
        is_current_stamp: true,
        register: &register,
        index: &store.index,
        content,
        cap: crate::vcs_http::hg_cache::small_cache_cap_bytes(state),
        slots: StreamCacheSlots::Ephemeral {
          key: Cell::new(None),
        },
      },
    };
    Some(step(&view, room))
  });
  flush_stream_cache_counts(state);
  if made.is_none() {
    crate::fleet::count_refusal_in(state, UNMADE);
  }
  super::index_upkeep::looked_up(
    state,
    id,
    slates_rt::futures::now_ns().saturating_sub(started),
  );
  made
}

/// Reads `(claims_granted, completed_saves, in_flight_len, in_flight_bytes)` from
/// [`STREAM_CACHE_MEMO`] for edge deduplication tests.
#[cfg(test)]
pub(crate) fn stream_cache_memo_snapshot() -> (u64, u64, usize, usize) {
  STREAM_CACHE_MEMO.with(|cell| {
    let memo = cell.borrow();
    (
      memo.claims_granted,
      memo.completed_saves,
      memo.in_flight.len(),
      memo.in_flight_bytes,
    )
  })
}

/// Counts live `hg_forks` held on `state` for repository `id` for edge leak tests.
#[cfg(test)]
pub(crate) fn held_forks_count(state: &ShardState, id: RepositoryId) -> usize {
  state.vcs_stores.hg_forks.get(&id).map_or(0, Vec::len)
}

/// One decoded bundle2 part (`kind`, `params`, concatenated `payload`) for chunk-independent
/// byte-exact equality checks in stream2 tests.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DecodedBundle2Part {
  kind: Vec<u8>,
  params: Vec<(Vec<u8>, Vec<u8>)>,
  payload: Vec<u8>,
}

/// Decodes a bundle2 stream into [`DecodedBundle2Part`] entries so semantic equality assertions
/// verify exact headers, parameters (`filecount`, `bytecount`, `requirements`), and concatenated
/// payload bytes independently of step-quantum chunk framing boundaries.
#[cfg(test)]
pub(crate) fn decode_bundle2_parts(raw: &[u8]) -> Vec<DecodedBundle2Part> {
  let bundle =
    slates_hg::bundle2::Bundle2::decode(raw, &mut Admission::new(u64::MAX)).expect("bundle2");
  bundle
    .parts
    .iter()
    .enumerate()
    .map(|(idx, part)| {
      let params = part
        .params
        .iter()
        .map(|param| (param.key.to_vec(), param.value.to_vec()))
        .collect();
      let payload = bundle
        .payload_bytes(idx, &mut Admission::new(u64::MAX))
        .expect("part payload");
      DecodedBundle2Part {
        kind: part.kind.to_vec(),
        params,
        payload,
      }
    })
    .collect()
}

#[cfg(test)]
pub(crate) mod cache_memo_tests {
  use slates_db::catalog::{Principal, RepositoryId};
  use slates_hg::Admission;
  use slates_hg::serve::getbundle::{Answering, Asked};
  use slates_ipc::protocol::{ObjectFormat as WireFormat, ReplyBody, RequestBody, VcsTool};

  use super::{
    CachedTipLog, STREAM_CACHE_HITS, STREAM_CACHE_MEMO, STREAM_CACHE_MISSES, ServedViews,
    StreamCacheKey, StreamCacheMemo, TIP_LOG_CACHE, TIP_LOG_CACHE_HITS, TipLogCache, TipLogEntry,
    cached_manifest_text_by_node, replace_repo_tip_logs,
  };
  use crate::repository::svn_commit::tests::on;
  use crate::state::ShardState;
  use crate::vcs_http::hg::HgStores as _;
  use crate::verbs::dispatch;

  /// Adapter bridging [`Answering`] to `StoreWants` for driving `stream2` in unit tests.
  struct AnswerWants<'a>(&'a mut Answering);

  impl slates_hg::render::StoreWants for AnswerWants<'_> {
    fn wants(&self) -> Option<&slates_hg::render::Want> {
      self.0.wants()
    }

    fn give_rows(&mut self, rows: Vec<Vec<Option<slates_hg::render::StoredRevision>>>) {
      self.0.give(slates_hg::serve::getbundle::Given::Rows(rows));
    }

    fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
      self
        .0
        .give(slates_hg::serve::getbundle::Given::Chunks(chunks));
    }

    fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
      self
        .0
        .give(slates_hg::serve::getbundle::Given::Texts(texts));
    }

    fn texts_past(&mut self) {
      self.0.give(slates_hg::serve::getbundle::Given::TextsPast);
    }
  }

  /// Drives one full `stream2` `Answering` over `ServedViews` for `id`, returning the wire bytes.
  async fn run_stream2(id: RepositoryId) -> Vec<u8> {
    let mut stores = ServedViews;
    let mut room = Admission::new(1 << 24);
    let hold = stores.hold(id, &mut room).expect("hold generation");
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    };
    let mut answer = stores
      .lend_held(&hold, &mut room, |view, room| {
        Answering::begin(view, &asked, room)
      })
      .expect("lent begin")
      .expect("stream2 begin");
    let mut wire = Vec::new();
    loop {
      while answer.wants().is_some() {
        let mut wants = AnswerWants(&mut answer);
        assert!(stores.answer_wants((&hold, id, 1 << 20), &mut wants).await);
      }
      let mut step_room = Admission::new(1 << 22);
      let more = stores
        .lend_held(&hold, &mut step_room, |view, room| {
          answer.step(view, room, &mut wire)
        })
        .expect("lent step")
        .expect("stream2 step");
      if !more {
        break;
      }
    }
    wire
  }

  /// Counts a shard counter value on `state`.
  fn counter(state: &ShardState, name: &str) -> u64 {
    state.refusals.get(name).copied().unwrap_or(0)
  }

  /// Toggles `hg_publishing` on `name` through the standard `SetRepositoryPolicy` verb.
  fn toggle_publishing(state: &mut ShardState, owner: &Principal, name: &str, id: RepositoryId) {
    let (read, publishing) = state
      .db
      .partition()
      .repositories()
      .repository(id)
      .map(|rec| (rec.policy.version, rec.policy.hg_publishing))
      .expect("repository record");
    let reply = dispatch(
      state,
      1,
      owner,
      RequestBody::SetRepositoryPolicy {
        repository: name.to_owned(),
        read,
        rules: Vec::new(),
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: !publishing,
      },
    );
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  /// Deliverable #3 behavioral test: do run two `stream2` clones over the same unchanged view
  /// generation, then toggle `hg_publishing` and push a new changeset, running `stream2` after
  /// each mutation. Expect: clone #1 misses and captures, clone #2 hits `STREAM_CACHE_HITS` with
  /// byte-identical output, both the policy toggle and the push immediately invalidate (counting
  /// fresh misses and recomputing exact new bytes), and subsequent clones hit again.
  #[test]
  fn hg_stream_cache_memo_hits_on_unchanged_view_and_invalidates_on_policy_or_push() {
    let commits = [
      ("a.txt", "c0", b"base".as_slice(), None, "default"),
      ("b.txt", "c1", b"next".as_slice(), Some(0), "default"),
    ];
    let made = crate::repository::hg_push::tests::history_of(&commits);
    let first_push = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);
    let second_push = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[1]);

    crate::test_store::run_on_stored_shard(move || async move {
      let owner = Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let name = "hg-stream-memo";
      let id = crate::test_store::created(
        &owner,
        (
          name,
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;
      let force = slates_hg::push::check::HeadsArgument::Force;
      let mut push_room = Admission::new(1 << 24);
      let pushed =
        crate::repository::hg_push::unbundle(id, (&owner, &force, &first_push), &mut push_room)
          .await;
      assert!(matches!(
        pushed,
        Some(slates_hg::push::Outcome::Accepted(_))
      ));

      let before = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      let first = run_stream2(id).await;
      let after_first = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      assert_eq!(after_first.0, before.0, "first stream2 must miss");
      assert_eq!(
        after_first.1,
        before.1.saturating_add(1),
        "first miss counted"
      );

      let second = run_stream2(id).await;
      let after_second = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      assert_eq!(second, first, "memoized stream2 must be byte-identical");
      assert_eq!(
        after_second.0,
        after_first.0.saturating_add(1),
        "second stream2 must hit StreamCacheMemo"
      );

      on(|state| toggle_publishing(state, &owner, name, id));
      let after_toggle = run_stream2(id).await;
      let after_third = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      assert_eq!(
        after_third.1,
        after_second.1.saturating_add(1),
        "policy change must invalidate cached StreamCaches"
      );
      assert_eq!(run_stream2(id).await, after_toggle);

      let pushed2 =
        crate::repository::hg_push::unbundle(id, (&owner, &force, &second_push), &mut push_room)
          .await;
      assert!(matches!(
        pushed2,
        Some(slates_hg::push::Outcome::Accepted(_))
      ));
      let after_push = run_stream2(id).await;
      let after_fourth = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      assert_ne!(after_push, after_toggle, "new push changes stream2 payload");
      assert_eq!(
        after_fourth.1,
        after_third.1.saturating_add(1),
        "push must invalidate cached StreamCaches via generation/stamp bump"
      );
    });
  }

  /// Deliverable #3 budget-bound test: captures a real `CachedStreamCaches` snapshot via
  /// `run_stream2`, then verifies [`StreamCacheMemo`] strictly enforces its byte ceiling via LRU
  /// eviction and refuses entries larger than the ceiling.
  #[test]
  fn hg_stream_cache_memo_enforces_byte_budget_and_lru_eviction() {
    let commits = [("a.txt", "c0", b"base".as_slice(), None, "default")];
    let made = crate::repository::hg_push::tests::history_of(&commits);
    let push_bytes = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);

    crate::test_store::run_on_stored_shard(move || async move {
      let owner = Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let id = crate::test_store::created(
        &owner,
        (
          "hg-stream-budget",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;
      let force = slates_hg::push::check::HeadsArgument::Force;
      let mut push_room = Admission::new(1 << 24);
      let pushed =
        crate::repository::hg_push::unbundle(id, (&owner, &force, &push_bytes), &mut push_room)
          .await;
      assert!(matches!(
        pushed,
        Some(slates_hg::push::Outcome::Accepted(_))
      ));
      let _ = run_stream2(id).await;
      let mut snapshot = STREAM_CACHE_MEMO.with(|cell| {
        cell
          .borrow()
          .entries
          .iter()
          .find(|entry| entry.key.repository == id)
          .map(|entry| entry.value.clone())
          .expect("captured snapshot")
      });
      snapshot.shrink_to_fit();
      let snap_bytes = usize::try_from(snapshot.byte_len()).expect("size");
      let entry_bytes = StreamCacheMemo::entry_bytes(&snapshot);
      assert!(snap_bytes > 0);
      assert!(entry_bytes > snap_bytes);
      let key_for = |byte: u8| StreamCacheKey {
        namespace: 1,
        repository: RepositoryId { bytes: [byte; 16] },
        stamp: (1, 1),
        publishing: true,
        phases_digest: [0; 32],
        markers_digest: [0; 32],
        hidden_count: 0,
      };
      let (key_a, key_b) = (key_for(1), key_for(2));
      let needed = snapshot.admission_bytes().expect("admission_bytes");
      let mut memo = StreamCacheMemo::default();
      memo.put(key_a, snapshot.clone(), entry_bytes.saturating_sub(1));
      assert_eq!(
        memo.get(&key_a, u64::MAX),
        super::CachedStreamLookup::Miss,
        "oversized entry must not be stored"
      );
      assert_eq!(memo.bytes, 0);

      memo.put(key_a, snapshot.clone(), entry_bytes);
      assert_eq!(
        memo.get(&key_a, needed.saturating_sub(1)),
        super::CachedStreamLookup::TooLarge,
        "get below admission_bytes must decline without cloning"
      );
      assert_eq!(memo.clones, 0, "TooLarge must perform zero clones");
      assert!(matches!(
        memo.get(&key_a, needed),
        super::CachedStreamLookup::Hit(_)
      ));
      assert_eq!(memo.clones, 1, "exact-fit Hit must clone once");
      memo.put(key_b, snapshot, entry_bytes);
      assert_eq!(
        memo.get(&key_a, u64::MAX),
        super::CachedStreamLookup::Miss,
        "LRU entry must be evicted at cap"
      );
      assert!(matches!(
        memo.get(&key_b, u64::MAX),
        super::CachedStreamLookup::Hit(_)
      ));
      assert_eq!(memo.bytes, entry_bytes);
    });
  }

  /// Drives `stream2` with explicit `begin_budget` on `id`, returning wire bytes.
  async fn run_stream2_with_budget(id: RepositoryId, begin_budget: u64) -> Vec<u8> {
    let mut stores = ServedViews;
    let mut hold_room = Admission::new(1 << 24);
    let hold = stores.hold(id, &mut hold_room).expect("hold generation");
    let asked = Asked {
      bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
      cg: Some(b"0"),
      stream: Some(b"1"),
      ..Default::default()
    };
    let mut begin_room = Admission::new(begin_budget);
    let mut answer = stores
      .lend_held(&hold, &mut begin_room, |view, room| {
        Answering::begin(view, &asked, room)
      })
      .expect("lent begin")
      .expect("stream2 begin");
    let mut wire = Vec::new();
    loop {
      while answer.wants().is_some() {
        let mut wants = AnswerWants(&mut answer);
        assert!(stores.answer_wants((&hold, id, 1 << 20), &mut wants).await);
      }
      let mut step_room = Admission::new(1 << 22);
      let more = stores
        .lend_held(&hold, &mut step_room, |view, room| {
          answer.step(view, room, &mut wire)
        })
        .expect("lent step")
        .expect("stream2 step");
      if !more {
        break;
      }
    }
    wire
  }

  /// Distinct static file paths for linear test histories (each commit adds a fresh path).
  const LINEAR_PATHS: [&str; 64] = [
    "f00", "f01", "f02", "f03", "f04", "f05", "f06", "f07", "f08", "f09", "f10", "f11", "f12",
    "f13", "f14", "f15", "f16", "f17", "f18", "f19", "f20", "f21", "f22", "f23", "f24", "f25",
    "f26", "f27", "f28", "f29", "f30", "f31", "f32", "f33", "f34", "f35", "f36", "f37", "f38",
    "f39", "f40", "f41", "f42", "f43", "f44", "f45", "f46", "f47", "f48", "f49", "f50", "f51",
    "f52", "f53", "f54", "f55", "f56", "f57", "f58", "f59", "f60", "f61", "f62", "f63",
  ];

  /// Builds a bundle containing a linear chain of `count` commits (`<= 64`) for stream-cache tests.
  fn linear_commits_bundle(count: usize) -> Vec<u8> {
    let refs: Vec<_> = LINEAR_PATHS
      .iter()
      .take(count)
      .enumerate()
      .map(|(idx, &path)| (path, path, path.as_bytes(), idx.checked_sub(1), "default"))
      .collect();
    let made = crate::repository::hg_push::tests::history_of(&refs);
    let indices: Vec<usize> = (0..refs.len()).collect();
    crate::vcs_http::daemon_edge_tests::history_bundle(&made, &indices)
  }

  /// Creates a Mercurial repo with a linear chain of `count` commits for stream-cache tests.
  pub(crate) async fn repo_with_commits(name: &str, count: usize) -> (Principal, RepositoryId) {
    let push_bytes = linear_commits_bundle(count);
    let owner = Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    };
    let id = crate::test_store::created(
      &owner,
      (
        name,
        VcsTool::Mercurial,
        WireFormat::Sha1,
        "branch:default:0",
      ),
    )
    .await
    .0;
    let force = slates_hg::push::check::HeadsArgument::Force;
    let mut push_room = Admission::new(1 << 24);
    let pushed =
      crate::repository::hg_push::unbundle(id, (&owner, &force, &push_bytes), &mut push_room).await;
    assert!(matches!(
      pushed,
      Some(slates_hg::push::Outcome::Accepted(_))
    ));
    (owner, id)
  }

  /// Pushes `count` bookmarks pointing at `node` in one bundle2 `bookmarks` part so the repo's
  /// `Register` exceeds a small edge `room` / `request_room` while easily fitting `fetch_turn`.
  pub(crate) async fn push_many_bookmarks(
    id: RepositoryId,
    owner: &Principal,
    node: slates_hg::Node,
    count: usize,
  ) {
    let names: Vec<Vec<u8>> = (0..count)
      .map(|idx| format!("bm-{idx:04}-{}", "x".repeat(110)).into_bytes())
      .collect();
    let entries: Vec<slates_hg::bookmarks::Bookmark<'_>> = names
      .iter()
      .map(|name| slates_hg::bookmarks::Bookmark {
        name: name.as_slice(),
        node: Some(node),
      })
      .collect();
    let mut payload = Vec::new();
    slates_hg::bookmarks::encode(&entries, &mut payload).expect("encode bookmarks");
    let part = slates_hg::bundle2::Part {
      kind: b"bookmarks",
      id: 0,
      params: Vec::new(),
      mandatory_params: 0,
      depth: 0,
    };
    let stream = slates_hg::bundle2::Bundle2 {
      params: Vec::new(),
      parts: vec![part],
      events: vec![
        slates_hg::bundle2::Event::Open(0),
        slates_hg::bundle2::Event::Chunk(&payload),
        slates_hg::bundle2::Event::Close,
      ],
    };
    let mut bundle = Vec::new();
    stream.encode(&mut bundle).expect("encode bundle2");
    let force = slates_hg::push::check::HeadsArgument::Force;
    let mut push_room = Admission::new(1 << 24);
    let outcome =
      crate::repository::hg_push::unbundle(id, (owner, &force, &bundle), &mut push_room).await;
    assert!(matches!(
      outcome,
      Some(slates_hg::push::Outcome::Accepted(_))
    ));
  }

  /// Verifies two concurrent cold `stream2` clones deduplicate capture to one in-flight claim,
  /// dropping the first releases its claim on `Generation::drop`, and returns the exact uncached
  /// `Answering::begin` admission spend (without capture).
  fn verify_concurrent_dedup_and_plan_spend(
    stores: &mut ServedViews,
    id: RepositoryId,
    asked: &Asked<'_>,
  ) -> u64 {
    let mut room_a = Admission::new(1 << 24);
    let mut room_b = Admission::new(1 << 24);
    let hold_a = stores.hold(id, &mut room_a).expect("hold a");
    let hold_b = stores.hold(id, &mut room_b).expect("hold b");
    let _ans_a = stores
      .lend_held(&hold_a, &mut room_a, |view, r| {
        Answering::begin(view, asked, r)
      })
      .expect("lent a")
      .expect("begin a");
    assert!(hold_a.stream_capture_claim.get().is_some());
    let before_b = room_b.left();
    let _ans_b = stores
      .lend_held(&hold_b, &mut room_b, |view, r| {
        Answering::begin(view, asked, r)
      })
      .expect("lent b")
      .expect("begin b");
    let plan_only_spent = before_b.saturating_sub(room_b.left());
    assert!(
      hold_b.stream_capture_claim.get().is_none(),
      "second concurrent cold clone must be deduplicated"
    );
    drop(_ans_a);
    drop(hold_a);
    drop(_ans_b);
    drop(hold_b);
    STREAM_CACHE_MEMO.with(|cell| {
      let memo = cell.borrow();
      assert!(memo.in_flight.is_empty());
      assert_eq!(memo.in_flight_bytes, 0);
    });
    plan_only_spent
  }

  /// Blocker #3 + P3 behavioral test: verifies (a) tight-admission `stream2` hitting an existing
  /// `STREAM_CACHE_MEMO` snapshot refuses `from_cached` cleanly WITHOUT counting a false
  /// `STREAM_CACHE_HITS` and WITHOUT re-capturing; (b) two concurrent cold `stream2` clones
  /// deduplicate capture to 1 active in-flight claim and dropping the first clone releases its
  /// claim on `Generation::drop`; (c) non-`stream2` lends never eagerly compute `StreamCacheKey`.
  #[test]
  fn hg_stream_cache_tight_admission_and_concurrent_capture_dedup_and_lazy_key() {
    crate::test_store::run_on_stored_shard(|| async move {
      let (_, id) = repo_with_commits("hg-stream-dedup", 64).await;
      let mut stores = ServedViews;

      // Non-stream2 held lend must leave `stream_cache_key` lazily uncomputed.
      let mut room = Admission::new(1 << 24);
      let hold_lazy = stores.hold(id, &mut room).expect("hold");
      let count = stores
        .lend_held(&hold_lazy, &mut room, |view, _| {
          slates_hg::serve::Repository::count(view)
        })
        .expect("lend count");
      assert_eq!(count, 64);
      assert!(hold_lazy.stream_cache_key.get().is_none());
      drop(hold_lazy);

      // Ephemeral lend views must never acquire an in-flight capture claim.
      let ephemeral_claimed = stores
        .lend(id, &mut room, |view, _| {
          slates_hg::serve::getbundle::Store::try_claim_stream_cache_capture(view, 128)
        })
        .expect("ephemeral lend");
      assert!(!ephemeral_claimed);
      assert_eq!(super::stream_cache_memo_snapshot().2, 0);
      assert_eq!(super::stream_cache_memo_snapshot().3, 0);

      let asked = Asked {
        bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
        cg: Some(b"0"),
        stream: Some(b"1"),
        ..Default::default()
      };
      let plan_only_spent = verify_concurrent_dedup_and_plan_spend(&mut stores, id, &asked);

      // Prime the cache with a generous-budget clone, then run with a tight begin budget where
      // `from_cached` fails `PastAdmission` while `StreamCaches::plan` still fits.
      let baseline = run_stream2(id).await;
      let before = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      let clones_before = STREAM_CACHE_MEMO.with(|cell| cell.borrow().clones);
      let tight = run_stream2_with_budget(id, plan_only_spent.saturating_add(64)).await;
      let clones_after = STREAM_CACHE_MEMO.with(|cell| cell.borrow().clones);
      assert_eq!(
        clones_after, clones_before,
        "tight-admission lookup must decline before cloning CachedStreamCaches"
      );
      assert_eq!(
        super::decode_bundle2_parts(&tight),
        super::decode_bundle2_parts(&baseline)
      );
      let after = on(|state| {
        (
          counter(state, STREAM_CACHE_HITS),
          counter(state, STREAM_CACHE_MISSES),
        )
      });
      assert_eq!(
        after.0, before.0,
        "from_cached PastAdmission refusal must NOT increment STREAM_CACHE_HITS"
      );
      assert_eq!(after.1, before.1.saturating_add(1));
    });
  }

  /// P3 behavioral test: verifies (a) `TipLogCache` charges struct + capacity overhead so 0-byte
  /// committed manifests cannot bypass eviction or grow unbounded (including at `cap = 0`);
  /// (b) `hg_cache::invalidate_repo` evicts both `TIP_LOG_CACHE` and `STREAM_CACHE_MEMO`;
  /// (c) live `ServedViews::push` preserves freshly warmed `TIP_LOG_CACHE` for incremental pushes
  /// while invalidating `STREAM_CACHE_MEMO`.
  #[test]
  fn hg_tip_log_cache_bounds_zero_byte_manifests_and_invalidates_on_repo_eviction() {
    let mut cache = TipLogCache::default();
    let entry_size = core::mem::size_of::<CachedTipLog>();
    let zero_entries = |count: usize| -> Vec<TipLogEntry> {
      (0..count)
        .map(|idx| {
          let mut id = [0_u8; 32];
          id[..8].copy_from_slice(&idx.to_le_bytes());
          TipLogEntry {
            manifest_node: None,
            identity: id,
            text: Vec::new(),
          }
        })
        .collect()
    };
    cache.replace_repo((1, 1), zero_entries(8), 0);
    assert!(
      cache.entries.is_empty(),
      "cap=0 must store zero 0-byte entries"
    );
    assert_eq!(cache.bytes, 0);

    let two_cap = entry_size.saturating_mul(2);
    cache.replace_repo((1, 1), zero_entries(10), two_cap);
    assert_eq!(
      cache.entries.len(),
      2,
      "0-byte entries must evict at struct cap"
    );
    assert_eq!(cache.bytes, two_cap);

    // Replacing with an empty vec must clear old entries.
    cache.replace_repo((1, 1), Vec::new(), two_cap);
    assert!(cache.entries.is_empty());
    assert_eq!(cache.bytes, 0);

    // End-to-end invalidation & live ServedViews::push preservation test.
    let commits = [
      ("a.txt", "c0", b"base-0".as_slice(), None, "default"),
      ("b.txt", "c1", b"inc-0".as_slice(), Some(0), "default"),
    ];
    let made = crate::repository::hg_push::tests::history_of(&commits);
    let initial = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);
    let inc = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[1]);

    crate::test_store::run_on_stored_shard(move || async move {
      let owner = Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let id = crate::test_store::created(
        &owner,
        (
          "hg-invalidation-test",
          VcsTool::Mercurial,
          WireFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await
      .0;
      let force = slates_hg::push::check::HeadsArgument::Force;
      let mut push_room = Admission::new(1 << 24);
      let mut stores = ServedViews;
      let first = stores
        .push(id, (&owner, &force, &initial), &mut push_room)
        .await;
      assert!(matches!(first, Some(slates_hg::push::Outcome::Accepted(_))));
      let _ = run_stream2(id).await;
      let hits_before = on(|state| counter(state, TIP_LOG_CACHE_HITS));
      let second = stores
        .push(id, (&owner, &force, &inc), &mut push_room)
        .await;
      assert!(matches!(
        second,
        Some(slates_hg::push::Outcome::Accepted(_))
      ));
      let hits_after = on(|state| counter(state, TIP_LOG_CACHE_HITS));
      assert!(
        hits_after > hits_before,
        "ServedViews::push must preserve warmed TIP_LOG_CACHE for incremental push"
      );

      // Populating stream2 cache and then calling hg_cache::invalidate_repo must evict both caches.
      let _ = run_stream2(id).await;
      crate::vcs_http::hg_cache::invalidate_repo(id);
      let repo_u128 = u128::from_be_bytes(id.bytes);
      STREAM_CACHE_MEMO.with(|cell| {
        assert!(!cell.borrow().entries.iter().any(|e| e.key.repository == id));
      });
      TIP_LOG_CACHE.with(|cell| {
        assert!(
          !cell
            .borrow()
            .entries
            .iter()
            .any(|e| e.repository == repo_u128)
        );
      });
    });
  }

  /// Deliverable #1 cache test: verifies `replace_repo_tip_logs` stores committed tip logs by
  /// cryptographic BLAKE3 identity + manifest node and replaces old tips on subsequent pushes.
  #[test]
  fn hg_tip_log_cache_stores_and_replaces_committed_tips() {
    crate::test_store::run_on_stored_shard(|| async move {
      let id = RepositoryId { bytes: [7; 16] };
      let manifest_a = b"a.txt\x0000000000000000000000000000000000000000\n".to_vec();
      let manifest_b = b"b.txt\x0011111111111111111111111111111111111111\n".to_vec();
      let id_a = *blake3::hash(&manifest_a).as_bytes();
      let id_b = *blake3::hash(&manifest_b).as_bytes();
      let node_a = [0xAA; 20];
      let node_b = [0xBB; 20];
      on(|state| {
        replace_repo_tip_logs(
          state,
          id,
          vec![TipLogEntry {
            manifest_node: Some(node_a),
            identity: id_a,
            text: manifest_a.clone(),
          }],
        );
        assert_eq!(
          cached_manifest_text_by_node(state, id, node_a),
          Some(manifest_a.clone())
        );
        replace_repo_tip_logs(
          state,
          id,
          vec![TipLogEntry {
            manifest_node: Some(node_b),
            identity: id_b,
            text: manifest_b.clone(),
          }],
        );
        assert_eq!(cached_manifest_text_by_node(state, id, node_a), None);
        assert_eq!(
          cached_manifest_text_by_node(state, id, node_b),
          Some(manifest_b.clone())
        );
      });
    });
  }

  /// R2 P4 #1 regression: do start a cold `stream2` clone A before toggling `hg_publishing`
  /// (which bumps `hg_cache::current_epoch(id)` while leaving `(store.generation, index.stamp())`
  /// unchanged), complete post-mutation clone B to populate `STREAM_CACHE_MEMO`, and then finish
  /// stale clone A. Expect: stale clone A releases its in-flight claim WITHOUT saving or evicting
  /// clone B's live post-mutation memo entry, so clone C immediately hits `STREAM_CACHE_HITS`.
  #[test]
  fn hg_stream_cache_stale_pre_policy_clone_does_not_evict_post_mutation_memo() {
    crate::test_store::run_on_stored_shard(|| async move {
      let name = "hg-stale-epoch";
      let (owner, id) = repo_with_commits(name, 16).await;
      let mut stores = ServedViews;
      let asked = Asked {
        bundlecaps: b"HG20,bundle2=HG20%0Abookmarks%0Astream%3Dv2%0A",
        cg: Some(b"0"),
        stream: Some(b"1"),
        ..Default::default()
      };

      // Start clone A before policy mutation (claims capture at pre-mutation cache_epoch).
      let mut room_a = Admission::new(1 << 24);
      let hold_a = stores.hold(id, &mut room_a).expect("hold a");
      let mut ans_a = stores
        .lend_held(&hold_a, &mut room_a, |view, r| {
          Answering::begin(view, &asked, r)
        })
        .expect("lent a")
        .expect("begin a");

      // Toggle `hg_publishing` (bumps hg_cache::current_epoch(id), stamp unchanged).
      on(|state| toggle_publishing(state, &owner, name, id));

      // Complete post-mutation clone B -> populates STREAM_CACHE_MEMO for the new policy.
      let post_b = run_stream2(id).await;
      let (_, saves_after_b, _, _) = super::stream_cache_memo_snapshot();

      // Finish stale pre-mutation clone A -> must release claim without evicting B's entry.
      let mut wire_a = Vec::new();
      loop {
        while ans_a.wants().is_some() {
          let mut wants = AnswerWants(&mut ans_a);
          assert!(
            stores
              .answer_wants((&hold_a, id, 1 << 20), &mut wants)
              .await
          );
        }
        let mut step_room = Admission::new(1 << 22);
        let more = stores
          .lend_held(&hold_a, &mut step_room, |view, r| {
            ans_a.step(view, r, &mut wire_a)
          })
          .expect("lent step a")
          .expect("step a");
        if !more {
          break;
        }
      }
      drop(hold_a);

      let (_, saves_after_a, in_flight_len, in_flight_bytes) = super::stream_cache_memo_snapshot();
      assert_eq!((in_flight_len, in_flight_bytes), (0, 0));
      assert_eq!(
        saves_after_a, saves_after_b,
        "stale pre-policy clone must not overwrite live post-mutation STREAM_CACHE_MEMO"
      );

      // Post-mutation clone C must still hit B's cached entry directly!
      let hits_before_c = on(|state| counter(state, STREAM_CACHE_HITS));
      let post_c = run_stream2(id).await;
      assert_eq!(
        super::decode_bundle2_parts(&post_c),
        super::decode_bundle2_parts(&post_b)
      );
      let hits_after_c = on(|state| counter(state, STREAM_CACHE_HITS));
      assert_eq!(
        hits_after_c,
        hits_before_c.saturating_add(1),
        "live post-mutation memo entry must survive stale pre-policy clone completion"
      );
    });
  }
}

#[cfg(test)]
#[path = "hg_view/tests.rs"]
mod tests;
