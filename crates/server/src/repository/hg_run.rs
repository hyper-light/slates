//! A Mercurial push landed as a run of segment changesets (main 01a20182's ruling (b1) of 2026-11-22 04:44), its entry
//! committed under its repository's landing turn (rulings (i) and of 07:32 and 12:00; the turn `svn_commit::landing`
//! keeps, which Mercurial's made changesets hold too).
//!
//! **Why.** A push held every revision's kept text until its one changeset landed after its intake, so a whole-history
//! push's bookkeeping grew with the history until it passed what its repository could ever be lent (main's measure of
//! 2026-11-22 04:59: 1.37 GB held on a 16 GB runner). It lands as the import does: its intake cuts its kept texts into
//! segments of at least [`segment_bytes`] of its changegroup (`Intake::cutting`), and each lands as it is cut, between
//! the intake's slices, as an ordinary bounded changeset: its `Record` the segment's rows by node and identity (record
//! v10, `intake::segment_record`), its `Payload` its slice of the changegroup, its `Texts` each revision's text, base and
//! place in that slice. What the segment's texts charged the push's admission is given back once it lands.
//!
//! **Apart from the turn.** A segment lands at its repository's next sequence, which its owner shard allocates
//! (`VcsStores::next_changeset`): the shard runs one step at a time, so sequences are serialized with no lock, and other
//! landings (another push's segments, its entry, a made changeset) may take the sequences between a push's. The push's
//! entry names its segments by one homed list (record v12, `record::write_homed_run_reference`, below); a replay reads
//! exactly the sequences the list names, each record's rows by node over the index as it stands then, so a segment cut
//! before another push's entry replays where that push left the index.
//!
//! **Homed** (main 01a20182's ruling R of 2026-11-26, with its corrections and its ruling on piece (ii): the changeset
//! homed through git's path and A-727's barrier, as it landed, never each named text). Each segment's `Record`, `Payload`
//! and `Texts` are put whole in the origin's content store, their buffers dropped ([`segment_held`]), and each homed in
//! the region at `f + 1` by its identity for the push's attempt ([`homed_together`], `homes::home_in_region`: a home answers
//! only once its image holding it is published); then the segment lands from the content store a piece at a time
//! ([`HeldSegment::landed`]), and each section is let go at its home as a landed git pack is (`Landed::Pack`: the store
//! keys all three by identity, `SectionKind::keyed`, so a home's read brings them back by `disk.piece`). `Texts` is homed
//! too, not derived where it lands: it is the intake's index (each revision's text identity, base and chunk's place),
//! which the `Record` alone does not give, so one producer makes it and a holder lands the owner's segment verbatim
//! (`vcs_store::homed_run_on_store`). At the entry, the segment list (each segment's sequence and its three sections by
//! identity and length) is held, homed and landed as a section is, in a changeset of its own, and let go the same way
//! once that changeset is durable here and every home has published what it kept ([`finish_list_landed`]); the register's
//! record names the list alone, O(1) whatever the history. A homing short of `f + 1` within its budget
//! refuses the push in slates' words that it was not made durable (`hg_push`'s `HOMED_SHORT`), nothing of it recorded,
//! its attempt's holds let go at every home (A-727 (d1a)); committed, they move to the repository's records. Readers see only what an entry names: the
//! served view is the index the entries made, and a landed segment's texts are reached only through it. The push takes
//! its repository's landing turn only for its entry's commit (`hg_push`'s landing), so a small push waits for another's
//! commit, never for its segments.
//!
//! **One changeset for a small push.** A push whose changegroup is at most one piece of the store, cut into one segment,
//! keeps that segment back ([`Run::keep_sole`]) and lands it and its list as one changeset: the list a second `Record`
//! section after the segment's three, homed beside them, durable in the one flush ([`start_list_landed`]). Its register
//! record is every push's (record v13). The sequence it names for the list is one the changeset does not take: a holder
//! that lacks the list lands it there apart, and the store puts a changeset landed again at a sequence in the first
//! one's place, so one sequence for both would cost the holder its list.
//!
//! **Let go.** Once a segment is durable on the node's changeset store, which serves its texts from then on, its file
//! revisions' windows leave the shard's content store ([`let_go_landed_slice`]), their entries kept, so the push's fork and
//! the index it becomes still name them by identity, and a read that meets one brings it back from the store (the
//! intake's base reads, the works' read-through, the served view's). Until its entry commits, a window a home holds stays,
//! as a landed git pack's does (`vcs_store::landed_pin`): a home reads by identity alone, and the revision is not yet in
//! the index its read-through reads. Once it commits, each window a home holds (one the shard holds for the region) is
//! noted with its revision for the home (`homes::note_landed`, `Landed::Hg`; goal 93 item 2b(b), w-shared's seam 1) and
//! let go, pinned by nothing: a home's read brings it back by its path and node (`hg_push::bring_back`). A window no home
//! holds needs no note, since only the index reads it (w-shared's 1ecb57cf4), so a history notes about none. That pass is a
//! whole push's file revisions, so the
//! push's task takes it a turn at a time within half the shard's step quantum, a revision its unit ([`let_go_committed`];
//! in one poll it spun CI's x86 shard 0 for 1,045 ms, run 45110563116), as the import's answer does once its landing is
//! durable. So a whole-history push leaves its rows held, never
//! its history's texts (main 01a20182's order of 2026-11-22 14:00: 4.7 GB of arena held after Mercurial's history
//! landed; 150,880 texts pinned on shard 0 after the first let-go, CI 45101827617).
//!
//! **Abandoned.** A run no entry names (the push refused, its connection ended, its task cancelled) is forgotten as it
//! ends: each of its sequences' rows dropped from the store (`StoreHandle::forget`, counted), its log bytes the owed
//! cleaner of unnamed log space's. So a client that keeps starting and dropping long pushes grows no rows. After a
//! crash a recovery applies only the sequences the register names, and the next landing takes the last named plus one,
//! its row the newest landing there.

use std::collections::{HashMap, HashSet, VecDeque};

use slates_db::catalog::RepositoryId;
use slates_hg::filerev::FileContents;
use slates_hg::import::record;
use slates_hg::push::intake::KeptText;
#[cfg(test)]
use slates_hg::push::intake::PushSegment;
use slates_store::digest::{PreDigestContext, PreDigestedSlab};
use slates_store::log::{Header, SectionKind, Tool};
use slates_store::owner::{OwnerError, Part, SlicedLanding, StoreHandle};
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_vcs::{ContentId, ContentStore, Form, LetGoRefused};

use crate::repository::svn_commit::landing::{self, Turn};
use crate::state::ShardState;
use crate::vcs_store::homes::{self, HomeRefused, HomeSource};
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, HelperCancelGuard, InFlightBatchGuard, ParallelReadBudget, ShardBudgetGuard,
};

/// Counter: the `Record` bytes of a Mercurial push's or import's segment changesets landed on the node's changeset store
/// (main's order of 2026-11-26 on ruling R: what each section of a segment holds, read from the status report, the held
/// bytes' check beside the store's file sizes). Format: a counter name in the status report.
pub(crate) const LANDED_RECORD_BYTES: &str = "vcs.hg.segment_landed_record_bytes";
/// Counter: their `Payload` bytes, the received deltas as stock's revlog chunks ([`LANDED_RECORD_BYTES`]'s sibling).
/// Format: a counter name in the status report.
pub(crate) const LANDED_PAYLOAD_BYTES: &str = "vcs.hg.segment_landed_payload_bytes";
/// Counter: their `Texts` bytes, the index of each kept revision's text, base and place ([`LANDED_RECORD_BYTES`]'s
/// sibling). Format: a counter name in the status report.
pub(crate) const LANDED_TEXTS_BYTES: &str = "vcs.hg.segment_landed_texts_bytes";

/// A segment changeset's bytes by section, `Record`, `Payload` and `Texts` ([`section_bytes`]), taken before its parts
/// move into the landing and counted once it lands ([`count_landed`]).
pub(crate) type SectionBytes = [u64; 3];

/// `parts`' bytes by section ([`SectionBytes`]); a section of another kind counts in none.
pub(crate) fn section_bytes(parts: &[Part]) -> SectionBytes {
  let mut bytes = [0u64; 3];
  for (kind, part) in parts {
    let at = match kind {
      SectionKind::Record => 0,
      SectionKind::Payload => 1,
      SectionKind::Texts => 2,
      SectionKind::Work | SectionKind::Names => continue,
    };
    if let Some(sum) = bytes.get_mut(at) {
      *sum = sum.saturating_add(u64::try_from(part.len()).unwrap_or(u64::MAX));
    }
  }
  bytes
}

/// Counts a landed segment's `bytes` by section ([`LANDED_RECORD_BYTES`] and its siblings).
pub(crate) fn count_landed(state: &mut ShardState, bytes: SectionBytes) {
  let [record, payload, texts] = bytes;
  state.count(LANDED_RECORD_BYTES, record);
  state.count(LANDED_PAYLOAD_BYTES, payload);
  state.count(LANDED_TEXTS_BYTES, texts);
}

/// Derived: how long a push waits for its repository's landing turn before it is refused, the patience a push waits
/// for room (`vcs_share::wait::PATIENCE_NS`): a push parked past it would be parked past a client's patience too.
pub(crate) const PATIENCE_NS: u64 = crate::vcs_share::wait::PATIENCE_NS;

/// Counter: a segment of a push's changegroup landed on the changeset store as a changeset. Format: a counter name in
/// the status report.
pub(crate) const SEGMENTS_LANDED: &str = "vcs.hg.push_segments_landed";
/// Counter: a segment the store refused to land, its push refused. Format: a counter name.
pub(crate) const SEGMENTS_UNLANDED: &str = "vcs.hg.push_segments_unlanded";
/// Counter: a push's run of segments no entry named, forgotten. Format: a counter name.
pub(crate) const RUNS_ABANDONED: &str = "vcs.hg.push_runs_abandoned";
/// Counter: the store rows an abandoned run's forgetting dropped or moved (`StoreHandle::forget`). Format: a counter
/// name.
pub(crate) const RUN_ROWS_FORGOTTEN: &str = "vcs.hg.push_run_rows_forgotten";
/// Counter: an abandoned run's sequence the store refused to forget, its rows left to the cleaner. Format: a counter
/// name.
pub(crate) const RUN_ROWS_UNFORGOTTEN: &str = "vcs.hg.push_run_rows_unforgotten";
/// Counter: a push that found its repository's landing turn held and parked for it, counted as it parks. Format: a
/// counter name.
pub(crate) const TURN_WAITS: &str = "vcs.hg.push_turn_waits";
/// Counter: the nanoseconds pushes parked for their repository's landing turn, summed (main's ruling (i): the wait a
/// small push takes behind a whole-history push). Format: a counter name.
pub(crate) const TURN_WAITED_NS: &str = "vcs.hg.push_turn_waited_ns";
/// Counter: a push refused for waiting past [`PATIENCE_NS`] for its repository's landing turn. Format: a counter name.
pub(crate) const TURN_GIVEN_UP: &str = "vcs.hg.push_turn_given_up";
/// Counter: a push's fork re-based before its entry, another landing having replaced the index it forked. Format: a
/// counter name.
pub(crate) const REBASED: &str = "vcs.hg.push_rebased";
/// Counter: a re-base taken holding the landing turn, the fork stale again after one re-base off it (main's bound: never
/// an unbounded retry). Format: a counter name.
pub(crate) const REBASED_IN_TURN: &str = "vcs.hg.push_rebased_in_turn";

/// Format: slates' words for a push that waited past [`PATIENCE_NS`] for its repository's landing turn: another
/// landing (a long push's run of segments) held it; nothing of the push is kept, and a retry may pass.
pub(crate) const TURN_PAST_PATIENCE: &[u8] =
  b"push refused: another landing on this repository held its turn past the server's patience; push again";

#[cfg(test)]
std::thread_local! {
  /// A test's segment bound on this shard's thread, in place of [`segment_bytes`]'s derivation where more than none: a
  /// test's push of a few hundred kilobytes cut into several segments.
  pub(crate) static TEST_SEGMENT_BYTES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// A test's budget for a turn of a committed run's let-go on this shard's thread, in place of [`let_go_turn_ns`]'s
  /// derivation where more than none: a test's push of a hundred files let go over a turn each.
  pub(crate) static TEST_LET_GO_TURN_NS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// A test's patience for a landing turn on this shard's thread, in place of [`PATIENCE_NS`] where more than none: a
  /// test's push refused past it in milliseconds.
  pub(crate) static TEST_TURN_PATIENCE_NS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// A test's crash point on this shard's thread where more than none: a push parks once its run has landed this many
  /// segments, as a push the daemon's crash stops there, until [`TEST_RELEASE`] is set.
  pub(crate) static TEST_PARK_AFTER_SEGMENTS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// Set by a test on this shard's thread ([`release_parked`]): a push parked at [`TEST_PARK_AFTER_SEGMENTS`] goes on.
  pub(crate) static TEST_RELEASE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// The parked push's task, woken when the test releases it ([`release_parked`]).
  static TEST_PARKED: core::cell::RefCell<Option<core::task::Waker>> = const { core::cell::RefCell::new(None) };
  /// Set by a test on this shard's thread: once, after a push's fork is re-based off the landing turn, its repository's
  /// index is counted changed, as another push's landing between the re-base and the turn would change it.
  pub(crate) static TEST_STALE_AFTER_REBASE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// Set by a test on this shard's thread: parks detached [`start_list_landed`] tasks before
  /// calling `disk.land` until [`finish_list_landed`] (or [`PendingListLand`]'s drop) releases
  /// them, deterministically staging the window where buffered segment rows are not yet published
  /// in `store.rows` while `WorkBuild` runs.
  pub(crate) static TEST_HOLD_LIST_LAND: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
  /// Detached [`start_list_landed`] tasks parked by [`TEST_HOLD_LIST_LAND`], keyed by list
  /// changeset sequence so concurrent pushes release independently.
  static TEST_HELD_LIST_LANDS: core::cell::RefCell<
    std::collections::BTreeMap<u64, Option<core::task::Waker>>,
  > = const { core::cell::RefCell::new(std::collections::BTreeMap::new()) };
  /// Count of parked list-land tasks released by [`finish_list_landed`] or drop (non-vacuity).
  pub(crate) static TEST_LIST_LAND_RELEASES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Parks a detached `start_list_landed` task for `sequence` while it remains held in
/// [`TEST_HELD_LIST_LANDS`], woken directly when [`release_list_land`] removes it (R3: no sleep).
#[cfg(test)]
async fn parked_for_list_land(sequence: u64) {
  core::future::poll_fn(|context| {
    let still_held = TEST_HELD_LIST_LANDS.with(|held| {
      let mut map = held.borrow_mut();
      if let Some(slot) = map.get_mut(&sequence) {
        *slot = Some(context.waker().clone());
        true
      } else {
        false
      }
    });
    if still_held {
      core::task::Poll::Pending
    } else {
      core::task::Poll::Ready(())
    }
  })
  .await;
}

/// Releases any detached `start_list_landed` task held for `sequence` and counts the release.
#[cfg(test)]
fn release_list_land(sequence: u64) {
  let waker = TEST_HELD_LIST_LANDS.with(|held| held.borrow_mut().remove(&sequence));
  if let Some(waker) = waker {
    TEST_LIST_LAND_RELEASES.with(|count| count.set(count.get().saturating_add(1)));
    if let Some(waker) = waker {
      waker.wake();
    }
  }
}

/// Parks where a test's crash point is `run`'s segments landed so far ([`TEST_PARK_AFTER_SEGMENTS`]), until the test
/// releases it ([`TEST_RELEASE`]).
#[cfg(test)]
pub(crate) async fn parked_for_a_crash(run: &Run) {
  let at = TEST_PARK_AFTER_SEGMENTS.with(core::cell::Cell::get);
  if at > 0 && run.segments() == at {
    // Woken by the release itself, no timed poll (R3): the task keeps its waker where the release finds it.
    core::future::poll_fn(|context| {
      if TEST_RELEASE.with(core::cell::Cell::get) {
        return core::task::Poll::Ready(());
      }
      TEST_PARKED.with(|parked| *parked.borrow_mut() = Some(context.waker().clone()));
      core::task::Poll::Pending
    })
    .await;
  }
}

/// Releases a push parked at a test's crash point on this shard's thread ([`parked_for_a_crash`]): its flag set and its
/// task woken.
#[cfg(test)]
pub(crate) fn release_parked() {
  TEST_RELEASE.with(|release| release.set(true));
  if let Some(waker) = TEST_PARKED.with(|parked| parked.borrow_mut().take()) {
    waker.wake();
  }
}

/// Derived: a segment of a push's changegroup, the least bytes one is cut at: an import's segment
/// (`vcs_store::hg_import::segment_bytes`, one trunk node of the changeset store's memtable), so a push and an import
/// land changesets of one size.
pub(crate) fn segment_bytes(state: &ShardState) -> u64 {
  #[cfg(test)]
  {
    let set = TEST_SEGMENT_BYTES.with(core::cell::Cell::get);
    if set > 0 {
      return set;
    }
  }
  u64::try_from(crate::vcs_store::hg_import::segment_bytes(state)).unwrap_or(u64::MAX)
}

/// Derived: the resident unpacked content-store bytes a push segment may hold before cutting and letting go: one
/// fanout multiple of [`segment_bytes`] (`chunk_bytes * fanout^2`, two levels of SplinterDB's target fanout — 16 MiB
/// on 16 KiB pages, 4 MiB on 4 KiB pages). Decoupling this from the compressed on-disk changegroup slice bound keeps
/// delta-compressed pushes from cutting thousands of tiny disk segments while bounding peak resident texts to one
/// two-level fanout window instead of the whole repository.
pub(crate) fn segment_resident_bytes(state: &ShardState) -> u64 {
  #[cfg(test)]
  {
    let set = TEST_SEGMENT_BYTES.with(core::cell::Cell::get);
    if set > 0 {
      return set;
    }
  }
  let fanout: slates_machine::Derived<u64> = slates_machine::derived!(
    8,
    "SplinterDB's target fanout, sizing one resident push segment as a second-level fanout of one disk segment",
    ["engine-structure.md §4"]
  );
  segment_bytes(state).saturating_mul(fanout.get())
}

/// How many import-sized segments ([`segment_bytes`], [`segment_resident_bytes`]) one of a push's holds. A segment costs
/// the same three homings, image cuts and sorted run of rows whatever its length: M49's 57k-changeset push of
/// 2026-12-09 landed 293 of them, 460 KiB each, for 880 homings, 183 image cuts and 74 merges. Its driver's settling
/// turns are cut by it too, so a turn's work is an import segment's still.
/// Derived: one more level of SplinterDB's target fanout (`engine-structure.md` §4).
pub(crate) const SEGMENT_COARSENING: usize = 8;

/// Shape: what holds a segment's worth of a push's texts at once: the segment being cut, the one landing, the tips kept
/// for its works and the delta bases kept for its later revisions.
const SEGMENT_HOLDERS: u64 = 4;

/// Where a push's segments are cut ([`push_segment_bounds`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SegmentBounds {
  /// The least bytes of the changegroup a segment is cut at.
  pub(crate) slice: u64,
  /// The least resident bytes of file texts a segment is cut at, and the most that land at once.
  pub(crate) resident: u64,
}

/// Derived: a push's segment bounds where its admission has `room_left`: an import's scaled by [`SEGMENT_COARSENING`],
/// or by as much of it as keeps [`SEGMENT_HOLDERS`] segments' texts within the room; never below an import's. Both scale
/// alike, so what cuts a history's segments (its texts, or its deltas) does not change with the room.
pub(crate) fn push_segment_bounds(state: &ShardState, room_left: u64) -> SegmentBounds {
  let (slice, resident) = (segment_bytes(state), segment_resident_bytes(state));
  #[cfg(test)]
  if TEST_SEGMENT_BYTES.with(core::cell::Cell::get) > 0 {
    return SegmentBounds { slice, resident };
  }
  bounds_scaled((slice, resident), room_left)
}

/// [`push_segment_bounds`]' scaling of an import's `(slice, resident)`.
fn bounds_scaled((slice, resident): (u64, u64), room_left: u64) -> SegmentBounds {
  let held_at_once = resident.saturating_mul(SEGMENT_HOLDERS).max(1);
  let most = u64::try_from(SEGMENT_COARSENING).unwrap_or(1);
  let scale = room_left
    .checked_div(held_at_once)
    .unwrap_or(1)
    .clamp(1, most);
  SegmentBounds {
    slice: slice.saturating_mul(scale),
    resident: resident.saturating_mul(scale),
  }
}

/// A push's run of segment changesets (module docs): its repository, the store it lands on, and the sequences its
/// segments landed at, as ranges. Settled committed where an entry named it, else forgotten, and a run dropped
/// unsettled forgets itself.
#[derive(Debug)]
#[must_use = "a run unsettled forgets its segments as it drops"]
pub(crate) struct Run {
  /// The repository.
  repository: RepositoryId,
  /// The sequences landed, ascending and apart.
  ranges: Vec<(u64, u64)>,
  /// Its landed segments' file revisions, let go again and noted once its entry is committed (module docs, "Let go": a
  /// push's works bring back the texts they read between its segments and its entry).
  contents: Vec<FileContents>,
  /// The bytes of its landed segments' file texts still in the content store (kept, less what their let-go freed): what
  /// `hg_push::PUSH_HELD_HIGH_BYTES` adds to the push's admission held.
  texts_resident: u64,
  /// The push's admission held as its latest segment landed (`hg_push::segments_pipelined`).
  admission_held: u64,
  /// Each landed segment as its segment list names it (ruling R): its sequence, and its `Record` and `Payload` by
  /// identity and length, each homed in the region before the segment landed.
  entries: Vec<record::SegmentEntry>,
  /// The push's holds in the region while it is in flight (A-727 (d1a)): each homed object's, moved to the repository's
  /// records once its entry commits, let go at every home otherwise.
  attempt: crate::vcs_store::homes::AttemptHolds,
  /// The latest ticket of each home shard its objects were kept on, this node's and each remote home's, waited on once
  /// before its entry names them ([`finish_list_landed`]; group commit per shard): a barrier an object homed beside
  /// another ([`homed_together`]), each bounded by its homes' shards.
  tickets: Vec<crate::vcs_store::homes::Barrier>,
  /// Its one segment, kept back until its list lands with it (module docs, "One changeset for a small push").
  sole: Option<Box<SoleSegment>>,
  /// Whether it is settled.
  settled: bool,
}

impl Run {
  /// A run of `repository` with no segment landed yet.
  pub(crate) fn new(repository: RepositoryId) -> Run {
    Run {
      repository,
      ranges: Vec::new(),
      contents: Vec::new(),
      texts_resident: 0,
      admission_held: 0,
      entries: Vec::new(),
      attempt: crate::vcs_store::homes::AttemptHolds::default(),
      tickets: Vec::new(),
      sole: None,
      settled: false,
    }
  }

  /// Notes segment changeset `entry` landed, after every one before, with `contents`, its file revisions noted now (the
  /// rest follow a turn at a time, [`Run::revisions_landed`]).
  pub(crate) fn landed(&mut self, entry: record::SegmentEntry, contents: &[FileContents]) {
    self.revisions_landed(contents);
    self.landed_at(entry.sequence);
    self.entries.push(entry);
  }

  /// Notes `contents`, file revisions of a segment landed.
  pub(crate) fn revisions_landed(&mut self, contents: &[FileContents]) {
    self.contents.extend_from_slice(contents);
  }

  /// Whether the run has landed no segment and keeps none back.
  pub(crate) fn is_empty(&self) -> bool {
    self.ranges.is_empty() && self.sole.is_none()
  }

  /// Keeps `sole`, the push's one segment, back until its list lands with it.
  pub(crate) fn keep_sole(&mut self, sole: SoleSegment) {
    self.sole = Some(Box::new(sole));
  }

  /// Notes changeset `sequence` of the run landed (a segment's, or its list's): forgotten with the run if no entry names
  /// it.
  fn landed_at(&mut self, sequence: u64) {
    match self.ranges.last_mut() {
      Some((_, last)) if last.checked_add(1) == Some(sequence) => *last = sequence,
      _ => self.ranges.push((sequence, sequence)),
    }
  }

  /// A barrier of its own for each of `count` objects homed side by side ([`homed_together`]), each keeping its homes'
  /// latest tickets with those of the objects homed on it before.
  fn barriers(&mut self, count: usize) -> &mut [homes::Barrier] {
    if self.tickets.len() < count {
      self.tickets.resize_with(count, homes::Barrier::default);
    }
    self.tickets.get_mut(..count).unwrap_or_default()
  }

  /// Its attempt as its register record names it (record v13: the node, the process and the number its holds in the
  /// region are for), once its homing began.
  pub(crate) fn attempt(&self) -> Option<(u64, u64, u64)> {
    match self.attempt.owner_now()? {
      slates_cluster::homes::HomeOwner::Attempt {
        node,
        process,
        attempt,
        ..
      } => Some((node.0, process, attempt)),
      slates_cluster::homes::HomeOwner::Record { .. } => None,
    }
  }

  /// The owner its holds in the region are for (A-727 (d1a)), made at its first homing.
  fn owner(
    &mut self,
    state: &mut ShardState,
  ) -> Result<slates_cluster::homes::HomeOwner, crate::vcs_store::homes::HomeRefused> {
    self.attempt.owner(state, self.repository.bytes)
  }

  /// Notes the push's admission held as its next segment lands: what the high-water its landing samples reads.
  pub(crate) fn admission_held(&mut self, held: u64) {
    self.admission_held = held;
  }

  /// File and log revisions landed in this run so far, in segment order.
  pub(crate) fn contents(&self) -> &[FileContents] {
    &self.contents
  }

  /// A segment's file texts landed, `kept` bytes of them in the content store before their let-go and `freed` bytes let
  /// go: what the push held then (its admission and its texts resident, these with them), and the texts resident after.
  /// The two figures: all it held, and its texts resident alone.
  pub(crate) fn texts_landed(&mut self, (kept, freed): (u64, u64)) -> (u64, u64) {
    let texts = self.texts_resident.saturating_add(kept);
    let held = self.admission_held.saturating_add(texts);
    self.texts_resident = texts.saturating_sub(freed);
    (held, texts)
  }

  /// [`Run::texts_landed`], the push's high-waters raised to what it held then.
  pub(crate) fn texts_noted(&mut self, state: &mut ShardState, landed: (u64, u64)) {
    let (held, texts) = self.texts_landed(landed);
    state.count_max(super::hg_push::PUSH_HELD_HIGH_BYTES, held);
    state.count_max(super::hg_push::PUSH_TEXTS_HIGH_BYTES, texts);
  }

  /// The segments landed.
  #[cfg(test)]
  pub(crate) fn segments(&self) -> u64 {
    self.ranges.iter().fold(0, |count, (first, last)| {
      count.saturating_add(last.saturating_sub(*first).saturating_add(1))
    })
  }

  /// Ends a run no entry named (module docs, "Abandoned"): forgotten.
  pub(crate) fn abandon(mut self, state: &mut ShardState) {
    self.settled = true;
    self.attempt.released();
    if let Some(sole) = self.sole.as_mut() {
      sole.held.given_back(state, false);
    }
    abandoned(state, self.repository, core::mem::take(&mut self.ranges));
  }

  /// Ends a run its entry named (module docs, "Let go"): its repository and its file revisions, for their noting for a
  /// home and their let-go once more, whatever its works brought back, a turn at a time ([`let_go_committed`]).
  pub(crate) fn committed(mut self) -> (RepositoryId, Vec<FileContents>) {
    self.settled = true;
    self.attempt.committed(self.repository.bytes);
    (self.repository, core::mem::take(&mut self.contents))
  }
}

impl Drop for Run {
  fn drop(&mut self) {
    // Dropped unsettled (its push's task ended early): forgotten, where the shard's state is not borrowed then.
    if !self.settled && !self.ranges.is_empty() {
      let (repository, ranges) = (self.repository, core::mem::take(&mut self.ranges));
      let _ = crate::state::with_state_counted(move |state| abandoned(state, repository, ranges));
    }
  }
}

/// An abandoned run of `repository`, its segments at `ranges` (module docs, "Abandoned"): counted, and each sequence's
/// rows forgotten by a task of its own, each forgetting counted.
fn abandoned(state: &mut ShardState, repository: RepositoryId, ranges: Vec<(u64, u64)>) {
  if ranges.is_empty() {
    return;
  }
  state.count(RUNS_ABANDONED, 1);
  let Some(disk) = state.vcs_disk.clone() else {
    return;
  };
  let key = u128::from_be_bytes(repository.bytes);
  let forgetting = async move {
    for sequence in ranges.iter().flat_map(|(first, last)| *first..=*last) {
      forgotten(&disk, (key, sequence)).await;
    }
  };
  if slates_rt::futures::spawn_detached(forgetting).is_err() {
    state.count(RUN_ROWS_UNFORGOTTEN, 1);
  }
}

/// Forgets changeset `sequence` of the repository keyed `key` on `disk`, one no entry names, counted.
async fn forgotten(disk: &StoreHandle, (key, sequence): (u128, u64)) {
  let forgot = disk.forget(key, sequence).await;
  let _ = crate::state::with_state(|state| match forgot {
    Ok(rows) => state.count(RUN_ROWS_FORGOTTEN, rows),
    Err(_) => state.count(RUN_ROWS_UNFORGOTTEN, 1),
  });
}

/// Counter: the bytes of pushes' file texts let go of the content store once the segment carrying them was durable
/// (module docs, "Let go"). Format: a counter name in the status report.
pub(crate) const TEXT_BYTES_LET_GO: &str = "vcs.hg.push_text_bytes_let_go";
/// Counter: a landed segment's window kept because a home holds it here (`vcs_store::landed_pin`: one this shard holds
/// for the region, which a home reads by identity alone), until its entry commits and notes it. Format: a counter name.
pub(crate) const TEXTS_PINNED: &str = "vcs.hg.push_texts_pinned";

/// Lets go of `contents`, a landed segment's file revisions' windows (module docs, "Let go"), each noted for a home as
/// [`let_go_windows`] notes it where `noting` names its committed repository; counted with its bytes, and the windows
/// kept pinned.
///
/// The one-shot form of the let-go used by tests (normal landings let texts go a slice a borrow
/// via `hg_push::segment_let_go` / [`let_go_landed_slice_paced_excluding`]).
#[cfg(test)]
pub(crate) fn let_go_landed(
  state: &mut ShardState,
  noting: Option<RepositoryId>,
  contents: &[FileContents],
) -> u64 {
  let (freed, pinned) = let_go_windows(state, noting, contents);
  if freed > 0 {
    state.count(TEXT_BYTES_LET_GO, freed);
  }
  if pinned > 0 {
    state.count(TEXTS_PINNED, pinned);
  }
  freed
}

/// The bytes `contents`' objects hold in the shard's content store, walking each object's full
/// window tree (`ContentStore::tree_bytes`) so multi-window `Form::List` objects report their
/// child windows rather than only the root list node's length (matching A-965).
pub(crate) fn contents_bytes(state: &mut ShardState, contents: &[FileContents]) -> u64 {
  crate::vcs_store::lent_state(state, |state| {
    state.vcs_stores.content().map_or(0, |content| {
      contents
        .iter()
        .flat_map(FileContents::identities)
        .map(|identity| content.tree_bytes(identity))
        .fold(0, u64::saturating_add)
    })
  })
}

/// Lets go of `contents`' windows, each object's every window marked landed: all but those a home holds here
/// (`vcs_store::landed_pin`, as a landed git pack's), within the chunk store's lend. Where `noting` names the
/// repository whose index now holds them (its entry committed, or its import landed), each window is first noted with
/// its revision on this shard (`homes::note_landed`, `Landed::Hg`), so no home pins it and a home's read brings it back
/// by its path and node (`hg_push::bring_back`; goal 93 item 2b(b)); a window noted already (a landed pack's, another
/// revision's of the same bytes) keeps its note, which brings back the same bytes. The bytes freed and the windows kept
/// pinned: a push's ([`let_go_landed_slice`]) and an import's (`hg_import::segment_landed`) one path. A synchronous test
/// history, which can bring nothing back, keeps them, as it keeps a Subversion landing's texts and a git push's pack
/// (`vcs_store::KEEP_LANDED`): a green holds a pushed file by its object's name alone (A-887).
pub(crate) fn let_go_windows(
  state: &mut ShardState,
  noting: Option<RepositoryId>,
  contents: &[FileContents],
) -> (u64, u64) {
  let logs = if noting.is_some() {
    LetGoLogs::Include
  } else {
    LetGoLogs::Skip
  };
  let (freed, pinned, _) = let_go_windows_until(
    state,
    noting,
    contents,
    (LetGoPace::Deadline(u64::MAX), u64::MAX, logs, &[]),
  );
  (freed, pinned)
}

/// Whether [`let_go_windows_until`] skips changelog and manifest log texts (retained during their
/// intake stage) or lets them go too (once `Stage::Manifests` finishes or at push commit).
#[derive(Clone, Copy)]
enum LetGoLogs {
  /// Skip `CHANGELOG_PATH` and `MANIFEST_PATH` entries.
  Skip,
  /// Let go of `CHANGELOG_PATH` and `MANIFEST_PATH` entries as well as files.
  Include,
}

/// How [`let_go_windows_until`] paces one turn: either a caller-supplied hard deadline (used when
/// `TEST_LET_GO_TURN_NS` pins a deterministic test turn budget or for unbounded synchronous calls)
/// or an A-783 adaptive paced turn amortizing `now_ns()` / `others_waiting()` probes across
/// `ANSWER_STEP` revisions.
enum LetGoPace<'a> {
  /// Hard nanosecond deadline (`u64::MAX` for unbounded).
  Deadline(u64),
  /// Adaptive A-783 paced turn with warm per-step cost estimator.
  Adaptive {
    /// Active paced turn.
    paced: slates_pace::Step,
    /// Running step-cost estimate.
    costs: &'a mut crate::vcs_store::TurnCosts,
  },
}

/// Shared adaptive paced let-go turn over `contents`, skipping or including log texts per `logs`
/// and preserving any window present in `excluded` (e.g. active intra-push `based_later` bases or
/// `TipRetain` windows).
fn let_go_slice_paced(
  state: &mut ShardState,
  contents: &[FileContents],
  excluded: &[&HashSet<ContentId>],
  costs: &mut crate::vcs_store::TurnCosts,
  logs: LetGoLogs,
) -> (u64, usize) {
  let quantum = super::hg_push::hg_paced_quantum(state, costs);
  let paced = crate::vcs_store::paced_turn(quantum, slates_rt::futures::now_ns());
  let budget = state
    .config
    .copy_slice_bytes_within(quantum)
    .max(state.config.copy_slice_bytes());
  let (freed, pinned, taken) = let_go_windows_until(
    state,
    None,
    contents,
    (LetGoPace::Adaptive { paced, costs }, budget, logs, excluded),
  );
  if freed > 0 {
    state.count(TEXT_BYTES_LET_GO, freed);
  }
  if pinned > 0 {
    state.count(TEXTS_PINNED, pinned);
  }
  (freed, taken)
}

/// One slice of a landed segment's file texts let go (`hg_push::segment_let_go`): `contents` a revision at a time
/// until a copy slice of bytes is let go (`DaemonConfig::copy_slice_bytes_within`) or the shard's A-783 adaptive paced
/// turn is spent, a revision at least, counted in [`TEXT_BYTES_LET_GO`] and [`TEXTS_PINNED`]. The bytes freed and the
/// revisions taken.
#[cfg(test)]
pub(crate) fn let_go_landed_slice_paced(
  state: &mut ShardState,
  contents: &[FileContents],
  costs: &mut crate::vcs_store::TurnCosts,
) -> (u64, usize) {
  let_go_slice_paced(state, contents, &[], costs, LetGoLogs::Skip)
}

/// One paced let-go slice over `contents` that skips every individual resolved window present in
/// any set in `excluded` (before `mark_landed`), letting non-excluded windows of multi-window
/// bystanders free immediately while active intra-push `based_later` and `TipRetain` windows stay
/// resident.
pub(crate) fn let_go_landed_slice_paced_excluding(
  state: &mut ShardState,
  contents: &[FileContents],
  excluded: &[&HashSet<ContentId>],
  costs: &mut crate::vcs_store::TurnCosts,
) -> (u64, usize) {
  let_go_slice_paced(state, contents, excluded, costs, LetGoLogs::Skip)
}

/// One slice of already-landed older manifest texts let go once `Stage::Manifests` completes and
/// head manifests have been decoded (`hg_push::release_older_manifests_with_pool`), paced
/// identically to [`let_go_landed_slice_paced_excluding`].
pub(crate) fn let_go_manifest_slice_paced(
  state: &mut ShardState,
  contents: &[FileContents],
  costs: &mut crate::vcs_store::TurnCosts,
) -> (u64, usize) {
  let_go_slice_paced(state, contents, &[], costs, LetGoLogs::Include)
}

/// [`let_go_landed_slice_paced`] using a fresh per-call [`crate::vcs_store::TurnCosts`].
#[cfg(test)]
pub(crate) fn let_go_landed_slice(
  state: &mut ShardState,
  contents: &[FileContents],
) -> (u64, usize) {
  let mut costs = crate::vcs_store::TurnCosts::ZERO;
  let_go_landed_slice_paced(state, contents, &mut costs)
}

/// Counter: cold repositories evicted from shard tip residency by LRU cap enforcement (`W12-A1a`).
/// Format: a counter name in the status report.
pub(crate) const TIP_RESIDENCY_LRU_EVICTIONS: &str = "vcs.hg.tip_residency_lru_evictions";
/// Counter: peak count of refcount-0 windows queued in `TipResidency::evict_queue` (`W12-A1a`).
/// Format: a counter name in the status report.
pub(crate) const TIP_RESIDENCY_EVICT_QUEUED_MOST: &str = "vcs.hg.tip_residency_evict_queued_most";
/// Counter: peak resident unique bytes protected by shard `TipResidency` (`W12-A1a`).
/// Format: a counter name in the status report.
pub(crate) const TIP_RESIDENCY_BYTES: &str = "vcs.hg.tip_residency_bytes";
/// Counter: times spawning the detached cooperative tip-eviction drainer was refused by the live
/// shard runtime (`RtError::TooManyTasks`, retried on next refresh/release; `W12-A1a`).
/// Format: a counter name in the status report.
pub(crate) const TIP_RESIDENCY_EVICT_SPAWN_REFUSED: &str =
  "vcs.hg.tip_residency_evict_spawn_refused";
/// Counter: refcount-0 window enqueues skipped because `TipResidency::evict_queue` reached its
/// derived cap (`segment_resident_bytes / size_of::<ContentId>()`; `W12-A1a`).
/// Format: a counter name in the status report.
pub(crate) const TIP_RESIDENCY_EVICT_QUEUE_FULL: &str = "vcs.hg.tip_residency_evict_queue_full";

/// One live repository's protected tip-chain windows inside [`TipResidency`].
#[derive(Debug)]
struct RepoTipEntry {
  /// Monotonic shard-local touch sequence (higher = more recently refreshed).
  last_touch: u64,
  /// Unique protected `Form::Window` identities for this repository.
  windows: Vec<ContentId>,
}

/// Cross-repository reference count and byte size of one unique protected window.
#[derive(Debug)]
struct ProtectedWindow {
  /// Number of live repositories on this shard protecting this window.
  count: usize,
  /// Resident byte length of this window in `ContentStore`.
  bytes: u64,
}

/// Counts emitted by [`TipResidency::replace_repo`] for shard telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReplaceOutcome {
  /// Cold repositories evicted to keep `total_bytes <= shard_cap`.
  lru_evictions: u64,
  /// Refcount-0 windows dropped because `evict_queue` reached its derived cap.
  queue_dropped: u64,
}

/// Shard-owned table of active open branch-head changelog and manifest-chain `Form::Window`
/// identities retained across [`let_go_committed`] (`W12-A1a`, R2: hosted on
/// `ShardState.vcs_stores`, zero `Arc`/locks, dropped cleanly with `state::take()`).
///
/// Invariants:
/// - `total_bytes` equals the exact sum of `ProtectedWindow::bytes` across `refcounts` (each
///   unique content-addressed window counted once) and is strictly bounded by shard-wide
///   `segment_resident_bytes` via cross-repository LRU eviction of the coldest repositories.
/// - `refcounts[window].count` equals the exact count of live repositories on this shard
///   protecting `window`, preventing cross-repo eviction of shared content-addressed windows.
/// - Every protected window still runs [`note_windows`] and [`ContentStore::mark_landed`] during
///   [`let_go_committed`], so no window is ever permanently pinned `by: "homes"`.
/// - `evict_queue` and `evict_queued` hold the exact same deduplicated set of refcount-0 windows
///   strictly within the derived queue cap (`tip_evict_queue_cap`), drained cooperatively in
///   `O(k)` slices (A-870 / R9) and never held exclusively in a cancellable local `Vec`.
#[derive(Debug, Default)]
pub(crate) struct TipResidency {
  /// Monotonic touch sequence stamped on each repository refresh for LRU eviction order.
  touch_seq: u64,
  /// Total unique protected window bytes across all repositories on this shard.
  total_bytes: u64,
  /// Protected tip-chain windows per live repository on this shard.
  by_repo: HashMap<RepositoryId, RepoTipEntry>,
  /// Cross-repository reference count and byte length per unique protected window identity.
  refcounts: HashMap<ContentId, ProtectedWindow>,
  /// Bounded, deduplicated FIFO queue of refcount-0 windows awaiting cooperative paced eviction.
  evict_queue: VecDeque<ContentId>,
  /// O(1) membership index paired with `evict_queue`.
  evict_queued: HashSet<ContentId>,
  /// Whether the single detached cooperative eviction task is currently active on this shard.
  evict_task_running: bool,
}

/// Derived: maximum distinct refcount-0 windows held in [`TipResidency::evict_queue`], sized from
/// `shard_cap / size_of::<ContentId>()` (at least one). Every non-empty Mercurial changelog or
/// manifest object exceeds `size_of::<ContentId>()` (32 B), so every window protected under
/// `shard_cap` fits while keeping queue + dedup metadata bounded to `<= 2 * shard_cap` (R3).
fn tip_evict_queue_cap(shard_cap: u64) -> usize {
  let entry_bytes = u64::try_from(core::mem::size_of::<ContentId>()).unwrap_or(1);
  usize::try_from(shard_cap.checked_div(entry_bytes.max(1)).unwrap_or(0))
    .unwrap_or(usize::MAX)
    .max(1)
}

impl TipResidency {
  /// Replaces `repository`'s protected window list with `new_windows` (unique `(window, len)`),
  /// enforces shard-wide `total_bytes <= shard_cap` via LRU eviction of coldest repositories,
  /// and atomically enqueues refcount-0 windows into `self.evict_queue` within `queue_cap`.
  fn replace_repo(
    &mut self,
    repository: RepositoryId,
    new_windows: Vec<(ContentId, u64)>,
    shard_cap: u64,
    queue_cap: usize,
  ) -> ReplaceOutcome {
    self.touch_seq = self.touch_seq.saturating_add(1);
    let touch = self.touch_seq;
    let prior = self
      .by_repo
      .remove(&repository)
      .map(|entry| entry.windows)
      .unwrap_or_default();
    let mut evict = Vec::new();
    let keep_repo = if new_windows.is_empty() {
      self.decrement_windows(prior, &mut evict);
      None
    } else {
      self.apply_repo_windows(repository, touch, prior, new_windows, &mut evict);
      Some(repository)
    };
    let lru_evictions = self.evict_lru_to_cap(keep_repo, shard_cap, &mut evict);
    let queue_dropped = self.enqueue_evictions(evict, queue_cap);
    ReplaceOutcome {
      lru_evictions,
      queue_dropped,
    }
  }

  /// Applies `new_windows` for `repository`, incrementing added windows and decrementing removed
  /// ones from `prior`.
  fn apply_repo_windows(
    &mut self,
    repository: RepositoryId,
    touch: u64,
    prior: Vec<ContentId>,
    new_windows: Vec<(ContentId, u64)>,
    evict: &mut Vec<ContentId>,
  ) {
    let prior_set: HashSet<ContentId> = prior.iter().copied().collect();
    let mut new_set = HashSet::with_capacity(new_windows.len());
    let mut windows = Vec::with_capacity(new_windows.len());
    for (window, len) in new_windows {
      if new_set.insert(window) {
        if !prior_set.contains(&window) {
          self.increment_one(window, len);
        }
        windows.push(window);
      }
    }
    for window in prior {
      if !new_set.contains(&window) {
        self.decrement_one(window, evict);
      }
    }
    self.by_repo.insert(
      repository,
      RepoTipEntry {
        last_touch: touch,
        windows,
      },
    );
  }

  /// Immediately removes `repository` (called on [`crate::vcs_store::free`]), atomically
  /// enqueuing windows whose shard refcount reached `0` into `self.evict_queue` within `queue_cap`.
  fn remove_repo(&mut self, repository: RepositoryId, queue_cap: usize) -> u64 {
    let Some(entry) = self.by_repo.remove(&repository) else {
      return 0;
    };
    let mut evict = Vec::new();
    self.decrement_windows(entry.windows, &mut evict);
    self.enqueue_evictions(evict, queue_cap)
  }

  /// Evicts the coldest repositories (smallest `last_touch`, excluding `keep_repo`) until
  /// `self.total_bytes <= shard_cap`, returning the count of evicted repositories.
  fn evict_lru_to_cap(
    &mut self,
    keep_repo: Option<RepositoryId>,
    shard_cap: u64,
    evict: &mut Vec<ContentId>,
  ) -> u64 {
    let mut evicted = 0_u64;
    while self.total_bytes > shard_cap {
      let Some(victim) = self
        .by_repo
        .iter()
        .filter(|(repo_id, _)| Some(**repo_id) != keep_repo)
        .min_by_key(|(_, entry)| entry.last_touch)
        .map(|(repo_id, _)| *repo_id)
      else {
        break;
      };
      if let Some(entry) = self.by_repo.remove(&victim) {
        self.decrement_windows(entry.windows, evict);
        evicted = evicted.saturating_add(1);
      }
    }
    evicted
  }

  /// Enqueues refcount-0 windows from `evict` into the deduplicated bounded queue, returning how
  /// many unique unprotected windows were dropped at `queue_cap`.
  fn enqueue_evictions(&mut self, evict: Vec<ContentId>, queue_cap: usize) -> u64 {
    let mut dropped = 0_u64;
    for window in evict {
      if !self.enqueue_one(window, queue_cap) {
        dropped = dropped.saturating_add(1);
      }
    }
    dropped
  }

  /// Enqueues one `window` if unprotected and not already queued, respecting `queue_cap` (after
  /// discarding any stale re-protected entries at the queue front). Returns `false` only on cap.
  fn enqueue_one(&mut self, window: ContentId, queue_cap: usize) -> bool {
    if self.refcounts.contains_key(&window) || self.evict_queued.contains(&window) {
      return true;
    }
    while self.evict_queue.len() >= queue_cap
      && self
        .evict_queue
        .front()
        .is_some_and(|front| self.refcounts.contains_key(front))
    {
      let _ = self.pop_evict();
    }
    if self.evict_queue.len() >= queue_cap {
      return false;
    }
    self.evict_queued.insert(window);
    self.evict_queue.push_back(window);
    true
  }

  /// Pops the next queued window identity in `O(1)` and clears its membership bit.
  fn pop_evict(&mut self) -> Option<ContentId> {
    let window = self.evict_queue.pop_front()?;
    self.evict_queued.remove(&window);
    Some(window)
  }

  /// Empties `evict_queue` and its deduplication set together.
  fn clear_evict_queue(&mut self) {
    self.evict_queue.clear();
    self.evict_queued.clear();
  }

  /// Increments refcount for one unique `window`, adding `len` to `total_bytes` on `0 -> 1`.
  fn increment_one(&mut self, window: ContentId, len: u64) {
    match self.refcounts.get_mut(&window) {
      Some(held) => held.count = held.count.saturating_add(1),
      None => {
        self.refcounts.insert(
          window,
          ProtectedWindow {
            count: 1,
            bytes: len,
          },
        );
        self.total_bytes = self.total_bytes.saturating_add(len);
      }
    }
  }

  /// Decrements refcounts for all `windows`, appending those reaching `0` to `evict`.
  fn decrement_windows(&mut self, windows: Vec<ContentId>, evict: &mut Vec<ContentId>) {
    for window in windows {
      self.decrement_one(window, evict);
    }
  }

  /// Decrements refcount for one `window`, removing it and recording eviction on `1 -> 0`.
  fn decrement_one(&mut self, window: ContentId, evict: &mut Vec<ContentId>) {
    let remove = match self.refcounts.get_mut(&window) {
      Some(held) if held.count > 1 => {
        held.count = held.count.saturating_sub(1);
        false
      }
      Some(_) => true,
      None => false,
    };
    if remove && let Some(removed) = self.refcounts.remove(&window) {
      self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
      evict.push(window);
    }
  }
}

/// Stages every resident window of `identity` into `(head_windows, head_bytes)` within
/// `remaining_cap`. Returns `false` if any window is already `Away`, missing, or exceeds
/// `remaining_cap`.
fn stage_object_windows(
  content: &ContentStore,
  identity: &ContentId,
  (seen, head_seen): (&HashSet<ContentId>, &mut HashSet<ContentId>),
  (head_windows, head_bytes, remaining_cap): (&mut Vec<(ContentId, u64)>, &mut u64, u64),
) -> bool {
  match content.form(identity) {
    Some(Form::Window) => stage_one_window(
      content,
      content.root_of(identity),
      (seen, head_seen),
      (head_windows, head_bytes, remaining_cap),
    ),
    Some(Form::List) => {
      for (window, _) in content.object_layout(identity) {
        if !stage_one_window(
          content,
          content.root_of(&window),
          (seen, head_seen),
          (head_windows, head_bytes, remaining_cap),
        ) {
          return false;
        }
      }
      true
    }
    _ => *identity == ContentId::of(&[]),
  }
}

/// Checks residency and byte budget for one resolved `Form::Window` `window`.
fn stage_one_window(
  content: &ContentStore,
  window: ContentId,
  (seen, head_seen): (&HashSet<ContentId>, &mut HashSet<ContentId>),
  (head_windows, head_bytes, remaining_cap): (&mut Vec<(ContentId, u64)>, &mut u64, u64),
) -> bool {
  if content.is_away(&window) {
    return false;
  }
  if seen.contains(&window) || !head_seen.insert(window) {
    return true;
  }
  let len = content.len_of(&window).unwrap_or(0);
  let next = head_bytes.saturating_add(len);
  if next > remaining_cap {
    return false;
  }
  *head_bytes = next;
  head_windows.push((window, len));
  true
}

/// Stages all resident windows of one open branch head (its changelog object plus its manifest
/// delta chain walking `row.base` down to `NONE`). Returns `None` if any link is missing, away,
/// cyclic, or exceeds `remaining_cap`.
fn stage_branch_head(
  content: &ContentStore,
  index: &slates_hg::index::HgIndex,
  rev: u32,
  seen: &HashSet<ContentId>,
  remaining_cap: u64,
) -> Option<(Vec<(ContentId, u64)>, u64)> {
  let cs = index.changeset(content, rev)?;
  if cs.closed {
    return None;
  }
  let mut head_seen = HashSet::new();
  let mut head_windows = Vec::new();
  let mut head_bytes = 0_u64;
  if !stage_object_windows(
    content,
    &cs.text,
    (seen, &mut head_seen),
    (&mut head_windows, &mut head_bytes, remaining_cap),
  ) {
    return None;
  }
  if cs.manifest == slates_hg::NULL_NODE {
    return Some((head_windows, head_bytes));
  }
  let mut mrev = index.rev(content, slates_hg::index::Log::Manifest, &cs.manifest)?;
  loop {
    let row = index.revision(content, slates_hg::index::Log::Manifest, mrev)?;
    if !stage_object_windows(
      content,
      &row.bytes,
      (seen, &mut head_seen),
      (&mut head_windows, &mut head_bytes, remaining_cap),
    ) {
      return None;
    }
    if row.base == slates_hg::index::NONE {
      break;
    }
    if row.base >= mrev {
      return None;
    }
    mrev = row.base;
  }
  Some((head_windows, head_bytes))
}

/// Collects unique resident `(window, len)` pairs across `index`'s open branch heads (newest
/// first), stopping early once `used_bytes >= cap`.
fn collect_head_windows(
  content: &ContentStore,
  index: &slates_hg::index::HgIndex,
  cap: u64,
) -> Vec<(ContentId, u64)> {
  let heads = index.branch_heads().head_revs();
  let mut seen = HashSet::new();
  let mut kept = Vec::new();
  let mut used_bytes = 0_u64;
  for rev in heads.into_iter().rev() {
    if used_bytes >= cap {
      break;
    }
    let remaining = cap.saturating_sub(used_bytes);
    let Some((head_windows, head_bytes)) = stage_branch_head(content, index, rev, &seen, remaining)
    else {
      continue;
    };
    used_bytes = used_bytes.saturating_add(head_bytes);
    for (window, len) in head_windows {
      if seen.insert(window) {
        kept.push((window, len));
      }
    }
  }
  kept
}

/// Collects unique resident window identities for `repository`'s active open branch heads
/// (newest heads first), strictly bounded by derived `tip_residency_cap = segment_resident_bytes`.
fn collect_repo_tip_windows(
  state: &mut ShardState,
  repository: RepositoryId,
) -> Vec<(ContentId, u64)> {
  let cap = segment_resident_bytes(state);
  crate::vcs_store::lent_state(state, |state| {
    let Some((content, store)) = state.vcs_stores.mercurial_ref(repository) else {
      return Vec::new();
    };
    collect_head_windows(content, &store.index, cap)
  })
}

/// Lets go of one refcount-0 `window` in `content` when it is still unprotected in `residency`.
/// Calls `mark_landed` before `let_go_landed` and avoids spurious `TEXTS_PINNED` increments when a
/// concurrent push temporarily holds `pin_unlanded` or has not yet run `note_windows`.
fn evict_one_unprotected_window(
  content: &mut ContentStore,
  residency: &TipResidency,
  window: &ContentId,
) -> u64 {
  if !residency.refcounts.contains_key(window)
    && content.mark_landed(window)
    && let Ok(bytes) = content.let_go_landed(window, crate::vcs_store::landed_pin(window))
  {
    return bytes;
  }
  0
}

/// Drains one bounded cooperative `O(k)` slice directly from `VcsStores::hg_tip_residency.evict_queue`
/// (popping one window at a time inside the `copy_slice_bytes` / `step_quantum_ns` budget loop
/// without touching the queue tail), returning whether more windows remain queued (A-870 / R9).
fn drain_queued_tip_evict_slice(state: &mut ShardState, freed_counter: &'static str) -> bool {
  #[cfg(test)]
  if crate::vcs_store::KEEP_LANDED.with(core::cell::Cell::get) {
    state.vcs_stores.hg_tip_residency.clear_evict_queue();
    return false;
  }
  if state.vcs_stores.hg_tip_residency.evict_queue.is_empty() {
    return false;
  }
  let budget = state.config.copy_slice_bytes();
  let quantum_ns = state.config.step_quantum_ns();
  let started_ns = slates_rt::futures::now_ns();
  let (freed, more) = crate::vcs_store::lent_state(state, |state| {
    crate::vcs_store::within_budget(state, 0, |stores| {
      let (content, residency) = stores.content_and_hg_tip_residency_mut();
      let Some(content) = content else {
        residency.clear_evict_queue();
        return (0_u64, false);
      };
      let mut freed = 0_u64;
      while let Some(window) = residency.pop_evict() {
        freed = freed.saturating_add(evict_one_unprotected_window(content, residency, &window));
        if freed >= budget || slates_rt::futures::now_ns().saturating_sub(started_ns) >= quantum_ns
        {
          break;
        }
      }
      (freed, !residency.evict_queue.is_empty())
    })
  });
  if freed > 0 {
    state.count(freed_counter, freed);
    settle_deferred_if_due(state);
  }
  more
}

/// Drop guard for the single detached cooperative tip-eviction drainer so cancellation, unwind,
/// drop-before-first-poll, or shutdown never wedges `TipResidency::evict_task_running = true`.
struct EvictTaskGuard;

impl Drop for EvictTaskGuard {
  fn drop(&mut self) {
    let _ = crate::state::with_state_at_shutdown(|state| {
      state.vcs_stores.hg_tip_residency.evict_task_running = false;
    });
  }
}

/// Cooperatively drains `VcsStores::hg_tip_residency.evict_queue` in bounded `O(k)` slices
/// (`image_resumed`, `copy_slice_bytes`, `step_quantum_ns`, `yield_now`) and counts freed bytes
/// into `freed_counter` (A-870 / R9). Cancellation-safe: dropping mid-drain leaves remaining
/// windows queued in `evict_queue` for the shard's detached drainer.
async fn drain_tip_evict_queue_paced(freed_counter: &'static str) {
  loop {
    crate::content_holder::image_resumed().await;
    let Some(more) =
      crate::state::with_state(|state| drain_queued_tip_evict_slice(state, freed_counter))
    else {
      return;
    };
    if !more {
      break;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Detached cooperative drainer for `VcsStores::hg_tip_residency.evict_queue` (A-870 / R9).
/// Owns `_guard` from future construction so any drop resets `evict_task_running = false`.
async fn drain_queued_tip_evictions(_guard: EvictTaskGuard) {
  drain_tip_evict_queue_paced(TEXT_BYTES_LET_GO).await;
  let _ = crate::state::with_state(crate::vcs_store::release_excess_extents);
}

/// Handles the result of spawning [`drain_queued_tip_evictions`]:
/// - `Ok(_)`: detached drainer owns `evict_task_running` through [`EvictTaskGuard`].
/// - `Err(RtError::NotOnShardThread)`: no executor active (pure sync test), reset flag and drain
///   synchronously ONLY when `!image_paused(state)`.
/// - `Err(TooManyTasks | _)`: live shard refused spawn; reset flag, bump
///   [`TIP_RESIDENCY_EVICT_SPAWN_REFUSED`], and retry on next refresh/release without bypassing
///   `image_paused` or blocking the shard.
fn handle_evict_drainer_spawn(
  state: &mut ShardState,
  spawned: Result<slates_rt::TaskId, slates_rt::RtError>,
) {
  match spawned {
    Ok(_) => {}
    Err(slates_rt::RtError::NotOnShardThread) => {
      state.vcs_stores.hg_tip_residency.evict_task_running = false;
      if !crate::content_holder::image_paused(state) {
        while drain_queued_tip_evict_slice(state, TEXT_BYTES_LET_GO) {}
      }
    }
    Err(_) => {
      state.vcs_stores.hg_tip_residency.evict_task_running = false;
      state.count(TIP_RESIDENCY_EVICT_SPAWN_REFUSED, 1);
    }
  }
}

/// Ensures the single detached cooperative tip-eviction drainer is active whenever
/// `VcsStores::hg_tip_residency.evict_queue` is non-empty.
fn ensure_tip_eviction_drainer(state: &mut ShardState) {
  let residency = &mut state.vcs_stores.hg_tip_residency;
  if residency.evict_task_running || residency.evict_queue.is_empty() {
    return;
  }
  residency.evict_task_running = true;
  let spawned = slates_rt::futures::spawn_detached(drain_queued_tip_evictions(EvictTaskGuard));
  handle_evict_drainer_spawn(state, spawned);
}

/// Refreshes `repository`'s active open branch-head tip-residency windows under the shard-wide
/// LRU byte cap (`segment_resident_bytes`), atomically enqueuing refcount-0 superseded or
/// LRU-evicted windows into `VcsStores::hg_tip_residency.evict_queue` and scheduling cooperative
/// paced eviction (called from `let_go_committed`, `vcs_store::replay_ended`, and
/// `hg_made::apply_made`; `W12-A1a`).
pub(crate) fn refresh_tip_residency_async(state: &mut ShardState, repository: RepositoryId) {
  let shard_cap = segment_resident_bytes(state);
  let queue_cap = tip_evict_queue_cap(shard_cap);
  let new_windows = collect_repo_tip_windows(state, repository);
  let (outcome, total_bytes, queued) = {
    let table = &mut state.vcs_stores.hg_tip_residency;
    let outcome = table.replace_repo(repository, new_windows, shard_cap, queue_cap);
    (
      outcome,
      table.total_bytes,
      u64::try_from(table.evict_queue.len()).unwrap_or(u64::MAX),
    )
  };
  state.count(TIP_RESIDENCY_LRU_EVICTIONS, outcome.lru_evictions);
  state.count(TIP_RESIDENCY_EVICT_QUEUE_FULL, outcome.queue_dropped);
  state.count_max(TIP_RESIDENCY_BYTES, total_bytes);
  state.count_max(TIP_RESIDENCY_EVICT_QUEUED_MOST, queued);
  ensure_tip_eviction_drainer(state);
}

/// Immediately removes `repository` from shard-owned `VcsStores::hg_tip_residency` and schedules
/// cooperative paced eviction for any refcount-0 windows (hooked directly in `vcs_store::free`;
/// `W12-A1a`).
pub(crate) fn release_repo_tip_residency(state: &mut ShardState, repository: RepositoryId) {
  let queue_cap = tip_evict_queue_cap(segment_resident_bytes(state));
  let (dropped, queued) = {
    let table = &mut state.vcs_stores.hg_tip_residency;
    let dropped = table.remove_repo(repository, queue_cap);
    (
      dropped,
      u64::try_from(table.evict_queue.len()).unwrap_or(u64::MAX),
    )
  };
  state.count(TIP_RESIDENCY_EVICT_QUEUE_FULL, dropped);
  state.count_max(TIP_RESIDENCY_EVICT_QUEUED_MOST, queued);
  ensure_tip_eviction_drainer(state);
}

/// Test-only snapshot of shard-owned `TipResidency`: `(tracked_repos, total_bytes, queued_evicts)`.
#[cfg(test)]
pub(crate) fn tip_residency_stats() -> (usize, u64, usize) {
  crate::state::with_state(|state| {
    let table = &state.vcs_stores.hg_tip_residency;
    (
      table.by_repo.len(),
      table.total_bytes,
      table.evict_queue.len(),
    )
  })
  .unwrap_or((0, 0, 0))
}

/// Test-only check for whether `repository` is currently tracked in shard-owned `TipResidency`.
#[cfg(test)]
pub(crate) fn tip_residency_holds_repo(repository: RepositoryId) -> bool {
  crate::state::with_state(|state| {
    state
      .vcs_stores
      .hg_tip_residency
      .by_repo
      .contains_key(&repository)
  })
  .unwrap_or(false)
}

/// Marks non-excluded windows of `identity` landed in `content` and lets go only windows NOT
/// protected in `protected` or `excluded`, preserving `mark_landed` on `TipResidency` windows so
/// protected tip windows never leak `NotLanded` or `by: "homes"` pins (`W12-A1a`) while leaving
/// intra-push `excluded` windows untouched until their own release turn.
fn let_go_object_respecting_tip(
  content: &mut ContentStore,
  identity: &ContentId,
  protected: &HashMap<ContentId, ProtectedWindow>,
  excluded: &[&HashSet<ContentId>],
) -> (u64, u64) {
  match content.form(identity) {
    Some(Form::Window) => {
      let window = content.root_of(identity);
      let_go_window_respecting_tip(content, &window, protected, excluded)
    }
    Some(Form::List) => {
      let (mut freed, mut pinned) = (0_u64, 0_u64);
      for (window, _) in content.object_layout(identity) {
        let resolved = content.root_of(&window);
        let (more, kept) = let_go_window_respecting_tip(content, &resolved, protected, excluded);
        freed = freed.saturating_add(more);
        pinned = pinned.saturating_add(kept);
      }
      (freed, pinned)
    }
    _ => (0, 0),
  }
}

/// Skips `window` completely when present in any set in `excluded` (before `mark_landed`);
/// otherwise calls `mark_landed` and skips ONLY `let_go_landed` when `window` is protected in
/// `protected`.
fn let_go_window_respecting_tip(
  content: &mut ContentStore,
  window: &ContentId,
  protected: &HashMap<ContentId, ProtectedWindow>,
  excluded: &[&HashSet<ContentId>],
) -> (u64, u64) {
  if excluded.iter().any(|set| set.contains(window)) {
    return (0, 0);
  }
  if !content.mark_landed(window) {
    return (0, 0);
  }
  if protected.contains_key(window) {
    return (0, 0);
  }
  match content.let_go_landed(window, crate::vcs_store::landed_pin(window)) {
    Ok(bytes) => (bytes, 0),
    Err(LetGoRefused::Pinned { .. } | LetGoRefused::Unlanded) => (0, 1),
    Err(_) => (0, 0),
  }
}

/// Notes and lets go of one revision's objects respecting `protected` and `excluded`, returning
/// `(freed, pinned)`.
fn let_go_one_revision(
  content: &mut ContentStore,
  noting: Option<RepositoryId>,
  revision: &FileContents,
  protected: &HashMap<ContentId, ProtectedWindow>,
  excluded: &[&HashSet<ContentId>],
) -> (u64, u64) {
  let (mut freed, mut pinned) = (0_u64, 0_u64);
  for identity in revision.identities() {
    if let Some(repository) = noting {
      note_windows(content, repository, revision, identity);
    }
    let (more, kept) = let_go_object_respecting_tip(content, identity, protected, excluded);
    freed = freed.saturating_add(more);
    pinned = pinned.saturating_add(kept);
  }
  (freed, pinned)
}

/// Whether `pace` has spent its turn budget.
fn pace_spent(pace: &mut LetGoPace<'_>) -> bool {
  match pace {
    LetGoPace::Deadline(deadline_ns) => slates_rt::futures::now_ns() >= *deadline_ns,
    LetGoPace::Adaptive { paced, costs } => !paced.more(crate::vcs_store::ANSWER_STEP, costs),
  }
}

/// [`let_go_windows`] over `contents` a revision at a time until `pace` ends or `budget` bytes are
/// let go, one revision at least: the bytes freed, the windows kept pinned, and how many revisions were taken. The
/// budget bounds what one borrow frees into the frees held for the committed image, which the clock alone did not (a
/// window's let-go costs the same whatever its length).
fn let_go_windows_until(
  state: &mut ShardState,
  noting: Option<RepositoryId>,
  contents: &[FileContents],
  (mut pace, budget, logs, excluded): (LetGoPace<'_>, u64, LetGoLogs, &[&HashSet<ContentId>]),
) -> (u64, u64, usize) {
  #[cfg(test)]
  if crate::vcs_store::KEEP_LANDED.with(core::cell::Cell::get) {
    return (0, 0, contents.len());
  }
  // The repository's windows are the shard's chunk store's, lent to its content store for the step.
  let out = crate::vcs_store::lent_state(state, |state| {
    crate::vcs_store::within_budget(state, 0, |stores| {
      let (content, residency) = stores.content_and_hg_tip_residency_mut();
      let Some(content) = content else {
        return (0, 0, contents.len());
      };
      let (mut freed, mut pinned, mut taken) = (0_u64, 0_u64, 0_usize);
      for revision in contents {
        // The changelog's and the manifests' texts go only once their changeset is named (a push's entry committed, an
        // import landed), or for older non-tail manifests once `Stage::Manifests` finishes: until then intake reads
        // them (goal 93, C1 (1) P5, main's ruling of 2026-11-23 20:53).
        if matches!(logs, LetGoLogs::Skip) && is_log_path(&revision.path) {
          taken = taken.saturating_add(1);
          continue;
        }
        let (more, kept) =
          let_go_one_revision(content, noting, revision, &residency.refcounts, excluded);
        freed = freed.saturating_add(more);
        pinned = pinned.saturating_add(kept);
        taken = taken.saturating_add(1);
        if pace_spent(&mut pace) || freed >= budget {
          break;
        }
      }
      (freed, pinned, taken)
    })
  });
  if let LetGoPace::Adaptive { mut paced, costs } = pace {
    paced.close(slates_rt::futures::now_ns(), costs);
  }
  out
}

/// Whether `path` names the changelog's or the manifest log's texts (`slates_hg::push::intake::CHANGELOG_PATH`,
/// `MANIFEST_PATH`), not a file's.
fn is_log_path(path: &[u8]) -> bool {
  path == slates_hg::push::intake::CHANGELOG_PATH || path == slates_hg::push::intake::MANIFEST_PATH
}

/// Counter: the turns a committed run's or a landed import's file revisions were noted and let go over
/// ([`let_go_committed`]). Format: a counter name in the status report.
pub(crate) const LET_GO_TURNS: &str = "vcs.hg.landed_let_go_turns";
/// Counter: the longest of those turns, nanoseconds: held under the shard's step quantum (goal 93: a whole-history
/// push's let-go in one poll spun shard 0 for 1,045 ms of CPU on CI's x86 runner, run 45110563116). Format: a counter
/// name in the status report.
pub(crate) const LET_GO_LONGEST_TURN_NS: &str = "vcs.hg.landed_let_go_longest_turn_ns";

/// Returns a test-pinned nanosecond turn budget when [`TEST_LET_GO_TURN_NS`] is armed, or `None`
/// in production (where [`let_go_committed`] uses A-783 adaptive pacing).
fn test_let_go_turn_ns() -> Option<u64> {
  #[cfg(test)]
  {
    let set = TEST_LET_GO_TURN_NS.with(core::cell::Cell::get);
    if set > 0 {
      return Some(set);
    }
  }
  None
}

/// Publishes the shard image when deferred arena frees reach one disk segment
/// ([`segment_bytes`]), called once per settled segment and per committed let-go turn so deferred
/// frees settle before the next batch allocates without issuing per-slice publications (R3).
pub(crate) fn settle_deferred_if_due(state: &mut ShardState) {
  if crate::content_holder::held_now(state) >= segment_bytes(state) {
    let _ = crate::verbs::publish_shard(state);
  }
}

/// Runs one paced turn of [`let_go_committed`], updating telemetry counters and settling deferred
/// arena frees if due; returns how many revisions were processed.
fn let_go_committed_turn(
  state: &mut ShardState,
  repository: RepositoryId,
  rest: &[FileContents],
  freed_pinned: (&'static str, &'static str),
  costs: &mut crate::vcs_store::TurnCosts,
) -> usize {
  let began = slates_rt::futures::now_ns();
  let (pace, budget) = match test_let_go_turn_ns() {
    Some(turn_ns) => (
      LetGoPace::Deadline(began.saturating_add(turn_ns)),
      state.config.copy_slice_bytes(),
    ),
    None => {
      let quantum = super::hg_push::hg_paced_quantum(state, costs);
      (
        LetGoPace::Adaptive {
          paced: crate::vcs_store::paced_turn(quantum, began),
          costs,
        },
        state
          .config
          .copy_slice_bytes_within(quantum)
          .max(state.config.copy_slice_bytes()),
      )
    }
  };
  let (freed, pinned, taken) = let_go_windows_until(
    state,
    Some(repository),
    rest,
    (pace, budget, LetGoLogs::Include, &[]),
  );
  state.count(freed_pinned.0, freed);
  state.count(freed_pinned.1, pinned);
  state.count(LET_GO_TURNS, 1);
  state.count_max(
    LET_GO_LONGEST_TURN_NS,
    slates_rt::futures::now_ns().saturating_sub(began),
  );
  settle_deferred_if_due(state);
  taken
}

/// Notes `contents`, the file revisions of `repository` its index now holds (a push's entry committed, an import
/// landed), for a home and lets their windows go ([`let_go_windows`]), a turn at a time under A-783 adaptive pacing
/// (or [`TEST_LET_GO_TURN_NS`] when set by a test), yielding between: a whole history's revisions are hundreds of
/// thousands, never one poll's work. Counted into `freed_pinned` (the push's or the import's counters), with the turns
/// and the longest. Ends where the shard's state is gone; what was not let go then stays held, read as before.
///
/// Cancellation-safe (`W12-A1a`): [`refresh_tip_residency_async`] atomically enqueues all
/// superseded and LRU-evicted tip windows into `VcsStores::hg_tip_residency.evict_queue` and
/// schedules the detached drainer before the first `.await`, so dropping this future mid-run never
/// leaks refcount-0 windows.
pub(crate) async fn let_go_committed(
  repository: RepositoryId,
  contents: Vec<FileContents>,
  freed_pinned: (&'static str, &'static str),
) {
  if crate::state::with_state(|state| refresh_tip_residency_async(state, repository)).is_none() {
    return;
  }
  let mut at = 0_usize;
  let mut costs = crate::vcs_store::TurnCosts::ZERO;
  while let Some(rest) = contents.get(at..).filter(|rest| !rest.is_empty()) {
    // Each turn waits while a publication of the shard's image is owed past its bound (A-870 piece 2, main's progress
    // rule), woken by the publication that carries it up.
    crate::content_holder::image_resumed().await;
    let Some(taken) = crate::state::with_state(|state| {
      let_go_committed_turn(state, repository, rest, freed_pinned, &mut costs)
    }) else {
      return;
    };
    at = at.saturating_add(taken.max(1));
    slates_rt::futures::yield_now().await;
  }
  drain_tip_evict_queue_paced(freed_pinned.0).await;
  let _ = crate::state::with_state(crate::vcs_store::release_excess_extents);
}

/// Notes each window of `identity`, one of `revision`'s objects in `repository`, with the revision for a home on this
/// shard (`homes::note_landed`) where a home would pin it (`vcs_store::landed_pin`: the shard holds it for the region,
/// itself or as a window of an object), so the note brings it back in the pin's place (w-shared's 1ecb57cf4, main's
/// ruling): a window no home holds is read only through the repository's index, which brings it back by itself, and needs
/// none. A window noted already keeps its note.
fn note_windows(
  content: &slates_vcs::ContentStore,
  repository: RepositoryId,
  revision: &FileContents,
  identity: &slates_vcs::ContentId,
) {
  use crate::vcs_store::homes::{self, HgLanded, Landed};
  for (window, _) in content.object_layout(identity) {
    if crate::vcs_store::landed_pin(&window).is_some() {
      homes::note_landed(
        window,
        Landed::Hg(HgLanded {
          repository,
          path: revision.path.clone(),
          node: revision.node,
        }),
      );
    }
  }
}

/// `repository`'s landing turn for a push's entry's commit (module docs, "Apart from the turn"), parking for it where
/// it is held, at most [`PATIENCE_NS`]: the turn, or slates' words past the patience; none where the shard's state is
/// gone.
pub(crate) async fn commit_turn(repository: RepositoryId) -> Option<Result<Turn, Vec<u8>>> {
  match crate::state::with_state(|state| Turn::take_now(state, repository))? {
    Some(turn) => Some(Ok(turn)),
    None => parked(repository).await,
  }
}

/// [`PATIENCE_NS`], or a test's on this shard's thread (`TEST_TURN_PATIENCE_NS`, set by the tests alone).
fn patience_ns() -> u64 {
  #[cfg(test)]
  {
    let set = TEST_TURN_PATIENCE_NS.with(core::cell::Cell::get);
    if set > 0 {
      return set;
    }
  }
  PATIENCE_NS
}

/// `repository`'s landing turn, parked for at most [`PATIENCE_NS`], the wait counted; slates' words past it; none where
/// the shard's state is gone.
async fn parked(repository: RepositoryId) -> Option<Result<Turn, Vec<u8>>> {
  crate::state::with_state(|state| state.count(TURN_WAITS, 1))?;
  let began = slates_rt::futures::now_ns();
  let waited = slates_rt::futures::within(patience_ns(), landing::turn(repository)).await;
  let spent = slates_rt::futures::now_ns().saturating_sub(began);
  let turn = crate::state::with_state(|state| {
    state.count(TURN_WAITED_NS, spent);
    match waited {
      Ok(Some(turn)) => turn.map(Ok),
      Ok(None) => {
        state.count(TURN_GIVEN_UP, 1);
        Some(Err(TURN_PAST_PATIENCE.to_vec()))
      }
      Err(_) => None,
    }
  });
  turn.flatten()
}

/// A push's segment changeset put whole in the origin shard's content store, its `Record`, `Payload` and `Texts` each by
/// its identity and length (ruling R: each homed in the region by identity before the segment lands, its buffers dropped
/// once put, so at most one segment is held twice, briefly; main 01a20182's condition of 2026-11-26), and the header at
/// its repository's next sequence. Landed a piece at a time from the content
/// store ([`HeldSegment::landed`]), then given back ([`HeldSegment::given_back`]).
#[derive(Debug)]
pub(crate) struct HeldSegment {
  /// The node's store.
  disk: StoreHandle,
  /// The changeset's header.
  header: Header,
  /// Its `Record`, held whole on the origin: its identity and length.
  pub(crate) record: (slates_vcs::ContentId, u64),
  /// Its `Payload`, held whole on the origin: its identity and length.
  pub(crate) payload: (slates_vcs::ContentId, u64),
  /// Its `Texts`, held whole on the origin: its identity and length.
  pub(crate) texts: (slates_vcs::ContentId, u64),
  /// Whether this segment's sections still hold their `pin_unlanded` guards and origin name holds
  /// until [`HeldSegment::given_back`] runs (cancel-safe via [`Drop`]).
  pinned: bool,
}

impl HeldSegment {
  /// Its bytes by section, for [`count_landed`].
  pub(crate) fn section_bytes(&self) -> SectionBytes {
    [self.record.1, self.payload.1, self.texts.1]
  }

  /// Its three sections, each by identity and length, in the order it lands them.
  pub(crate) fn sections(&self) -> [(SectionKind, (slates_vcs::ContentId, u64)); 3] {
    [
      (SectionKind::Record, self.record),
      (SectionKind::Payload, self.payload),
      (SectionKind::Texts, self.texts),
    ]
  }

  /// The segment as its list names it ([`record::SegmentEntry`]).
  pub(crate) fn entry(&self) -> record::SegmentEntry {
    record::SegmentEntry {
      sequence: self.header.sequence,
      record: (self.record.0.0, self.record.1),
      payload: (self.payload.0.0, self.payload.1),
      texts: (self.texts.0.0, self.texts.1),
    }
  }

  /// Homes its sections side by side for `run`'s attempt ([`sections_homed`]), `sections` the bytes the segment was made
  /// of: the parts its landing hands the store.
  pub(crate) async fn homed(
    &self,
    run: &mut Run,
    sections: [PrehashedSection; 3],
  ) -> Option<Result<Vec<Part>, HomeRefused>> {
    sections_homed(run, self.parts(sections).collect()).await
  }

  /// `sections`, the bytes it was made of, each by its kind in the order it lands them.
  fn parts(
    &self,
    sections: [PrehashedSection; 3],
  ) -> impl Iterator<Item = (SectionKind, PrehashedSection)> + use<> {
    let kinds = self.sections().map(|(kind, _)| kind);
    kinds.into_iter().zip(sections)
  }

  /// Lands it on the node's store through the store's sliced landing: each section a piece at a time
  /// (`slates_store::store::PIECE_BYTES`) read from the origin's content store into one buffer each part hands back, as
  /// git's push lands its pack (`git_push::landed_in_pieces`); committed, answered once durable. A piece the content store
  /// no longer holds refuses it (`StoreError::NotStaged`).
  pub(crate) async fn landed(
    &self,
  ) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
    let mut header = self.header;
    /// Format: a segment's sections: its record, its payload and its texts.
    const SEGMENT_SECTIONS: u16 = 3;
    header.sections = SEGMENT_SECTIONS;
    let mut open = self.disk.begin(header).await?;
    for (kind, (identity, len)) in self.sections() {
      open.section(kind, len).await?;
      held_streamed(&mut open, (identity, len)).await?;
    }
    open.commit().await
  }

  /// Lands it buffered as `header`'s changeset, flushed with the run's list: from `parts`, its sections' own bytes, or
  /// from the content store where there are none ([`section_landed`]). Sections that all fit a piece go to the owner in
  /// one message, as they do where the daemon has no bulk helper to digest them.
  pub(crate) async fn landed_buffered(
    &self,
    disk: &StoreHandle,
    mut header: Header,
    parts: Option<Vec<Part>>,
  ) -> Result<slates_store::log::Located, OwnerError> {
    let digesting = crate::bulk_pool::batch_worker_slots() > 0;
    let parts = match parts {
      Some(parts) if !digesting || parts.iter().all(|(_, bytes)| bytes.len() <= PIECE_BYTES) => {
        return disk.land_buffered(header, parts).await;
      }
      Some(parts) => parts.into_iter().map(|(_, bytes)| Some(bytes)).collect(),
      None => vec![None, None, None],
    };
    /// Format: a segment's sections: its record, its payload and its texts.
    const SEGMENT_SECTIONS: u16 = 3;
    header.sections = SEGMENT_SECTIONS;
    let mut open = disk.begin(header).await?;
    for (section, bytes) in self.sections().into_iter().zip(parts) {
      section_landed(&mut open, section, bytes).await?;
    }
    open.commit_buffered().await
  }

  /// Gives back the origin's holds of its sections (`vcs_store::put_names_whole`'), releasing their
  /// `pin_unlanded` guards first and letting them go a slice a turn where they `landed`
  /// ([`give_back_sections`]): each let go where it lies on the node's store, its home told to record
  /// where its windows lie and let its copy go, brought back by `disk.piece` on a read, as a landed
  /// git pack is; its region hold stays, the attempt's until the entry commits.
  pub(crate) fn given_back(&mut self, state: &mut ShardState, landed: bool) {
    if !self.pinned {
      return;
    }
    self.pinned = false;
    let sections = self.sections().map(|(_, (identity, _))| identity);
    unpin_sections(state, sections);
    give_back_sections(state, sections, landed);
  }

  /// Forgets this segment's sequence from the node store when a pipelined landing finished after
  /// its owning push task was cancelled (`hg_push`'s `InFlightSegment` cancellation cleanup).
  pub(crate) async fn forget(&self) {
    let forgot = self
      .disk
      .forget(self.header.repository, self.header.sequence)
      .await;
    if crate::state::with_state(|state| match forgot {
      Ok(dropped) => state.count(RUN_ROWS_FORGOTTEN, dropped),
      Err(_) => state.count(RUN_ROWS_UNFORGOTTEN, 1),
    })
    .is_none()
    {
      slates_machine::log_line!(
        "slates-server: detached hg segment forget ended after shard state went away \
         (sequence={}, ok={})",
        self.header.sequence,
        forgot.is_ok()
      );
    }
  }
}

impl Drop for HeldSegment {
  fn drop(&mut self) {
    if self.pinned {
      let _ = crate::state::with_state(|state| self.given_back(state, false));
    }
  }
}

/// Lands the section `kind` the content store holds as `held` into `open`: a keyed one longer than a piece from `bytes`
/// with its digests made off the store's owner ([`digested_section`]), any other from the content store.
async fn section_landed(
  open: &mut SlicedLanding,
  (kind, held): (SectionKind, (ContentId, u64)),
  bytes: Option<Vec<u8>>,
) -> Result<(), OwnerError> {
  match bytes {
    Some(bytes) if kind != SectionKind::Texts && bytes.len() > PIECE_BYTES => {
      digested_section(open, (kind, held), bytes).await
    }
    _ => {
      open.section(kind, held.1).await?;
      held_streamed(open, held).await
    }
  }
}

/// Streams the object `(identity, len)` from this shard's content store into `open`'s section, a piece at a time through
/// one buffer each part hands back. Refused `NotStaged` where the content store no longer holds a piece.
async fn held_streamed(
  open: &mut SlicedLanding,
  (identity, len): (ContentId, u64),
) -> Result<(), OwnerError> {
  let mut buffer = Vec::with_capacity(PIECE_BYTES);
  let mut at = 0u64;
  while at < len {
    buffer.clear();
    let filled = crate::state::with_state(|state| {
      crate::vcs_store::homes::held_piece_into(
        state,
        (identity, len, at),
        (PIECE_BYTES, &mut buffer),
      )
    })
    .unwrap_or(false);
    if !filled || buffer.is_empty() {
      return Err(OwnerError::Store(StoreError::NotStaged));
    }
    at = at.saturating_add(u64::try_from(buffer.len()).unwrap_or(u64::MAX));
    buffer = open.part(buffer).await?;
  }
  Ok(())
}

/// Counter: slabs of a push's segment sections landed with their digests made off the store's owner
/// ([`digested_section`]; non-vacuity). Format: a counter name in the status report.
pub(crate) const PREDIGESTED_SEGMENT_SLABS: &str = "vcs.hg.push.predigested_segment_slabs";

/// One keyed section on its way to a bulk helper ([`digested_section`]).
///
/// Field order is load-bearing for `Drop`: `bytes` goes before `cancel` counts the helper done.
struct SectionDigest {
  context: PreDigestContext,
  bytes: Vec<u8>,
  cancel: HelperCancelGuard,
}

/// A [`SectionDigest`]'s slabs in the section's order, none where its landing was dropped meanwhile.
///
/// Field order is load-bearing for `Drop`, as [`SectionDigest`]'s.
struct DigestedSection {
  slabs: Result<Option<Vec<PreDigestedSlab>>, StoreError>,
  _cancel: HelperCancelGuard,
}

impl SectionDigest {
  /// Cuts the section into slabs from its end and digests each: a cut copies only the slab it takes off, and the first
  /// slab keeps the section's own buffer, the room the others left given back. So the slabs hold the section's bytes
  /// once, whatever waits for them to be written.
  fn run(self) -> DigestedSection {
    let Self {
      context,
      mut bytes,
      cancel,
    } = self;
    let mut starts: Vec<usize> = (0..bytes.len())
      .step_by(context.slab_cap().max(1))
      .collect();
    let mut digested = Vec::with_capacity(starts.len());
    let slabs = loop {
      let Some(start) = starts.pop() else {
        digested.reverse();
        break Ok(Some(digested));
      };
      let slab = if start == 0 {
        bytes.shrink_to_fit();
        core::mem::take(&mut bytes)
      } else {
        bytes.split_off(start)
      };
      let offset = u64::try_from(start).unwrap_or(u64::MAX);
      match context.digest_slab_cancellable(offset, slab, || cancel.is_cancelled()) {
        Ok(Some(slab)) => digested.push(slab),
        Ok(None) => break Ok(None),
        Err(refused) => break Err(refused),
      }
    };
    DigestedSection {
      slabs,
      _cancel: cancel,
    }
  }
}

/// `bytes`, the section `context` was opened for, cut into slabs digested on a bulk helper, beside `budget`, the room
/// they are charged to until they are written; none where no helper is free: run here it would hold the shard for the
/// whole section's hashing.
async fn digested_slabs(
  context: PreDigestContext,
  bytes: Vec<u8>,
  budget: ShardBudgetGuard,
) -> Result<Option<(Vec<PreDigestedSlab>, ShardBudgetGuard)>, StoreError> {
  let cancel = BatchCancelHandle::new()
    .map_err(|_| StoreError::Sizing("section digest cancel slots exhausted"))?;
  let in_flight = InFlightBatchGuard::new(budget, cancel);
  let digest = SectionDigest {
    context,
    bytes,
    cancel: in_flight.spawn_guard().ok_or(StoreError::BadRow)?,
  };
  let job = crate::bulk_pool::spawn_job(move || digest.run());
  if !job.is_offloaded() {
    return Ok(None);
  }
  let DigestedSection { slabs, _cancel } = job.join().await.ok_or(StoreError::BadRow)?;
  drop(_cancel);
  let charged = in_flight.disarm().map_err(|_| StoreError::BadRow)?;
  let slabs = slabs?.ok_or(StoreError::BadRow)?;
  Ok(Some((
    slabs,
    charged.unwrap_or_else(ShardBudgetGuard::empty),
  )))
}

/// Lands `bytes`, the keyed section `kind` the content store holds as `held`, with its digests made on a bulk helper: the
/// store's owner writes the slabs and hashes none of them again, and this shard copies none of them. Each slab stays
/// charged to the shard's budget until the owner has written it. Where the budget cannot hold the slabs beside the
/// section, or no helper is free, the section is streamed from the content store and the owner hashes it.
async fn digested_section(
  open: &mut SlicedLanding,
  (kind, held): (SectionKind, (ContentId, u64)),
  bytes: Vec<u8>,
) -> Result<(), OwnerError> {
  let Ok(budget) = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, held.1) else {
    open.section(kind, held.1).await?;
    return held_streamed(open, held).await;
  };
  let context = open.section_predigest(kind, held.1).await?;
  let digested = digested_slabs(context, bytes, budget).await;
  let Some((slabs, mut charged)) = digested.map_err(OwnerError::Store)? else {
    return held_streamed(open, held).await;
  };
  let count = u64::try_from(slabs.len()).unwrap_or(u64::MAX);
  for slab in slabs {
    let written = u64::try_from(slab.len()).unwrap_or(u64::MAX);
    drop(open.part_predigested(slab).await?);
    charged.release_part(written);
  }
  let _ = crate::state::with_state(|state| state.count(PREDIGESTED_SEGMENT_SLABS, count));
  Ok(())
}

/// Releases `ContentStore::pin_unlanded` guards held for each section in `sections`.
fn unpin_sections(
  state: &mut ShardState,
  sections: impl IntoIterator<Item = slates_vcs::ContentId>,
) {
  crate::vcs_store::lent_state(state, |state| {
    if let Some(content) = state.vcs_stores.content_mut() {
      for identity in sections {
        content.unpin_unlanded(&identity);
      }
    }
  });
}

/// Puts one segment section whole in the origin content store (`put_names_whole`, bringing back any
/// away windows from identical earlier landed sections) and pins its windows via `pin_unlanded` so
/// concurrent async `letting_go` from an earlier segment cannot evict its bytes before landing reads
/// them.
#[cfg(test)]
fn put_held_section(state: &mut ShardState, bytes: &[u8]) -> Option<slates_vcs::ContentId> {
  let identity = crate::vcs_store::put_names_whole(state, bytes)?;
  let pinned = crate::vcs_store::lent_state(state, |state| {
    state
      .vcs_stores
      .content_mut()
      .is_some_and(|content| content.pin_unlanded(&identity).is_ok())
  });
  if !pinned {
    crate::vcs_store::release_names(state, &identity);
    return None;
  }
  Some(identity)
}

/// Unpins and releases already-put segment sections when [`segment_held`] aborts early.
fn release_held_sections(
  state: &mut ShardState,
  sections: impl IntoIterator<Item = slates_vcs::ContentId> + Copy,
) {
  unpin_sections(state, sections);
  for identity in sections {
    crate::vcs_store::release_names(state, &identity);
  }
}

/// Gives back a push segment's held `sections` (A-767 C1): where it `landed`, each is let go a slice a turn and its
/// names released at its end (`vcs_store::let_go_sliced_then_release`), each slice freeing at most a copy slice into
/// the frees held for the committed image; else each released now. Before (main's 57k of 2026-11-27 19:00) a landed
/// segment's sections were let go whole in the borrow that gave them back: 264.5 MB into the held frees in one borrow,
/// the run's whole held peak.
pub(crate) fn give_back_sections(
  state: &mut ShardState,
  sections: impl IntoIterator<Item = slates_vcs::ContentId>,
  landed: bool,
) {
  for identity in sections {
    if landed {
      crate::vcs_store::let_go_sliced_then_release(state, identity);
    } else {
      crate::vcs_store::release_names(state, &identity);
    }
  }
}

/// Pre-hashed segment section (`Record`, `Payload`, or `Texts`) computed on a `BulkPool` worker
/// thread so shard 0 admits it into `ContentStore` without serial BLAKE3 hashing and then moves
/// its exact `Vec<u8>` directly into `StoreHandle::land_buffered` with zero extra copies.
#[derive(Debug)]
pub(crate) enum PrehashedSection {
  /// Single-window (or empty) section hashed once via [`slates_vcs::Hashed`].
  Single(slates_vcs::Hashed<Vec<u8>>),
  /// Multi-window section hashed once into whole + per-window identities via
  /// [`slates_vcs::content::HashedWindows`].
  Windows(slates_vcs::content::HashedWindows),
}

impl PrehashedSection {
  /// Hashes `bytes` at `window` into a [`PrehashedSection`] (pure function safe on `BulkPool`),
  /// returning `None` if multi-window subtree construction refuses.
  pub(crate) fn hash_vec(bytes: Vec<u8>, window: usize) -> Option<Self> {
    if window > 0 && bytes.len() > window {
      let subtree = slates_vcs::content::HashedSubtree::of_aligned_span(0, bytes, window)?;
      let hw = slates_vcs::content::HashedWindows::from_subtrees(vec![subtree], window)?;
      return Some(Self::Windows(hw));
    }
    Some(Self::Single(slates_vcs::Hashed::of(bytes)))
  }

  /// Cooperatively hashes `bytes` at `window` on a shard thread when `bulk_workers == 0`, yielding
  /// after each window (`bytes.len() > window`) or each `slice_bytes` piece (`bytes.len() <= window`)
  /// so Shard 0 never stalls past R9.
  pub(crate) async fn hash_vec_paced(
    bytes: Vec<u8>,
    window: usize,
    slice_bytes: usize,
  ) -> Option<Self> {
    if window > 0 && bytes.len() > window {
      let mut hasher = slates_vcs::content::ParallelWindowHasher::new(bytes, window).ok()?;
      while hasher.hash_next_in_place()? {
        slates_rt::futures::yield_now().await;
      }
      return hasher.finish().ok().map(Self::Windows);
    }
    let piece = slice_bytes.max(1);
    if bytes.len() <= piece {
      return Some(Self::Single(slates_vcs::Hashed::of(bytes)));
    }
    let mut builder = slates_vcs::content::HashedWindowBuilder::try_new(bytes.len())?;
    let mut offset = 0usize;
    for chunk in bytes.chunks(piece) {
      if !builder.write_at(offset, chunk) {
        return None;
      }
      offset = offset.saturating_add(chunk.len());
      slates_rt::futures::yield_now().await;
    }
    builder.finish().map(Self::Single)
  }

  /// Plain BLAKE3 whole-object identity of this section.
  pub(crate) fn identity(&self) -> slates_vcs::ContentId {
    match self {
      Self::Single(hashed) => hashed.identity(),
      Self::Windows(hw) => hw.identity(),
    }
  }

  /// Byte length of this section.
  pub(crate) fn len(&self) -> u64 {
    let len = match self {
      Self::Single(hashed) => hashed.bytes().len(),
      Self::Windows(hw) => hw.len(),
    };
    u64::try_from(len).unwrap_or(u64::MAX)
  }

  /// Unwraps the owned section bytes with zero copy.
  pub(crate) fn into_bytes(self) -> Vec<u8> {
    match self {
      Self::Single(hashed) => hashed.into_bytes(),
      Self::Windows(hw) => hw.into_bytes(),
    }
  }
}

/// Homes `sections`, a changeset's, each held whole in this shard's content store, side by side for `run`'s attempt
/// ([`homed_together`]): the parts they land as, or the first homing's refusal where one fell short. None when the
/// shard's state is gone.
///
/// Each homing is given its section by identity, whatever the region's size, and the bytes stay here for the landing: a
/// home that dies with the bytes it was sent costs the landing nothing.
async fn sections_homed(
  run: &mut Run,
  sections: Vec<(SectionKind, PrehashedSection)>,
) -> Option<Result<Vec<Part>, HomeRefused>> {
  let sources = sections
    .iter()
    .map(|(_, section)| HomeSource::Held(section.identity(), section.len()))
    .collect();
  let homed = homed_together(run, sources).await?;
  Some(homed.map(|()| {
    sections
      .into_iter()
      .map(|(kind, section)| (kind, section.into_bytes()))
      .collect()
  }))
}

/// A run's segment list held whole in the origin's content store, pinned there as a segment's sections are
/// ([`HeldSegment`]), until it is given back or dropped.
#[derive(Debug)]
struct HeldList {
  identity: ContentId,
  len: u64,
  pinned: bool,
}

impl HeldList {
  /// Holds `list`; none where the content store refused it.
  fn hold(state: &mut ShardState, list: &PrehashedSection) -> Option<HeldList> {
    let identity = put_held_section_prehashed(state, list)?;
    Some(HeldList {
      identity,
      len: list.len(),
      pinned: true,
    })
  }

  /// Gives back its hold, as [`HeldSegment::given_back`] gives back a segment's.
  fn given_back(&mut self, state: &mut ShardState, landed: bool) {
    if !core::mem::take(&mut self.pinned) {
      return;
    }
    unpin_sections(state, [self.identity]);
    give_back_sections(state, [self.identity], landed);
  }
}

impl Drop for HeldList {
  fn drop(&mut self) {
    if self.pinned {
      let _ = crate::state::with_state(|state| self.given_back(state, false));
    }
  }
}

/// A push's one segment kept back to land with its list (module docs, "One changeset for a small push").
#[derive(Debug)]
pub(crate) struct SoleSegment {
  /// The segment, its sections held on the origin.
  pub(crate) held: HeldSegment,
  /// Those sections' bytes.
  pub(crate) sections: [PrehashedSection; 3],
  /// Its file revisions.
  pub(crate) contents: Vec<FileContents>,
}

/// Admits one [`PrehashedSection`] into `content` whole, skipping Shard 0 BLAKE3 when all windows
/// stay resident and falling back to `put_object_whole` only if an identical window was previously
/// evicted away.
fn put_section_content_whole(
  content: &mut slates_vcs::ContentStore,
  section: &PrehashedSection,
) -> Option<slates_vcs::ContentId> {
  let id = match section {
    PrehashedSection::Single(hashed) => content.put_object_hashed(hashed.as_ref()).ok()?,
    PrehashedSection::Windows(hw) => content.put_object_hashed_windows(hw).ok()?,
  };
  if content.holds_whole(&id) {
    return Some(id);
  }
  let _ = content.release(&id);
  match section {
    PrehashedSection::Single(hashed) => content.put_object_whole_hashed(hashed.as_ref()).ok(),
    PrehashedSection::Windows(hw) => {
      let bytes = hw.clone().into_bytes();
      content.put_object_whole(&bytes).ok()
    }
  }
}

/// Puts one pre-hashed segment section whole into the origin content store and pins its windows via
/// `pin_unlanded` without re-hashing on shard 0.
fn put_held_section_prehashed(
  state: &mut ShardState,
  section: &PrehashedSection,
) -> Option<slates_vcs::ContentId> {
  let need = section.len();
  crate::vcs_store::within_budget(state, need, |stores| {
    let content = stores.content_mut()?;
    let identity = put_section_content_whole(content, section)?;
    if content.pin_unlanded(&identity).is_err() {
      let _ = content.release(&identity);
      return None;
    }
    Some(identity)
  })
}

/// Allocates the next changeset sequence and builds a [`HeldSegment`] from three pinned sections.
fn finish_held_segment(
  state: &mut ShardState,
  disk: StoreHandle,
  repository: RepositoryId,
  (record, payload, texts_held): (
    (slates_vcs::ContentId, u64),
    (slates_vcs::ContentId, u64),
    (slates_vcs::ContentId, u64),
  ),
) -> Option<Result<HeldSegment, record::WriteRefused>> {
  let Some(sequence) = state.vcs_stores.next_changeset(repository) else {
    release_held_sections(state, [record.0, payload.0, texts_held.0]);
    return None;
  };
  let header = Header {
    tool: Tool::Mercurial,
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  Some(Ok(HeldSegment {
    disk,
    header,
    record,
    payload,
    texts: texts_held,
    pinned: true,
  }))
}

/// [`segment_held`] for pre-hashed `(record, payload, texts)` sections computed in parallel on
/// `BulkPool`: admits all three into `ContentStore` without Shard 0 BLAKE3 and borrows the sections
/// so the caller can move their owned `Vec<u8>` payloads straight into `StoreHandle::land_buffered`.
pub(crate) fn segment_held_prehashed(
  state: &mut ShardState,
  repository: RepositoryId,
  expected_texts: usize,
  places_len: usize,
  (record_sec, payload_sec, texts_sec): (&PrehashedSection, &PrehashedSection, &PrehashedSection),
) -> Option<Result<HeldSegment, record::WriteRefused>> {
  let disk = state.vcs_disk.clone()?;
  if places_len != expected_texts {
    return Some(Err(record::WriteRefused::Allocation));
  }
  let Some(record) = put_held_section_prehashed(state, record_sec) else {
    return Some(Err(record::WriteRefused::Allocation));
  };
  let Some(payload) = put_held_section_prehashed(state, payload_sec) else {
    release_held_sections(state, [record]);
    return Some(Err(record::WriteRefused::Allocation));
  };
  let Some(texts_held) = put_held_section_prehashed(state, texts_sec) else {
    release_held_sections(state, [record, payload]);
    return Some(Err(record::WriteRefused::Allocation));
  };
  finish_held_segment(
    state,
    disk,
    repository,
    (
      (record, record_sec.len()),
      (payload, payload_sec.len()),
      (texts_held, texts_sec.len()),
    ),
  )
}

/// `segment` of a push to `repository` held for its landing ([`HeldSegment`]): its `Record` `written` (by `hg_push`'s
/// record turns over the intake's fork, a turn's steps at a time), its `Payload` its kept revisions' deltas as stock's
/// revlog chunks (`chunks`, made a step at a time; goal 93, main's ruling (b)) and its `Texts` the index naming each
/// revision held as a chunk there, each put whole in the content store, the buffers dropped here; its sequence the repository's
/// next, its owner shard's to allocate (module docs). None where the node holds no store; refused where the chunks are
/// not one a kept revision, or the content store refused a put.
#[cfg(test)]
pub(crate) fn segment_held(
  state: &mut ShardState,
  repository: RepositoryId,
  segment: &PushSegment,
  (written, (chunks, places)): (Vec<u8>, Chunks),
) -> Option<Result<HeldSegment, record::WriteRefused>> {
  let disk = state.vcs_disk.clone()?;
  if places.len() != segment.texts.len() {
    return Some(Err(record::WriteRefused::Allocation));
  }
  let length = |bytes: &[u8]| u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  // Put whole and pin unlanded (the content store cuts it at its windows and names it by the plain
  // BLAKE3 of its bytes, the key the node's store keeps a keyed section under: `SectionKind::keyed`).
  let Some(record) = put_held_section(state, &written) else {
    return Some(Err(record::WriteRefused::Allocation));
  };
  let Some(payload) = put_held_section(state, &chunks) else {
    release_held_sections(state, [record]);
    return Some(Err(record::WriteRefused::Allocation));
  };
  let texts = texts_section(&segment.texts, (payload.0, Some(&places)));
  let Some(texts_held) = put_held_section(state, &texts) else {
    release_held_sections(state, [record, payload]);
    return Some(Err(record::WriteRefused::Allocation));
  };
  finish_held_segment(
    state,
    disk,
    repository,
    (
      (record, length(&written)),
      (payload, length(&chunks)),
      (texts_held, length(&texts)),
    ),
  )
}

/// Counter: a push's object (a segment's `Record` or `Payload`, or its run's segment list) homed in the region at
/// `f + 1` before the segment landed or the entry named the list (ruling R). Format: a counter name in the status report.
pub(crate) const OBJECTS_HOMED: &str = "vcs.hg.push_objects_homed";
/// Counter: a push refused because one of its objects' homing fell short of `f + 1` within its budget (ruling R; A-727's
/// rule: no record names content not durable at its homes). Format: a counter name in the status report.
pub(crate) const HOMED_SHORT: &str = "vcs.hg.push_homed_short";

/// Counter: a push's objects homed beside another of the same push ([`homed_together`]; non-vacuity). Format: a counter
/// name in the status report.
pub(crate) const CONCURRENT_SECTION_HOMES: &str = "vcs.hg.push.concurrent_section_homes";

/// A future run beside others by [`joined`].
type Joining<'a, T> = core::pin::Pin<Box<dyn core::future::Future<Output = T> + 'a>>;

/// Runs `futures` side by side on this task, their outputs in order. None is spawned: dropping this drops them all.
async fn joined<T>(mut futures: Vec<Joining<'_, T>>) -> Vec<T> {
  let mut outputs: Vec<Option<T>> = futures.iter().map(|_| None).collect();
  core::future::poll_fn(move |context| {
    for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
      if output.is_none()
        && let core::task::Poll::Ready(ready) = future.as_mut().poll(context)
      {
        *output = Some(ready);
      }
    }
    if outputs.iter().any(Option::is_none) {
      return core::task::Poll::Pending;
    }
    core::task::Poll::Ready(
      core::mem::take(&mut outputs)
        .into_iter()
        .flatten()
        .collect(),
    )
  })
  .await
}

/// `sources`, objects of one push, homed in the region side by side for `run`'s attempt (ruling R, git's path:
/// `homes::home_in_region` within the fleet's homing budget, each home answering once its image holding it is
/// published): each refusal logged and counted, the first answered. None when the shard's state is gone.
///
/// The attempt names every object before any is homed, so a push dropped here lets go of each at every home that kept it,
/// whichever of them had ended.
///
/// No home's keep is waited for here: each home shard's ticket is kept, and the push waits for them all once before its
/// entry names what they kept ([`tickets_published`]).
async fn homed_together(
  run: &mut Run,
  sources: Vec<HomeSource>,
) -> Option<Result<(), HomeRefused>> {
  let (origin, shards, owner) =
    crate::state::with_state(|state| (state.shard, state.shards.clone(), run.owner(state)))?;
  let owner = match owner {
    Ok(owner) => owner,
    Err(refused) => return Some(Err(refused)),
  };
  let identities: Vec<ContentId> = sources.iter().map(HomeSource::identity).collect();
  for identity in &identities {
    run.attempt.homed(*identity);
  }
  let budget = crate::fleet::homing_budget();
  let shards = shards.as_slice();
  let homings = sources
    .into_iter()
    .zip(run.barriers(identities.len()))
    .map(|(source, barrier)| -> Joining<'_, homes::Homed> {
      Box::pin(homes::home_in_region_deferred(
        origin,
        shards,
        (source, owner),
        budget,
        barrier,
      ))
    })
    .collect();
  let ended = joined(homings).await;
  crate::state::with_state(|state| {
    if ended.len() > 1 {
      state.count(
        CONCURRENT_SECTION_HOMES,
        u64::try_from(ended.len()).unwrap_or(u64::MAX),
      );
    }
    let noted: Vec<Result<(), HomeRefused>> = identities
      .into_iter()
      .zip(ended)
      .map(|(identity, homed)| homing_noted(state, identity, homed.outcome))
      .collect();
    noted.into_iter().collect()
  })
}

/// Counts how the homing of `identity` ended, a shortfall logged: whether it was homed as itself.
fn homing_noted(
  state: &mut ShardState,
  identity: ContentId,
  outcome: Result<ContentId, HomeRefused>,
) -> Result<(), HomeRefused> {
  if outcome == Ok(identity) {
    state.count(OBJECTS_HOMED, 1);
    return Ok(());
  }
  state.count(HOMED_SHORT, 1);
  slates_machine::log_line!(
    "slates-server: partition {}: a Mercurial push's object {identity:?} homed short of f + 1 homes: {outcome:?}",
    state.partition
  );
  Err(outcome.err().unwrap_or(HomeRefused::Unanswered))
}

/// Waits once for every ticket of `barriers`, a push's homings' ([`homed_together`]), to be published at its home
/// (`homes::barrier_published`, each side by side), from shard `origin` of `shards`: whether every one was.
async fn tickets_published(
  (origin, shards): (u16, &[u16]),
  mut barriers: Vec<homes::Barrier>,
) -> bool {
  let budget = crate::fleet::homing_budget();
  let waits = barriers
    .iter_mut()
    .map(|barrier| -> Joining<'_, bool> {
      Box::pin(homes::barrier_published((origin, shards), barrier, budget))
    })
    .collect();
  joined(waits).await.into_iter().all(|published| published)
}

/// One segment-list landing in flight on `slates-store` (`disk.land` executing the single `SLSF`
/// durability barrier and buffered-segment drain concurrently with shard-0 worktree building), the
/// push's one segment landing with it where it was kept back.
/// Dropping before [`finish_list_landed`] forgets the landed sequence whether `disk.land` finishes
/// before or after drop, and releases the list and the segment as they are held: let go as landed,
/// a home would look for them by rows the forgetting drops (another owner's content there with them).
pub(crate) struct PendingListLand {
  /// The node's changeset store (for cancel-safe cleanup when `disk.land` finished before drop).
  disk: StoreHandle,
  /// The repository key (`u128::from_be_bytes`).
  repository: u128,
  /// The segment-list record, held on the origin.
  list: HeldList,
  /// The sequence the register's record names for the list.
  sequence: u64,
  /// The sequence the changeset holding the list lands at: the list's own, or its sole segment's.
  landed_at: u64,
  /// The segment landing with the list and its file revisions.
  sole: Option<(HeldSegment, Vec<FileContents>)>,
  /// Single-slot channel delivering `true` once `disk.land` succeeds (`false` on refusal).
  outcome: slates_rt::sync::ChannelReceiver<bool>,
  /// Whether [`finish_list_landed`] already consumed `outcome`.
  settled: bool,
}

impl Drop for PendingListLand {
  fn drop(&mut self) {
    if self.settled {
      return;
    }
    #[cfg(test)]
    release_list_land(self.landed_at);
    // Forgotten only where `disk.land` wrote it (`true`): refused, no store row exists.
    if let Ok(Some(true)) = self.outcome.try_recv() {
      let disk = self.disk.clone();
      let landed = (self.repository, self.landed_at);
      let forgetting = async move { forgotten(&disk, landed).await };
      if slates_rt::futures::spawn_detached(forgetting).is_err() {
        let _ = crate::state::with_state(|state| state.count(RUN_ROWS_UNFORGOTTEN, 1));
      }
    }
  }
}

/// A run's segment list written and held ([`listed`]), the segment landing with it, and the sections of their changeset.
struct Listed {
  list: HeldList,
  sole: Option<(HeldSegment, Vec<FileContents>)>,
  sections: Vec<(SectionKind, PrehashedSection)>,
}

/// What `run`'s list lands as: its segments', or that of the one kept back, whose sections go before it. Refused, `run`
/// keeps that segment, whose hold its end gives back.
fn listed(state: &mut ShardState, run: &mut Run) -> Result<Listed, ListUnlanded> {
  let window = state.vcs_stores.content().map_or(0, ContentStore::window);
  let written = match run.sole.as_ref() {
    Some(sole) => record::write_segment_list(&[sole.held.entry()]),
    None => record::write_segment_list(&run.entries),
  };
  let written = written.ok_or(ListUnlanded::NoSegment)?;
  let section = PrehashedSection::hash_vec(written, window).ok_or(ListUnlanded::StoreRefused)?;
  let list = HeldList::hold(state, &section).ok_or(ListUnlanded::StoreRefused)?;
  let mut sections = Vec::new();
  let sole = run.sole.take().map(|sole| {
    let SoleSegment {
      held,
      sections: bytes,
      contents,
    } = *sole;
    sections.extend(held.parts(bytes));
    (held, contents)
  });
  sections.push((SectionKind::Record, section));
  Ok(Listed {
    list,
    sole,
    sections,
  })
}

/// Homed segment list written and `disk.land` launched asynchronously onto `slates-store` so
/// shard-0 can build worktrees from retained RAM texts concurrently with the single `SLSF` sync
/// barrier and buffered-segment row drain. Call [`finish_list_landed`] strictly before committing
/// the register entry or querying `slates-store` for rows from this push's buffered segments.
pub(crate) async fn start_list_landed(
  run: &mut Run,
  repository: RepositoryId,
) -> Option<Result<PendingListLand, ListUnlanded>> {
  let Listed {
    list,
    sole,
    sections,
  } = match crate::state::with_state(|state| listed(state, run))? {
    Ok(listed) => listed,
    Err(unlanded) => return Some(Err(unlanded)),
  };
  let parts = match sections_homed(run, sections).await? {
    Ok(parts) => parts,
    Err(refused) => return Some(Err(ListUnlanded::Unhomed(refused))),
  };
  let taken = crate::state::with_state(|state| {
    let disk = state.vcs_disk.clone()?;
    let sequence = state.vcs_stores.next_changeset(repository)?;
    Some((disk, sequence))
  })?;
  let Some((disk, sequence)) = taken else {
    return Some(Err(ListUnlanded::NoStore));
  };
  let landed_at = sole
    .as_ref()
    .map_or(sequence, |(held, _)| held.entry().sequence);
  let repo_u128 = u128::from_be_bytes(repository.bytes);
  let header = Header {
    tool: Tool::Mercurial,
    repository: repo_u128,
    sequence: landed_at,
    judged_over: landed_at.saturating_sub(1),
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  let Ok((out_tx, out_rx)) = slates_rt::sync::channel(1) else {
    return Some(Err(ListUnlanded::StoreRefused));
  };
  #[cfg(test)]
  if TEST_HOLD_LIST_LAND.with(core::cell::Cell::get) {
    TEST_HELD_LIST_LANDS.with(|held| {
      held.borrow_mut().insert(landed_at, None);
    });
  }
  let disk_for_task = disk.clone();
  let spawned = slates_rt::futures::spawn_detached(async move {
    #[cfg(test)]
    parked_for_list_land(landed_at).await;
    let ok = disk_for_task.land(header, parts).await.is_ok();
    // Its push is gone: forgotten where it landed, since no entry will name it.
    if out_tx.try_send(ok).is_err() && ok {
      forgotten(&disk_for_task, (repo_u128, landed_at)).await;
    }
  });
  if spawned.is_err() {
    #[cfg(test)]
    release_list_land(landed_at);
    return Some(Err(ListUnlanded::StoreRefused));
  }
  Some(Ok(PendingListLand {
    disk,
    repository: repo_u128,
    list,
    sequence,
    landed_at,
    sole,
    outcome: out_rx,
    settled: false,
  }))
}

/// Counter: pushes whose segment and segment list landed as one changeset (module docs, "One changeset for a small
/// push"; non-vacuity). Format: a counter name in the status report.
pub(crate) const SINGLE_CHANGESET_INC_PUSHES: &str = "vcs.hg.push.single_changeset_inc_pushes";

/// Awaits `pending`'s changeset: whether it landed, its sequence noted in `run` the moment it has, so a push dropped while
/// its homes' barriers are still awaited forgets it with the run. Nothing is let go yet ([`list_ended`]).
async fn list_settled(run: &mut Run, pending: &mut PendingListLand) -> bool {
  let landed = pending.outcome.recv().await.unwrap_or(false);
  pending.settled = true;
  if landed {
    run.landed_at(pending.landed_at);
  }
  landed
}

/// Ends `pending`'s landing, whether it `landed` here and every home's keep was `homed` durably: both, and its objects are
/// let go where they lie on the store, the segment that landed with the list noted as a segment's landing is; either
/// short, and they are released as they are held. The run's forgetting drops the changeset's rows then, so a home told
/// they landed would look for its windows, another owner's with them, where nothing is.
fn list_ended(
  state: &mut ShardState,
  run: &mut Run,
  pending: &mut PendingListLand,
  (landed, homed): (bool, bool),
) -> Result<(), ListUnlanded> {
  let complete = landed && homed;
  pending.list.given_back(state, complete);
  let sole = pending.sole.take().map(|(mut held, contents)| {
    held.given_back(state, complete);
    (held, contents)
  });
  if !complete {
    return Err(list_short(state, landed, sole.is_some()));
  }
  state.count(LIST_RECORD_BYTES, pending.list.len);
  if let Some((held, contents)) = sole {
    run.revisions_landed(&contents);
    run.entries.push(held.entry());
    count_landed(state, held.section_bytes());
    state.count(SEGMENTS_LANDED, 1);
    state.count(SINGLE_CHANGESET_INC_PUSHES, 1);
    let resident = contents_bytes(state, &contents);
    run.texts_noted(state, (resident, 0));
  }
  Ok(())
}

/// Why a list's landing ended short, counted: refused by the store (with a segment `beside` it, that one too), or landed
/// and its homes' keeps not all durable.
fn list_short(state: &mut ShardState, landed: bool, beside: bool) -> ListUnlanded {
  if landed {
    state.count(HOMED_SHORT, 1);
    return ListUnlanded::Unhomed(HomeRefused::Unanswered);
  }
  if beside {
    state.count(SEGMENTS_UNLANDED, 1);
  }
  ListUnlanded::StoreRefused
}

/// Awaits a [`PendingListLand`] launched by [`start_list_landed`] beside the region homes' durability
/// barriers ([`tickets_published`]): both hold before any register entry may name the run.
pub(crate) async fn finish_list_landed(
  run: &mut Run,
  mut pending: PendingListLand,
) -> Option<Result<(slates_vcs::ContentId, u64, u64), ListUnlanded>> {
  #[cfg(test)]
  release_list_land(pending.landed_at);
  let (origin, shards) = crate::state::with_state(|state| (state.shard, state.shards.clone()))?;
  let listed = (pending.list.identity, pending.list.len, pending.sequence);
  // The one barrier (A-727's rule, group commit per shard): every object the record will name, through its list, durable
  // at every home, each home shard's latest ticket published (this node's each at its shard, a remote home's by one
  // exchange), before the record is written.
  let tickets = core::mem::take(&mut run.tickets);
  let landing: Joining<'_, bool> = Box::pin(list_settled(run, &mut pending));
  let publishing: Joining<'_, bool> =
    Box::pin(tickets_published((origin, shards.as_slice()), tickets));
  let ended = joined(vec![landing, publishing]).await;
  let (landed, homed) = match ended.as_slice() {
    [landed, homed] => (*landed, *homed),
    _ => (false, false),
  };
  let ended =
    crate::state::with_state(|state| list_ended(state, run, &mut pending, (landed, homed)))?;
  Some(ended.map(|()| listed))
}

/// Counter: the bytes of pushes' segment lists landed (ruling R: one homed list a push, 88 bytes a segment). Format: a
/// counter name in the status report.
pub(crate) const LIST_RECORD_BYTES: &str = "vcs.hg.push_list_bytes";

/// Why a push's segment list was not landed ([`start_list_landed`], [`finish_list_landed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ListUnlanded {
  /// No segment landed: nothing to name.
  NoSegment,
  /// Its homing was refused: short of `f + 1` within its budget, or no attempt could begin.
  Unhomed(crate::vcs_store::homes::HomeRefused),
  /// The node holds no changeset store.
  NoStore,
  /// The store refused its landing.
  StoreRefused,
}

/// A segment's payload as stock's revlog chunks and each kept revision's chunk's range in it
/// (`slates_hg::push::chunked`; goal 93, main's ruling (b)).
pub(crate) type Chunks = (Vec<u8>, Vec<core::ops::Range<u64>>);

/// A changeset's `Texts` section: each kept revision's text, base and place in the changeset's payload, named by
/// `payload`, its identity (w-perf's Texts section, A-645 on A-767): where `chunks` names each revision's chunk's range
/// (a push's or an import's segment payload made into chunks, ruling (b)), there, held as a chunk; else its delta's
/// place in the changegroup, raw (a made changeset's payload, the changegroup its record replays).
pub(crate) fn texts_section(
  texts: &[KeptText],
  (payload, chunks): ([u8; 32], Option<&[core::ops::Range<u64>]>),
) -> Vec<u8> {
  let entries: Vec<slates_store::texts::TextEntry> = texts
    .iter()
    .enumerate()
    .map(|(at, kept)| {
      let (place, form) = match chunks.and_then(|chunks| chunks.get(at)) {
        Some(chunk) => (chunk.clone(), slates_store::texts::Form::Chunk),
        None => (kept.place.clone(), slates_store::texts::Form::Raw),
      };
      slates_store::texts::TextEntry {
        path: kept.path.clone(),
        tool_id: kept.node.to_vec(),
        text: kept.identity,
        len: kept.len,
        base: kept.base,
        place: slates_store::texts::Place {
          payload,
          offset: place.start,
          len: place.end.saturating_sub(place.start),
        },
        form,
      }
    })
    .collect();
  slates_store::texts::encode(&entries)
}

#[cfg(test)]
mod tests {
  use slates_db::catalog::RepositoryId;
  use slates_hg::filerev::FileContents;
  use slates_store::log::SectionKind;
  use slates_store::owner::StoreHandle;
  use slates_vcs::{ContentId, ContentStore};

  use super::contents_bytes;
  use crate::vcs_store::homes;

  /// P4 telemetry sibling (matching A-965): do store a multi-window `Form::List` payload (>2x the
  /// shard content window) plus a small metadata block in the shard's `ContentStore` and call
  /// `hg_run::contents_bytes`. Expect `contents_bytes` to equal the full `tree_bytes` across root
  /// list + child windows + block, strictly exceeding the root-only `len_of` sum.
  #[test]
  fn hg_run_contents_bytes_accounts_for_multi_window_list_tree() {
    crate::test_store::run_on_stored_shard(|| async move {
      let owner = slates_db::catalog::Principal::Uid {
        host: slates_db::HostId(0),
        uid: 1234,
      };
      let _repo = crate::test_store::created(
        &owner,
        (
          "hg-run-tree-bytes",
          slates_ipc::protocol::VcsTool::Mercurial,
          slates_ipc::protocol::ObjectFormat::Sha1,
          "branch:default:0",
        ),
      )
      .await;
      let (measured, expected_tree, root_only_len, payload_len) =
        crate::state::with_state(|state| {
          let (bytes_id, block_id, expected_tree, root_only_len, payload_len) =
            crate::vcs_store::within_budget(state, 1 << 22, |stores| {
              let content = stores.content_mut().expect("shard has content store");
              let window = content.window();
              let payload_len = window.saturating_mul(2).saturating_add(137);
              let payload: Vec<u8> = (0..payload_len)
                .map(|i| u8::try_from((i.wrapping_mul(31).wrapping_add(7)) & 0xff).unwrap_or(0))
                .collect();
              let block = b"copy: prev.txt\ncopyrev: 0000000000000000000000000000000000000000\n";
              let bytes_id = content
                .put_object(&payload)
                .expect("admit multi-window payload");
              let block_id = content.put_object(block).expect("admit metadata block");
              let expected_tree = content
                .tree_bytes(&bytes_id)
                .saturating_add(content.tree_bytes(&block_id));
              let root_only_len = content
                .len_of(&bytes_id)
                .unwrap_or(0)
                .saturating_add(content.len_of(&block_id).unwrap_or(0));
              (
                bytes_id,
                block_id,
                expected_tree,
                root_only_len,
                u64::try_from(payload_len).expect("payload_len u64"),
              )
            });
          let entries = [FileContents {
            path: b"big.bin".to_vec(),
            node: [7u8; 20],
            bytes: bytes_id,
            block: Some(block_id),
          }];
          let measured = contents_bytes(state, &entries);
          (measured, expected_tree, root_only_len, payload_len)
        })
        .expect("shard state");

      assert!(
        root_only_len < payload_len,
        "non-vacuity: multi-window Form::List root len_of ({root_only_len}) must be < payload ({payload_len})"
      );
      assert_eq!(
        measured, expected_tree,
        "contents_bytes must sum full tree_bytes across Form::List windows"
      );
      assert!(
        measured >= payload_len,
        "contents_bytes ({measured}) must cover full payload ({payload_len})"
      );
    });
  }

  fn owner() -> slates_db::catalog::Principal {
    slates_db::catalog::Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    }
  }

  async fn created(name: &str) -> RepositoryId {
    let asked = (
      name,
      slates_ipc::protocol::VcsTool::Mercurial,
      slates_ipc::protocol::ObjectFormat::Sha1,
      "branch:default:0",
    );
    crate::test_store::created(&owner(), asked).await.0
  }

  fn on<T>(read: impl FnOnce(&mut crate::state::ShardState) -> T) -> T {
    crate::state::with_state(read).expect("the shard's state")
  }

  fn counted(name: &str) -> u64 {
    on(|state| state.refusals.get(name).copied().unwrap_or(0))
  }

  fn disk() -> StoreHandle {
    on(|state| state.vcs_disk.clone()).expect("a stored daemon")
  }

  /// Runs this shard's tasks until `done`, within [`super::PATIENCE_NS`].
  async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let patience = slates_rt::futures::now_ns() + super::PATIENCE_NS;
    while !done().await {
      assert!(
        slates_rt::futures::now_ns() < patience,
        "never came about: {what}"
      );
      slates_rt::futures::yield_now().await;
    }
  }

  fn section(bytes: Vec<u8>) -> super::PrehashedSection {
    super::PrehashedSection::hash_vec(bytes, 0).expect("a hash")
  }

  /// A small push at its end: its one segment, of `record` and a payload and texts named by it, kept back in a run of
  /// its own.
  struct KeptBack {
    run: super::Run,
    /// The sequence its segment and its list land at.
    sequence: u64,
    /// The list they land with, as the push will write it.
    list: Vec<u8>,
  }

  fn kept_back(repository: RepositoryId, record: &[u8]) -> KeptBack {
    let payload = section([record, b"'s payload"].concat());
    let texts = section(super::texts_section(&[], (payload.identity().0, None)));
    let sections = [section(record.to_vec()), payload, texts];
    let [record, payload, texts] = &sections;
    let held =
      on(|state| super::segment_held_prehashed(state, repository, 0, 0, (record, payload, texts)));
    let held = held.expect("a store").expect("a held segment");
    let entry = held.entry();
    let mut run = super::Run::new(repository);
    run.keep_sole(super::SoleSegment {
      held,
      sections,
      contents: Vec::new(),
    });
    KeptBack {
      run,
      sequence: entry.sequence,
      list: super::record::write_segment_list(&[entry]).expect("a list"),
    }
  }

  async fn landing(run: &mut super::Run, repository: RepositoryId) -> super::PendingListLand {
    match super::start_list_landed(run, repository).await {
      Some(Ok(pending)) => pending,
      refused => panic!(
        "the list's landing did not start: {:?}",
        refused.map(Result::err)
      ),
    }
  }

  /// Whether `repository`'s changeset `sequence` is on the store.
  async fn on_the_store(repository: RepositoryId, sequence: u64) -> bool {
    let rows = disk()
      .changesets(u128::from_be_bytes(repository.bytes), sequence, 1)
      .await;
    rows
      .expect("the store answers")
      .iter()
      .any(|row| row.sequence == sequence)
  }

  /// Bytes no other test makes, their object's home this shard where `here`, else another.
  fn homed(here: bool, what: &str) -> Vec<u8> {
    let (shard, shards) = on(|state| (state.shard, state.shards.clone()));
    (0u32..)
      .map(|at| format!("{what} {at}").into_bytes())
      .find(|bytes| {
        let home = homes::home_of(&shards, &ContentId::of(bytes)).expect("a home");
        (home == shard) == here
      })
      .expect("every shard is some object's home")
  }

  /// A push dropped (its connection ended) once its one changeset has landed, its homes' barriers still awaited. Do: keep
  /// a segment back, land it with its list, settle that landing alone, then drop the run with no entry naming it. Expect:
  /// the changeset on the store once landed, and gone once the run has dropped. Red before the landing was noted as it
  /// was answered: the run knew of no changeset, so nothing forgot it.
  #[test]
  fn a_push_dropped_between_its_landing_and_its_homes_barriers_leaves_no_changeset() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repository = created("hg-dropped-landing").await;
      let KeptBack {
        mut run, sequence, ..
      } = kept_back(repository, b"a record");
      let mut pending = landing(&mut run, repository).await;
      assert!(super::list_settled(&mut run, &mut pending).await);
      assert!(
        on_the_store(repository, sequence).await,
        "the segment and its list landed"
      );

      drop(pending);
      drop(run);
      until("the dropped push's changeset forgotten", async || {
        !on_the_store(repository, sequence).await
      })
      .await;
    });
  }

  /// R1 blocker 1: a home that dies with the bytes it was sent. Do: make this node one of a region of two whose other
  /// member never answers, the shard that would send to it gone, so the bytes of a put are lost with it; land a push's
  /// segment and list, the dead member dropped from the region once their homing has begun. Expect: the push's changeset
  /// landed and the list read back whole from the store by its identity. Red where the list was sent with no copy kept
  /// here: homed, its bytes did not come back, and the push was refused as one the store would not land.
  #[test]
  fn a_segment_list_outlives_a_home_that_died_with_its_bytes() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repository = created("hg-list-dead-home").await;
      let local = on(|state| state.fleet.host());
      let gone = slates_db::HostId(local.0 ^ 1);
      let (shard, shards) = on(|state| (state.shard, state.shards.clone()));
      // The shard a put to another node goes by is the node's first: one that does not run refuses it, bytes and all.
      // This shard has the places after it, as many as make it the home of the empty texts every such segment has.
      let empty = ContentId::of(&super::texts_section(&[], ([0; 32], None)));
      let unreachable = (1..)
        .map(|places| [vec![u16::MAX], vec![shard; places]].concat())
        .find(|shards| homes::home_of(shards, &empty) == Some(shard))
        .expect("a place of this shard's");
      let is_ours =
        |bytes: &[u8]| homes::home_of(&unreachable, &ContentId::of(bytes)) == Some(shard);
      let kept = (0u32..)
        .map(|at| format!("a record {at}"))
        .filter(|record| is_ours(record.as_bytes()))
        .find_map(|record| {
          let kept = kept_back(repository, record.as_bytes());
          let sole = kept.run.sole.as_ref().expect("a segment kept back");
          let homed_here = sole
            .sections
            .iter()
            .all(|section| homes::home_of(&unreachable, &section.identity()) == Some(shard));
          (homed_here && is_ours(&kept.list)).then_some(kept)
        });
      let KeptBack {
        mut run,
        sequence,
        list,
      } = kept.expect("a segment and list homed here");

      let region = on(|state| {
        let quorum = slates_db::register::Quorum { f: 1 };
        let two = slates_cluster::fleet::FleetNode::new(local, quorum, &[gone]);
        state.shards = unreachable.clone();
        core::mem::replace(&mut state.fleet, two)
      });
      let mut started = Box::pin(super::start_list_landed(&mut run, repository));
      let mut waited = false;
      let pending = core::future::poll_fn(|context| {
        let polled = started.as_mut().poll(context);
        if polled.is_pending() && !core::mem::replace(&mut waited, true) {
          on(|state| {
            let left = state.fleet.configuration().clone();
            state.fleet.install_configuration(left, &[local]);
          });
        }
        polled
      })
      .await;
      drop(started);
      on(|state| {
        state.fleet = region;
        state.shards = shards;
      });
      assert!(waited, "the homings waited for the dead home to be dropped");
      let pending = pending
        .expect("the shard's state")
        .map_err(|unlanded| format!("{unlanded:?}"))
        .expect("the list's landing started");
      let (identity, len, _) = super::finish_list_landed(&mut run, pending)
        .await
        .expect("the shard's state")
        .expect("the list landed");
      assert_eq!(identity, ContentId::of(&list));
      assert!(on_the_store(repository, sequence).await);
      assert_eq!(
        crate::vcs_store::keyed_bytes(&disk(), identity.0, len).await,
        Some(list)
      );
      on(|state| run.abandon(state));
    });
  }

  /// How a push ends whose one changeset has landed, or will, with no entry to name it
  /// ([`premature_let_go_does_not_poison_shared_window_on_forget_or_barrier_false`]).
  #[derive(Clone, Copy, Debug)]
  enum EndsUnnamed {
    /// Dropped before the store has landed it.
    DroppedBeforeItLanded,
    /// Dropped once it has, its answer unread.
    DroppedOnceLanded,
    /// A home's keep is never published, so the push is refused.
    BarrierFalse,
  }

  /// Starts `run`'s list landing with test hooks configured for `hold` and `unpublished`.
  async fn start_unnamed_landing(
    run: &mut super::Run,
    repository: RepositoryId,
    hold: bool,
    unpublished: Option<u32>,
  ) -> super::PendingListLand {
    super::TEST_HOLD_LIST_LAND.with(|held| held.set(hold));
    crate::verbs::PUBLICATIONS_LEFT.with(|left| left.set(unpublished));
    let pending = landing(run, repository).await;
    super::TEST_HOLD_LIST_LAND.with(|held| held.set(false));
    pending
  }

  /// Starts `run`'s list landing and waits for its changeset `sequence` to land on the store.
  async fn start_and_land_unnamed(
    run: &mut super::Run,
    repository: RepositoryId,
    sequence: u64,
    unpublished: Option<u32>,
  ) -> super::PendingListLand {
    let pending = start_unnamed_landing(run, repository, false, unpublished).await;
    until("the changeset landed", async || {
      on_the_store(repository, sequence).await
    })
    .await;
    pending
  }

  /// Holds the list landing and drops `pending` and `run` before the store lands the changeset.
  async fn drop_before_it_landed(repository: RepositoryId, kept: KeptBack) {
    let KeptBack { mut run, .. } = kept;
    let pending = start_unnamed_landing(&mut run, repository, true, None).await;
    drop(pending);
    drop(run);
  }

  /// Waits for the store's landing answer and puts it back unread before dropping `pending` and `run`.
  async fn drop_once_landed(repository: RepositoryId, kept: KeptBack) {
    let KeptBack {
      mut run, sequence, ..
    } = kept;
    let mut pending = start_and_land_unnamed(&mut run, repository, sequence, None).await;
    // The store's answer waited for and put back, so it is there unread as the push drops.
    let (answer, unread) = slates_rt::sync::channel(1).expect("a channel");
    let landed = pending.outcome.recv().await.expect("the store's answer");
    assert!(landed);
    assert!(answer.try_send(landed).is_ok());
    pending.outcome = unread;
    drop(pending);
    drop(run);
  }

  /// Finishes a landing whose home keep was never published and abandons `run`.
  async fn end_refused_by_barrier(repository: RepositoryId, kept: KeptBack) {
    let KeptBack {
      mut run, sequence, ..
    } = kept;
    let pending = start_and_land_unnamed(&mut run, repository, sequence, Some(0)).await;
    let finished = super::finish_list_landed(&mut run, pending).await;
    crate::verbs::PUBLICATIONS_LEFT.with(|left| left.set(None));
    assert_eq!(
      finished,
      Some(Err(super::ListUnlanded::Unhomed(
        homes::HomeRefused::Unanswered
      )))
    );
    on(|state| run.abandon(state));
  }

  /// Ends `kept`'s push as `ends` says.
  async fn ended_unnamed(repository: RepositoryId, kept: KeptBack, ends: EndsUnnamed) {
    match ends {
      EndsUnnamed::DroppedBeforeItLanded => drop_before_it_landed(repository, kept).await,
      EndsUnnamed::DroppedOnceLanded => drop_once_landed(repository, kept).await,
      EndsUnnamed::BarrierFalse => end_refused_by_barrier(repository, kept).await,
    }
  }

  /// R1 blocker 3. Do: home a push's record and its list for another repository's records too, then end the push with its
  /// changeset landed and no entry naming it, each way one can end ([`EndsUnnamed`]), and let the shard's let-gos and the
  /// changeset's forgetting run out. Expect: the changeset gone, and both objects still read whole at their homes for the
  /// other owner. Red where the objects were let go as landed before the entry could name them: their homes looked for
  /// the windows in the changeset forgotten, and the other owner's content was lost.
  #[test]
  fn premature_let_go_does_not_poison_shared_window_on_forget_or_barrier_false() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repository = created("hg-shared-window").await;
      let another = slates_cluster::homes::HomeOwner::Record {
        repository: [0x5a; 16],
      };
      let (shard, shards) = on(|state| (state.shard, state.shards.clone()));
      for ends in [
        EndsUnnamed::DroppedBeforeItLanded,
        EndsUnnamed::DroppedOnceLanded,
        EndsUnnamed::BarrierFalse,
      ] {
        let record = format!("{ends:?}").into_bytes();
        let kept = kept_back(repository, &record);
        let (sequence, shared) = (kept.sequence, [record, kept.list.clone()]);
        let forgotten = counted(super::RUN_ROWS_FORGOTTEN);
        for bytes in &shared {
          let source = homes::HomeSource::Bytes(bytes.clone());
          let budget = crate::fleet::homing_budget();
          let homed = homes::home_in_region(shard, &shards, (source, another), budget).await;
          assert_eq!(homed.outcome, Ok(ContentId::of(bytes)), "{ends:?}");
        }

        ended_unnamed(repository, kept, ends).await;
        while on(crate::vcs_store::let_go_turn) {}
        until("the changeset forgotten", async || {
          counted(super::RUN_ROWS_FORGOTTEN) > forgotten
        })
        .await;
        assert!(!on_the_store(repository, sequence).await, "{ends:?}");
        for bytes in shared {
          let budget = crate::fleet::homing_budget();
          let identity = ContentId::of(&bytes);
          let read = homes::read_in_region(shard, &shards, identity, budget).await;
          assert_eq!(read, Some(bytes), "{ends:?}");
        }
      }
    });
  }

  /// R1 P3: a push dropped while its sections are homed side by side. Do: home an object whose home is this shard beside
  /// one whose home is another, and drop the homing after its first step, the first object kept and the second not yet
  /// answered. Expect: the kept one let go at its home with the push, no attempt left to be resolved. Red where a homing
  /// was noted only once every other had ended.
  #[test]
  fn a_push_dropped_while_its_sections_are_homed_lets_go_of_the_ones_kept() {
    on_two_shards(|| async move {
      let repository = created("hg-dropped-homing").await;
      let sections = [true, false].map(|here| section(homed(here, "a section")));
      let [kept, _] = sections.each_ref().map(super::PrehashedSection::identity);
      let held = on(|state| {
        sections
          .each_ref()
          .map(|section| super::HeldList::hold(state, section).expect("held"))
      });
      let mut run = super::Run::new(repository);
      let parts = sections
        .into_iter()
        .map(|section| (SectionKind::Record, section))
        .collect();
      {
        let mut homing = Box::pin(super::sections_homed(&mut run, parts));
        // One step of it, by this task's own waker: its wait for the other shard is timed by the runtime.
        let first = core::future::poll_fn(|context| {
          core::task::Poll::Ready(homing.as_mut().poll(context).is_pending())
        });
        assert!(first.await, "the other shard's keep is not answered yet");
      }
      assert_eq!(homes::region_holds_here(&kept), 1, "kept as it was asked");
      drop(run);
      until("the kept object let go at its home", async || {
        homes::region_holds_here(&kept) == 0
      })
      .await;
      drop(held);
    });
  }

  /// Runs `history` on the first shard of a stored daemon of two.
  fn on_two_shards<F: Future<Output = ()> + 'static>(
    history: impl FnOnce() -> F + Clone + Send + 'static,
  ) {
    let (store, daemon) = crate::test_store::audit_daemon_of_stored(2);
    crate::test_store::run_on_first(&daemon, history, crate::test_store::HISTORY_PATIENCE);
    daemon.stop();
    drop(store);
  }

  /// The bytes this shard's budget has committed now.
  fn committed() -> u64 {
    on(|state| state.store.budget.committed())
  }

  /// `len` bytes zstd cannot shorten.
  fn incompressible(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    bytes
  }

  /// R1 blocker 2. Do: open a keyed section of three and a half slabs and have its digests made, the room for it taken
  /// from the shard's budget; then land a section of that length, reading the budget at every wait. Expect: the slabs'
  /// buffers hold the section once, a slab's rounding apart; its whole length charged while they wait to be written and
  /// given back when their guard goes; and while it lands, less charged for each slab written, none of it early: the
  /// budget read at less than the whole and more than nothing. Red twice: the first slab kept the section's whole buffer
  /// (six slabs' room for three and a half), and the room was given back before the first slab was written.
  #[test]
  fn predigested_slab_capacity_and_budget_hold() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repository = created("hg-slab-room").await;
      let cap = slates_store::digest::predigest_slab_cap().get();
      let bytes = incompressible(cap * 7 / 2);
      let len = u64::try_from(bytes.len()).expect("a length");
      let header = |sequence| super::Header {
        tool: super::Tool::Mercurial,
        repository: u128::from_be_bytes(repository.bytes),
        sequence,
        judged_over: 0,
        grant: 0,
        work: 0,
        time_ns: 0,
        sections: 1,
      };
      let room = || {
        super::ShardBudgetGuard::acquire(super::ParallelReadBudget::Shard, len)
          .expect("room for the slabs")
      };

      let before = committed();
      let mut open = disk().begin(header(40)).await.expect("a landing");
      let context = open
        .section_predigest(SectionKind::Payload, len)
        .await
        .expect("a section");
      let digested = super::digested_slabs(context, bytes.clone(), room()).await;
      let (slabs, charged) = digested.expect("digested").expect("a helper took it");
      assert!(committed() >= before + len, "charged while the slabs live");
      let capacity: usize = slabs
        .into_iter()
        .map(|slab| slab.into_bytes().capacity())
        .sum();
      assert!(
        capacity <= bytes.len() + cap,
        "{capacity} bytes of buffers hold {len} in slabs of {cap}"
      );
      drop(charged);
      assert!(committed() < before + len, "given back with the slabs");
      drop(open);

      let held = (ContentId::of(&bytes), len);
      let before = committed();
      let mut open = disk().begin(header(41)).await.expect("a landing");
      let mut seen = std::collections::BTreeSet::new();
      {
        let payload = (SectionKind::Payload, held);
        let mut landing = Box::pin(super::digested_section(&mut open, payload, bytes));
        core::future::poll_fn(|context| {
          let polled = landing.as_mut().poll(context);
          seen.insert(committed().saturating_sub(before));
          polled
        })
        .await
        .expect("the section landed");
      }
      open.commit_buffered().await.expect("the landing committed");
      let slab = u64::try_from(cap).expect("a length");
      let some = slab / 4..len - slab / 4;
      assert!(
        seen.iter().any(|charged| some.contains(charged)),
        "no wait found the room of some slabs given back and of others held: {seen:?}"
      );
      assert!(committed() < before + len);
    });
  }

  /// A segment's long payload where its digests cannot be made apart (R8: one landing, however many helpers and however
  /// much room). Do: land one with a helper and the room, one with no helper, and one with no room left in the shard's
  /// budget. Expect: each payload read back from the store as it was sent, slabs digested apart for the first alone.
  #[test]
  fn a_segments_long_payload_lands_whole_without_a_helper_or_room() {
    crate::test_store::run_on_stored_shard(|| async move {
      let repository = created("hg-payload-fallbacks").await;
      let mut slabs = Vec::new();
      for fallback in ["none", "no helper", "no room"] {
        let mut bytes = incompressible(super::PIECE_BYTES * 3 + 17);
        bytes.extend_from_slice(fallback.as_bytes());
        let window = on(|state| state.vcs_stores.content().map_or(0, ContentStore::window));
        let payload = super::PrehashedSection::hash_vec(bytes.clone(), window).expect("a hash");
        let texts = section(super::texts_section(&[], (payload.identity().0, None)));
        let sections = [section(fallback.as_bytes().to_vec()), payload, texts];
        let [record, payload, texts] = &sections;
        let mut held = on(|state| {
          super::segment_held_prehashed(state, repository, 0, 0, (record, payload, texts))
        })
        .expect("a store")
        .expect("a held segment");
        let parts = held
          .parts(sections)
          .map(|(kind, section)| (kind, section.into_bytes()))
          .collect();

        let before = counted(super::PREDIGESTED_SEGMENT_SLABS);
        let inline = (fallback == "no helper").then(crate::bulk_pool::TestInlineGuard::disable);
        let header = super::Header {
          sections: 3,
          ..held.header
        };
        let (disk, mut taken) = (disk(), Vec::new());
        let mut landing = Box::pin(held.landed_buffered(&disk, header, Some(parts)));
        let landed = core::future::poll_fn(|context| {
          // Taken again before each step, so nothing let go since the last leaves room.
          if fallback == "no room" {
            on(|state| {
              let all = state.store.admittable();
              taken.extend(state.store.reserve(all));
              while let Ok(room) = state.store.reserve(held.payload.1) {
                taken.push(room);
              }
            });
          }
          landing.as_mut().poll(context)
        })
        .await;
        drop(landing);
        for room in taken {
          on(|state| state.store.budget.release(room));
        }
        drop(inline);
        landed.expect("the segment landed");
        disk.sync().await.expect("the store syncs");
        slabs.push(counted(super::PREDIGESTED_SEGMENT_SLABS) - before);
        let (identity, len) = held.payload;
        let read = crate::vcs_store::keyed_bytes(&disk, identity.0, len).await;
        assert!(read.as_ref() == Some(&bytes), "{fallback}");
        on(|state| held.given_back(state, true));
      }
      assert_eq!(slabs, vec![1, 0, 0]);
    });
  }

  /// Creates one empty Mercurial repo on the current stored shard so `ContentStore` is initialized.
  async fn init_hg_content_store(name: &str) {
    let owner = slates_db::catalog::Principal::Uid {
      host: slates_db::HostId(0),
      uid: 1234,
    };
    let _repo = crate::test_store::created(
      &owner,
      (
        name,
        slates_ipc::protocol::VcsTool::Mercurial,
        slates_ipc::protocol::ObjectFormat::Sha1,
        "branch:default:0",
      ),
    )
    .await;
  }

  /// Stores `payload` as a landed window in the current shard's `ContentStore`.
  fn put_landed_window(payload: &[u8]) -> slates_vcs::ContentId {
    crate::state::with_state(|state| {
      crate::vcs_store::within_budget(state, 1 << 20, |stores| {
        let content = stores.content_mut().expect("shard has content store");
        let id = content.put_object(payload).expect("put window");
        assert!(content.mark_landed(&id));
        id
      })
    })
    .expect("shard state")
  }

  /// Whether `window` is currently `Away` in the current shard's `ContentStore`.
  fn window_is_away(window: &slates_vcs::ContentId) -> bool {
    crate::state::with_state(|state| {
      crate::vcs_store::lent_state(state, |state| {
        state
          .vcs_stores
          .content()
          .is_some_and(|content| content.is_away(window))
      })
    })
    .unwrap_or(false)
  }

  /// W12-A1a R2 P1 Blocker #2 test (a): dropping `drain_queued_tip_evictions` while paused at
  /// `image_resumed().await` resets `evict_task_running = false` via `EvictTaskGuard` so
  /// subsequent enqueues spawn and drain all queued windows cleanly.
  #[test]
  fn tip_residency_dropped_drainer_resets_running_flag_and_subsequent_enqueue_drains() {
    crate::test_store::run_on_stored_shard(|| async move {
      init_hg_content_store("hg-run-drop-guard").await;
      let w1 = put_landed_window(b"tip-evict-drop-guard-window-one");
      let w2 = put_landed_window(b"tip-evict-drop-guard-window-two");

      crate::state::with_state(|state| {
        state.image_encoder.pause_for_held();
        let table = &mut state.vcs_stores.hg_tip_residency;
        assert!(table.enqueue_one(w1, 16));
        table.evict_task_running = true;
      })
      .expect("pause and seed");

      {
        let mut drainer = std::pin::pin!(super::drain_queued_tip_evictions(super::EvictTaskGuard));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(
          drainer.as_mut().poll(&mut cx).is_pending(),
          "non-vacuity: drainer must park at image_resumed().await while image is paused"
        );
      }

      let running_after_drop =
        crate::state::with_state(|state| state.vcs_stores.hg_tip_residency.evict_task_running)
          .expect("state");
      assert!(
        !running_after_drop,
        "EvictTaskGuard drop must reset evict_task_running to false"
      );

      crate::state::with_state(|state| {
        let _ = state.image_encoder.committed(true);
        assert!(state.vcs_stores.hg_tip_residency.enqueue_one(w2, 16));
        super::ensure_tip_eviction_drainer(state);
      })
      .expect("resume and enqueue");

      for _ in 0..64 {
        if window_is_away(&w1) && window_is_away(&w2) {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      assert!(
        window_is_away(&w1) && window_is_away(&w2),
        "subsequent enqueue after drop must drain both w1 and w2"
      );
    });
  }

  /// W12-A1a R2 P1 Blocker #2 test (b): `TipResidency` is owned by `ShardState.vcs_stores` so
  /// `state::take()` removes it cleanly from the shard thread with zero detached `thread_local!`.
  #[test]
  fn tip_residency_drops_cleanly_on_shard_teardown() {
    crate::test_store::run_on_stored_shard(|| async move {
      let fake_repo = slates_db::catalog::RepositoryId { bytes: [0xAB; 16] };
      let fake_win = slates_vcs::ContentId::of(b"shard-1-window");
      crate::state::with_state(|state| {
        state.vcs_stores.hg_tip_residency.replace_repo(
          fake_repo,
          vec![(fake_win, 4096)],
          65536,
          128,
        );
      })
      .expect("seed");
      assert_eq!(super::tip_residency_stats(), (1, 4096, 0));

      let taken = crate::state::take().expect("take shard state");
      assert_eq!(
        super::tip_residency_stats(),
        (0, 0, 0),
        "state::take() must remove TipResidency cleanly off the shard thread"
      );
      crate::state::install(taken);
      assert_eq!(super::tip_residency_stats(), (1, 4096, 0));
    });
  }

  /// W12-A1a R2 P1 Blocker #2 test (c): `evict_queue` deduplicates repeated `ContentId`s,
  /// enforces its derived cap, and `drain_queued_tip_evict_slice` pops strictly one `O(k)` front
  /// slice without disturbing the tail.
  #[test]
  fn tip_residency_evict_queue_pops_ok_per_slice_and_deduplicates() {
    crate::test_store::run_on_stored_shard(|| async move {
      init_hg_content_store("hg-run-ok-slice").await;
      let windows: Vec<slates_vcs::ContentId> = (0_u8..12)
        .map(|idx| {
          let payload = vec![idx.wrapping_add(1); 8192];
          put_landed_window(&payload)
        })
        .collect();

      let (dedup_len, cap_dropped) = crate::state::with_state(|state| {
        let table = &mut state.vcs_stores.hg_tip_residency;
        // Enqueue every window twice (must deduplicate) within cap 12, then probe overflow at cap.
        let mut repeated = windows.clone();
        repeated.extend_from_slice(&windows);
        let dropped_in_cap = table.enqueue_evictions(repeated, windows.len());
        assert_eq!(dropped_in_cap, 0, "deduplicated windows fit within cap");
        let extra = slates_vcs::ContentId::of(b"overflow-past-derived-cap");
        let overflowed = !table.enqueue_one(extra, windows.len());
        assert!(overflowed, "queue must refuse new distinct entry at cap");
        (table.evict_queue.len(), u64::from(overflowed))
      })
      .expect("enqueue");
      assert_eq!(dedup_len, windows.len());
      assert_eq!(cap_dropped, 1);

      // Force copy_slice_bytes to ~16 KiB so one slice pops 2 of the 12 8-KiB windows (k < M).
      let (more_after_first, remaining_after_first, tail_preserved) =
        crate::state::with_state(|state| {
          let prev = state.config.memcpy_bytes_per_second;
          let quantum = state.config.step_quantum_ns().max(1);
          state.config.memcpy_bytes_per_second =
            (16_u64 * 1024).saturating_mul(2_000_000_000) / quantum;
          let more = super::drain_queued_tip_evict_slice(state, super::TEXT_BYTES_LET_GO);
          state.config.memcpy_bytes_per_second = prev;
          let table = &state.vcs_stores.hg_tip_residency;
          let tail_ok = table.evict_queue.back() == windows.last()
            && table.evict_queue.len() == table.evict_queued.len();
          (more, table.evict_queue.len(), tail_ok)
        })
        .expect("drain slice");
      assert!(more_after_first, "tight slice must leave tail queued");
      assert!(
        remaining_after_first > 0 && remaining_after_first < windows.len(),
        "O(k) slice must pop strictly 1..M entries (remaining={remaining_after_first}/{})",
        windows.len()
      );
      assert!(tail_preserved, "queue tail and dedup set must stay intact");
      assert!(window_is_away(&windows[0]), "front window evicted");
      assert!(
        !window_is_away(windows.last().expect("last")),
        "tail window untouched by first O(k) slice"
      );

      // Drain remaining slices cleanly.
      while crate::state::with_state(|state| {
        super::drain_queued_tip_evict_slice(state, super::TEXT_BYTES_LET_GO)
      })
      .unwrap_or(false)
      {}
      assert!(
        windows.iter().all(window_is_away),
        "all queued windows must be evicted after draining"
      );
    });
  }

  /// W12-A1a R2 P1 Blocker #2 test (d): `RtError::TooManyTasks` on a live shard resets
  /// `evict_task_running`, increments `TIP_RESIDENCY_EVICT_SPAWN_REFUSED`, and NEVER runs a
  /// synchronous drain bypassing `image_paused == true`.
  #[test]
  fn tip_residency_too_many_tasks_never_drains_synchronously_when_image_paused() {
    crate::test_store::run_on_stored_shard(|| async move {
      init_hg_content_store("hg-run-too-many-tasks").await;
      let win = put_landed_window(b"tip-evict-too-many-tasks-window");

      let (running, refused, queued) = crate::state::with_state(|state| {
        state.image_encoder.pause_for_held();
        let table = &mut state.vcs_stores.hg_tip_residency;
        assert!(table.enqueue_one(win, 16));
        table.evict_task_running = true;
        super::handle_evict_drainer_spawn(
          state,
          Err(slates_rt::RtError::TooManyTasks { capacity: 1 }),
        );
        let refused = state
          .refusals
          .get(super::TIP_RESIDENCY_EVICT_SPAWN_REFUSED)
          .copied()
          .unwrap_or(0);
        (
          state.vcs_stores.hg_tip_residency.evict_task_running,
          refused,
          state.vcs_stores.hg_tip_residency.evict_queue.len(),
        )
      })
      .expect("simulate TooManyTasks");

      assert!(!running, "TooManyTasks must reset evict_task_running");
      assert_eq!(
        refused, 1,
        "TooManyTasks must bump TIP_RESIDENCY_EVICT_SPAWN_REFUSED"
      );
      assert_eq!(queued, 1, "window must remain queued for retry");
      assert!(
        !window_is_away(&win),
        "TooManyTasks MUST NOT synchronously evict while image_paused == true"
      );

      // Resume image and retry spawning drainer: window drains cleanly.
      crate::state::with_state(|state| {
        let _ = state.image_encoder.committed(true);
        super::ensure_tip_eviction_drainer(state);
      })
      .expect("resume and retry");
      for _ in 0..64 {
        if window_is_away(&win) {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      assert!(
        window_is_away(&win),
        "retrying after image resumes must drain queued window"
      );
    });
  }
}
