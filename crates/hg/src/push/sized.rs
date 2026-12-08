//! A landing's revisions sized where they land (goal 93, cut 2, the kept rendered length; main 01a20182's rulings of
//! 2026-11-27 18:56 and 18:58): each kept revision's chunk length as a stream sends it, kept in the index that takes
//! the revisions' place, so no stream counts its logs before its head.
//!
//! A revision's length is had once, where it lands: a segment's revision held as stock's revlog chunk by its chunk's
//! length ([`chunked`], the chunks made as the segment lands, `chunked`); any other by compressing its delta as a
//! stream would ([`raw`], `crate::index::chunk_len_of`), once, at the landing rather than at every stream.
//!
//! **One sorted run ([`SizedStager`]).** Bulk landings (such as `hg push` of an entire repository history) size
//! hundreds of thousands of revisions across thousands of logs. Inserting each log via `HgIndex::keep_sized` sealed one
//! table per window into dozens of unmerged single-table runs on top of the fork, forcing background compaction and
//! degrading subsequent pushes and clones. [`SizedStager`] validates every log in canonical path order (assigning
//! identical `NUMBER_ROW` numbers and checking contiguity, streamability, and overflow before mutating the index),
//! then streams all fresh `b'S'` sized rows in ascending `(number, rev)` order followed by all fresh `b'X'` log-number
//! rows in ascending key order through one [`SortedRunBuilder`] (A-970), emitting one clean sorted run with a
//! cooperatively pre-warmed `KeyFilter`. Both synchronous [`keep`] and async cooperative `hg_push::land_sliced` drive
//! the same state machine. A changelog delta against another revision than the one before it is kept unstreamable, as
//! the stream's own rule has it (`render`'s `changelog_servable`): its repository serves no stream and the client
//! clones.

use core::ops::Range;
use std::collections::{BTreeMap, VecDeque};

use slates_vcs::index::{SortedRunBuilder, held_bytes_per_row};
use slates_vcs::table::{TABLE_FRAME_BYTES, body_len, row_len};
use slates_vcs::{ContentRefused, ContentStore, IndexRefused, NewRow, TableRefused};

use super::intake::{CHANGELOG_PATH, KeptText, MANIFEST_PATH};
use crate::Node;
use crate::index::{
  ChunkSpan, HgIndex, KeptSnapshot, Log, Placed, PlannedSizedLog, REV_BYTES, Refused,
  SIZED_BODY_BYTES, SIZED_KEY_BYTES, ToSize, chunk_len_of,
};

/// Derived: binary halving so each adaptive clock batch targets half the remaining quantum,
/// converging in O(log N) clock calls without overshooting the turn deadline (A-970).
const QUANTUM_HALF_DIVISOR: u128 = 2;

/// A kept revision's length as a stream sends its chunk, with what its changelog's streamability is judged by: its log
/// (its path, or [`CHANGELOG_PATH`] or [`MANIFEST_PATH`]), its node, its text's identity, and its delta's base's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
  /// Its log.
  pub path: Vec<u8>,
  /// Its node.
  pub node: Node,
  /// Its chunk's length.
  pub len: u32,
  /// Its whole text's identity.
  pub identity: [u8; 32],
  /// The identity of the text its delta rests on; none for a whole.
  pub base: Option<[u8; 32]>,
}

/// What [`keep`] or [`SizedStager`] kept: the revisions newly sized, and the logs it left unsized (an earlier revision
/// of each not sized: a repository replayed and not yet recounted, `render::Recount`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
  /// The revisions newly sized.
  pub sized: u64,
  /// The logs left unsized.
  pub unsized_logs: u64,
}

/// Outcome of one cooperative turn of [`SizedStager::step_turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeStep {
  /// More sizing work remains; yield to the shard and call [`SizedStager::step_turn`] again.
  More,
  /// Every log has been sized and the single sorted run has been attached to the index.
  Done(Kept),
}

/// `texts`, held as chunks at `places` (one a text, in order: a segment's, made as it landed), each sized by its chunk's
/// length; refused [`Refused::Unsizable`] where the places are not one a text.
///
/// # Errors
/// [`Refused::Unsizable`].
pub fn chunked(texts: &[KeptText], places: &[Range<u64>]) -> Result<Vec<Landed>, Refused> {
  if texts.len() != places.len() {
    return Err(Refused::Unsizable { rev: 0 });
  }
  texts
    .iter()
    .zip(places)
    .map(|(kept, place)| {
      let len = place.end.saturating_sub(place.start);
      chunk_len_of(Placed::Chunk(len), 0).map(|len| landed(kept, len))
    })
    .collect()
}

/// `texts`, each delta in `payload` (the changegroup as it arrived) sized as a stream compresses it, once.
///
/// # Errors
/// [`Refused::Unsizable`] where a place is past the payload or the compressor refuses.
pub fn raw(texts: &[KeptText], payload: &[u8]) -> Result<Vec<Landed>, Refused> {
  texts
    .iter()
    .map(|kept| {
      let from = usize::try_from(kept.place.start).map_err(|_| Refused::Unsizable { rev: 0 })?;
      let to = usize::try_from(kept.place.end).map_err(|_| Refused::Unsizable { rev: 0 })?;
      let delta = payload.get(from..to).ok_or(Refused::Unsizable { rev: 0 })?;
      chunk_len_of(Placed::Raw(delta), 0).map(|len| landed(kept, len))
    })
    .collect()
}

/// `kept`'s length `len`, as [`Landed`].
fn landed(kept: &KeptText, len: u32) -> Landed {
  Landed {
    path: kept.path.clone(),
    node: kept.node,
    len,
    identity: kept.identity,
    base: kept.base,
  }
}

/// The log `path` names.
fn log_of(path: &[u8]) -> Log<'_> {
  match path {
    CHANGELOG_PATH => Log::Changelog,
    MANIFEST_PATH => Log::Manifest,
    path => Log::File(path),
  }
}

/// Keeps every revision of `landed` sized in `index` through one [`SortedRunBuilder`] run (module docs):
/// what it kept. A log whose revisions are not one contiguous run (`Refused::SizedOutOfOrder`) or fail
/// validation refuses atomically with nothing written; a log with an earlier revision unsized is left so, counted.
///
/// # Errors
/// [`Refused::SizedOutOfOrder`] where a node is not the log's or the revisions are not one run; the index's refusal.
pub fn keep(
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
) -> Result<Kept, Refused> {
  if landed.is_empty() {
    return Ok(Kept::default());
  }
  let mut stager = SizedStager::new();
  let mut clock = || 0_u64;
  loop {
    match stager.step_turn(index, store, landed, u64::MAX, &mut clock)? {
      SizeStep::More => {}
      SizeStep::Done(kept) => return Ok(kept),
    }
  }
}

/// Changelog revision metadata retained during grouping to evaluate `changelog_streamable`.
#[derive(Clone, Copy, Debug)]
struct ChangelogRev {
  rev: u32,
  len: u32,
  identity: [u8; 32],
  base: Option<[u8; 32]>,
}

/// Compact per-log grouped revisions collected during `Step::Grouping`.
#[derive(Debug)]
enum GroupedLog {
  /// Changelog revisions need `identity` and `base` for streamability validation.
  Changelog(Vec<ChangelogRev>),
  /// Manifest and file revisions need only `(rev, len)`.
  Other(Vec<(u32, u32)>),
}

impl GroupedLog {
  /// Creates an empty bucket matching `path`.
  fn for_path(path: &[u8]) -> Self {
    if path == CHANGELOG_PATH {
      Self::Changelog(Vec::new())
    } else {
      Self::Other(Vec::new())
    }
  }

  /// Appends one resolved `(rev, revision)` entry into this bucket.
  fn push(&mut self, rev: u32, revision: &Landed) {
    match self {
      Self::Changelog(items) => items.push(ChangelogRev {
        rev,
        len: revision.len,
        identity: revision.identity,
        base: revision.base,
      }),
      Self::Other(items) => items.push((rev, revision.len)),
    }
  }

  /// Appends all entries from `other` into `self` when a path reappears non-contiguously.
  fn append(&mut self, other: Self) {
    match (self, other) {
      (Self::Changelog(dst), Self::Changelog(mut src)) => dst.append(&mut src),
      (Self::Other(dst), Self::Other(mut src)) => dst.append(&mut src),
      _ => {}
    }
  }
}

/// Validated fresh sized rows for one log, ready to stream in ascending `(number, rev)` order.
#[derive(Debug)]
struct PlannedLog {
  /// Assigned `NUMBER_ROW` value for this log.
  number: u32,
  /// First revision number absent from the index.
  fresh_from: u32,
  /// Cumulative chunk byte offset at `fresh_from`.
  fresh_start_offset: u64,
  /// Chunk lengths for `fresh_from .. fresh_from + fresh_lengths.len()`.
  fresh_lengths: Vec<u32>,
}

/// Adaptive per-turn clock pacer (matching `slates-git` `staging::TurnPace`, A-970): starts at
/// stride 1 when `deadline <= start` so zero-quantum turns execute strictly one unit, and scales
/// batch sizes from measured elapsed time while resetting on phase transitions.
struct TurnPace {
  deadline: u64,
  transition_cap: u64,
  last_sample: u64,
  stride: usize,
  flush_ns: u64,
  worked: bool,
}

impl TurnPace {
  /// Starts pacing a turn from `start` until `deadline`, seeded with `(initial_stride, flush_ns)`.
  fn new(start: u64, deadline: u64, initial_stride: usize, flush_ns: u64) -> Self {
    let half = u64::try_from(
      u128::from(deadline.saturating_sub(start))
        .checked_div(QUANTUM_HALF_DIVISOR)
        .unwrap_or(0),
    )
    .unwrap_or(u64::MAX);
    Self {
      deadline,
      transition_cap: start.saturating_add(half),
      last_sample: start,
      stride: if deadline <= start {
        1
      } else {
        initial_stride.max(1)
      },
      flush_ns,
      worked: false,
    }
  }

  /// Whether a table flush may begin on the next batch without stacking onto a half-spent turn
  /// or exceeding the remaining quantum based on the last measured flush time. Always `true` on
  /// the first batch of a turn to guarantee strict forward progress.
  fn allow_flush(&self) -> bool {
    !self.worked
      || (self.last_sample < self.transition_cap
        && self.deadline.saturating_sub(self.last_sample) >= self.flush_ns)
  }

  /// Samples `clock`, adapts `stride` / `flush_ns`, and returns `true` when this turn should yield.
  fn check(&mut self, clock: &mut dyn FnMut() -> u64, outcome: BatchOutcome) -> bool {
    self.worked = true;
    if matches!(outcome, BatchOutcome::Transitioned | BatchOutcome::Ended) {
      self.stride = 1;
    }
    if matches!(outcome, BatchOutcome::YieldForFlush) {
      return true;
    }
    let now = clock();
    let elapsed = now.saturating_sub(self.last_sample);
    if matches!(outcome, BatchOutcome::Flushed(_)) {
      self.flush_ns = elapsed;
    }
    if now >= self.deadline {
      return true;
    }
    self.last_sample = now;
    match outcome {
      BatchOutcome::Worked(ran) | BatchOutcome::Flushed(ran) => {
        self.adapt(ran, elapsed, self.deadline.saturating_sub(now));
      }
      BatchOutcome::BeforeFlush(ran) => {
        self.adapt(ran, elapsed, self.deadline.saturating_sub(now));
        return !self.allow_flush();
      }
      BatchOutcome::FilterChunk => {}
      BatchOutcome::Transitioned => return now >= self.transition_cap,
      BatchOutcome::YieldForFlush | BatchOutcome::Ended => return true,
    }
    false
  }

  /// Updates `stride` from the last batch's `(ran, elapsed, remaining)` measurements.
  fn adapt(&mut self, ran: usize, elapsed: u64, remaining: u64) {
    let doubled = self.stride.saturating_add(self.stride).max(1);
    if elapsed == 0 {
      self.stride = doubled;
      return;
    }
    let target = u128::from(remaining)
      .checked_div(QUANTUM_HALF_DIVISOR)
      .unwrap_or(0);
    let ran_u64 = u64::try_from(ran).unwrap_or(u64::MAX);
    let units = u128::from(ran_u64)
      .saturating_mul(target)
      .checked_div(u128::from(elapsed))
      .unwrap_or(1);
    let next = usize::try_from(units).unwrap_or(usize::MAX);
    self.stride = next.clamp(1, doubled);
  }
}

/// Outcome of one in-place paced batch inside [`SizedStager::step_turn`].
enum BatchOutcome {
  /// Executed `usize` units inside the current phase without flushing or transitioning.
  Worked(usize),
  /// Executed `usize` units ending with a table flush so `TurnPace` records its duration.
  Flushed(usize),
  /// Stopped after `usize` units right before a flushing row so `TurnPace` checks remaining quantum.
  BeforeFlush(usize),
  /// Stopped at batch start before a flushing row so the flush begins on a fresh turn.
  YieldForFlush,
  /// Pre-warmed one bounded `store.window()` chunk of table 0's `KeyFilter` while more remain.
  FilterChunk,
  /// Completed a phase transition or final filter-prep chunk.
  Transitioned,
  /// Reached [`Step::Done`] or [`Step::Ended`].
  Ended,
}

/// Decision before pushing a row that may flush `builder`'s active table.
enum PreFlush {
  /// Proceed with `builder.push`.
  Push,
  /// Stop this batch immediately with the given outcome for `TurnPace`.
  Stop(BatchOutcome),
}

/// Enforces cooperative pre-flush yielding and chunked table-0 `KeyFilter` pre-warming before a
/// row that would flush `builder`'s active table (A-970).
fn check_pre_flush(
  store: &ContentStore,
  builder: &mut SortedRunBuilder,
  (key_len, payload_len): (usize, usize),
  (ran, allow_flush): (usize, bool),
) -> Result<PreFlush, Refused> {
  if !builder.will_flush_next(store.window(), key_len, 0, payload_len) {
    return Ok(PreFlush::Push);
  }
  if ran > 0 {
    return Ok(PreFlush::Stop(BatchOutcome::BeforeFlush(ran)));
  }
  if builder.flushed_tables() == 0 && builder.needs_filter_prep(store) {
    let more = builder.prepare_filter_chunk(store, store.window())?;
    let outcome = if more {
      BatchOutcome::FilterChunk
    } else {
      BatchOutcome::Transitioned
    };
    return Ok(PreFlush::Stop(outcome));
  }
  if !allow_flush {
    return Ok(PreFlush::Stop(BatchOutcome::YieldForFlush));
  }
  Ok(PreFlush::Push)
}

/// Accumulated state while validating logs in canonical path order (`Step::Planning`).
#[derive(Debug)]
struct PlanningState {
  remaining: VecDeque<(Vec<u8>, GroupedLog)>,
  planned: Vec<PlannedLog>,
  x_rows: Vec<(Vec<u8>, u32)>,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
  fresh_s_rows: u64,
}

/// Destination for validated fresh `b'S'` and `b'X'` rows, derived from `Index::seal_due`'s
/// exact table-window boundary (`TABLE_FRAME_BYTES + encoded_batch_bytes > store.window()`).
///
/// Multi-table batches (`> store.window()`) stream through one [`SortedRunBuilder`], avoiding
/// dozens of unmerged single-table runs on bulk pushes. Single-window batches (`<= store.window()`,
/// such as small imports or single-commit incremental pushes) write directly into `HgIndex`'s
/// in-memory tail so hot rows stay in RAM with zero extra runs.
#[derive(Debug)]
enum SizedTarget {
  /// Multi-table batch streamed into one sorted run with pre-warmed `KeyFilter`.
  Sorted(Box<SortedRunBuilder>),
  /// Single-window batch written into `HgIndex`'s in-memory tail.
  Tail,
}

impl SizedTarget {
  /// Number of immutable tables already flushed into `ContentStore`.
  #[cfg(test)]
  fn flushed_tables(&self) -> u64 {
    match self {
      Self::Sorted(builder) => builder.flushed_tables(),
      Self::Tail => 0,
    }
  }

  /// Releases any in-flight `SortedRunBuilder` tables and charges from `store`.
  fn abort(self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    match self {
      Self::Sorted(builder) => builder.abort(store),
      Self::Tail => Ok(()),
    }
  }
}

/// Streaming state for Pass 1 (`b'S'` sized rows in ascending `(number, rev)` order).
#[derive(Debug)]
struct SizedRowsState {
  planned: Vec<PlannedLog>,
  s_order: Vec<usize>,
  log_at: usize,
  rev_at: usize,
  offset: u64,
  x_rows: Vec<(Vec<u8>, u32)>,
  target: SizedTarget,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
}

/// Streaming state for Pass 2 (`b'X'` log-number rows in ascending key order).
#[derive(Debug)]
struct NumberRowsState {
  x_rows: Vec<(Vec<u8>, u32)>,
  at: usize,
  target: SizedTarget,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
}

/// Finalization state attaching the finished sorted run or committing the in-memory tail.
#[derive(Debug)]
struct SealingState {
  target: SizedTarget,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
}

/// Explicit state machine for cooperative bulk sizing through one [`SortedRunBuilder`].
#[derive(Debug)]
enum Step {
  /// Resolving revision numbers from `landed` and grouping by path with an active-log fast cursor.
  Grouping {
    at: usize,
    logs: BTreeMap<Vec<u8>, GroupedLog>,
    active: Option<(Vec<u8>, GroupedLog)>,
  },
  /// Validating each grouped log in canonical path order and accumulating `KeptRendered` totals.
  Planning(PlanningState),
  /// Pass 1: streaming fresh `b'S'` rows in ascending `(number, rev)` order into `builder`.
  SizedRows(SizedRowsState),
  /// Pass 2: streaming fresh `b'X'` log-number rows in ascending key order into `builder`.
  NumberRows(NumberRowsState),
  /// Pass 3: pre-warming table 0's `KeyFilter` if needed and calling `builder.finish_into`.
  Sealing(SealingState),
  /// Finished successfully; holds the final [`Kept`] summary.
  Done(Kept),
  /// Aborted or already consumed.
  Ended,
}

/// Cooperative multi-turn bulk sizer backed by one [`SortedRunBuilder`] (module docs).
///
/// Streams all fresh `b'S'` and `b'X'` rows for a landing into one sorted run with pre-warmed
/// `KeyFilter`s under cooperative R9 turn pacing. On any refusal inside [`Self::step_turn`], the
/// in-flight builder is aborted automatically; callers dropping an unfinished stager mid-stream must
/// call [`Self::abort`] to release any flushed tables and charges from `ContentStore`.
#[derive(Debug)]
pub struct SizedStager {
  step: Step,
  stride: usize,
  flush_ns: u64,
}

impl Default for SizedStager {
  fn default() -> Self {
    Self::new()
  }
}

impl SizedStager {
  /// Begins a new bulk sizing run over the caller's `landed` slice.
  pub fn new() -> Self {
    Self {
      step: Step::Grouping {
        at: 0,
        logs: BTreeMap::new(),
        active: None,
      },
      stride: 1,
      flush_ns: 0,
    }
  }

  /// Whether `self` has finished reading the caller's `landed` slice (so async callers may drop
  /// their `Vec<Landed>` immediately to free RAM before table flushes).
  pub fn is_past_grouping(&self) -> bool {
    !matches!(self.step, Step::Grouping { .. })
  }

  /// Number of immutable tables already flushed by the in-flight [`SortedRunBuilder`].
  #[cfg(test)]
  pub(crate) fn flushed_tables(&self) -> u64 {
    match &self.step {
      Step::SizedRows(state) => state.target.flushed_tables(),
      Step::NumberRows(state) => state.target.flushed_tables(),
      Step::Sealing(state) => state.target.flushed_tables(),
      _ => 0,
    }
  }

  /// Advances bulk sizing for one cooperatively paced turn up to `quantum_ns` on `clock`.
  ///
  /// On any `Err`, aborts any in-flight [`SortedRunBuilder`] immediately so `store` and `index`
  /// remain leak-free and consistent.
  ///
  /// # Errors
  /// [`Refused::SizedOutOfOrder`], [`Refused::RenderedOverflow`], [`Refused::LogFull`], or the
  /// shared index's refusal.
  pub fn step_turn(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    landed: &[Landed],
    quantum_ns: u64,
    clock: &mut dyn FnMut() -> u64,
  ) -> Result<SizeStep, Refused> {
    if let Step::Done(kept) = self.step {
      return Ok(SizeStep::Done(kept));
    }
    let start = clock();
    let deadline = start.saturating_add(quantum_ns);
    let mut pace = TurnPace::new(start, deadline, self.stride, self.flush_ns);
    loop {
      let outcome = match self.step_batch(index, store, landed, (pace.stride, pace.allow_flush())) {
        Ok(outcome) => outcome,
        Err(refused) => {
          let _ = self.abort_builder(store);
          return Err(refused);
        }
      };
      let done = pace.check(clock, outcome);
      if let Step::Done(kept) = self.step {
        self.stride = pace.stride;
        self.flush_ns = pace.flush_ns;
        return Ok(SizeStep::Done(kept));
      }
      if done {
        self.stride = pace.stride;
        self.flush_ns = pace.flush_ns;
        return Ok(SizeStep::More);
      }
    }
  }

  /// Releases any tables and budget charges held by an in-flight [`SortedRunBuilder`].
  ///
  /// # Errors
  /// The first [`IndexRefused`] encountered while releasing holds or discharging budget.
  pub fn abort(mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    self.abort_builder(store)
  }

  /// Transitions `self.step` to [`Step::Ended`] and aborts any owned [`SortedRunBuilder`].
  fn abort_builder(&mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    match core::mem::replace(&mut self.step, Step::Ended) {
      Step::SizedRows(state) => state.target.abort(store),
      Step::NumberRows(state) => state.target.abort(store),
      Step::Sealing(state) => state.target.abort(store),
      _ => Ok(()),
    }
  }

  /// Dispatches one paced batch for the active [`Step`].
  fn step_batch(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    landed: &[Landed],
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, Refused> {
    match &mut self.step {
      Step::Grouping { .. } => self.step_grouping(index, store, landed, stride),
      Step::Planning(_) => self.step_planning(index, store, stride),
      Step::SizedRows(_) => self.step_sized_rows(index, store, (stride, allow_flush)),
      Step::NumberRows(_) => self.step_number_rows(index, store, (stride, allow_flush)),
      Step::Sealing(_) => self.step_sealing(index, store, allow_flush),
      Step::Done(_) | Step::Ended => Ok(BatchOutcome::Ended),
    }
  }

  /// Resolves up to `stride` entries of `landed` into per-path buckets; transitions to `Planning`
  /// once all entries are grouped.
  fn step_grouping(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    landed: &[Landed],
    stride: usize,
  ) -> Result<BatchOutcome, Refused> {
    let Step::Grouping { at, logs, active } = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let end = at.saturating_add(stride).min(landed.len());
    let mut ran = 0_usize;
    while *at < end {
      let Some(revision) = landed.get(*at) else {
        break;
      };
      let log = log_of(&revision.path);
      let rev = index
        .rev(store, log, &revision.node)
        .ok_or(Refused::SizedOutOfOrder { rev: 0 })?;
      push_grouped(logs, active, rev, revision);
      *at = at.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    if *at < landed.len() {
      return Ok(BatchOutcome::Worked(ran));
    }
    flush_active_group(logs, active);
    let remaining: VecDeque<(Vec<u8>, GroupedLog)> = core::mem::take(logs).into_iter().collect();
    self.step = Step::Planning(PlanningState {
      remaining,
      planned: Vec::new(),
      x_rows: Vec::new(),
      next_kept: index.kept_snapshot(),
      kept: Kept::default(),
      any_sized: false,
      fresh_s_rows: 0,
    });
    Ok(BatchOutcome::Transitioned)
  }

  /// Validates up to `stride` grouped logs in canonical path order; transitions to `SizedRows`,
  /// `NumberRows`, or `Done` once every log has been planned.
  fn step_planning(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    stride: usize,
  ) -> Result<BatchOutcome, Refused> {
    let Step::Planning(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0_usize;
    while ran < stride {
      let Some((path, grouped)) = state.remaining.pop_front() else {
        break;
      };
      plan_one_log(index, store, state, &path, grouped)?;
      ran = ran.saturating_add(1);
    }
    if !state.remaining.is_empty() {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::Planning(done) = core::mem::replace(&mut self.step, Step::Ended) else {
      return Ok(BatchOutcome::Ended);
    };
    self.step = finish_planning(index, store, done)?;
    Ok(if matches!(self.step, Step::Done(_)) {
      BatchOutcome::Ended
    } else {
      BatchOutcome::Transitioned
    })
  }

  /// Streams up to `stride` fresh `b'S'` rows into the active target with pre-flush pacing and
  /// cooperative table-0 `KeyFilter` pre-warming.
  fn step_sized_rows(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, Refused> {
    let Step::SizedRows(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0_usize;
    while ran < stride {
      let Some(outcome) = push_next_sized_row((index, store), state, (ran, allow_flush))? else {
        break;
      };
      match outcome {
        RowStep::Pushed => ran = ran.saturating_add(1),
        RowStep::Flushed => return Ok(BatchOutcome::Flushed(ran.saturating_add(1))),
        RowStep::Stop(stop) => return Ok(stop),
      }
    }
    if state.log_at < state.s_order.len() {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::SizedRows(done) = core::mem::replace(&mut self.step, Step::Ended) else {
      return Ok(BatchOutcome::Ended);
    };
    self.step = if done.x_rows.is_empty() {
      Step::Sealing(SealingState {
        target: done.target,
        next_kept: done.next_kept,
        kept: done.kept,
        any_sized: done.any_sized,
      })
    } else {
      Step::NumberRows(NumberRowsState {
        x_rows: done.x_rows,
        at: 0,
        target: done.target,
        next_kept: done.next_kept,
        kept: done.kept,
        any_sized: done.any_sized,
      })
    };
    Ok(BatchOutcome::Transitioned)
  }

  /// Streams up to `stride` fresh `b'X'` log-number rows into the active target with pre-flush pacing.
  fn step_number_rows(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, Refused> {
    let Step::NumberRows(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0_usize;
    while ran < stride {
      let Some((key, number)) = state.x_rows.get(state.at) else {
        break;
      };
      let body = number.to_be_bytes();
      match push_target_row(
        &mut state.target,
        (index, store),
        (key, &body),
        (ran, allow_flush),
      )? {
        RowStep::Pushed => {
          state.at = state.at.saturating_add(1);
          ran = ran.saturating_add(1);
        }
        RowStep::Flushed => {
          state.at = state.at.saturating_add(1);
          return Ok(BatchOutcome::Flushed(ran.saturating_add(1)));
        }
        RowStep::Stop(stop) => return Ok(stop),
      }
    }
    if state.at < state.x_rows.len() {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::NumberRows(done) = core::mem::replace(&mut self.step, Step::Ended) else {
      return Ok(BatchOutcome::Ended);
    };
    self.step = Step::Sealing(SealingState {
      target: done.target,
      next_kept: done.next_kept,
      kept: done.kept,
      any_sized: done.any_sized,
    });
    Ok(BatchOutcome::Transitioned)
  }

  /// Pre-warms table 0's `KeyFilter` if needed and attaches the completed sorted run (or seals
  /// and commits the single-window tail) onto `index`.
  fn step_sealing(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    allow_flush: bool,
  ) -> Result<BatchOutcome, Refused> {
    let Step::Sealing(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    match &mut state.target {
      SizedTarget::Sorted(builder) => {
        if builder.flushed_tables() == 0 && builder.needs_filter_prep(store) {
          let more = builder.prepare_filter_chunk(store, store.window())?;
          return Ok(if more {
            BatchOutcome::FilterChunk
          } else {
            BatchOutcome::Transitioned
          });
        }
        if !allow_flush {
          return Ok(BatchOutcome::YieldForFlush);
        }
        index.finish_sorted_sized(store, builder, state.next_kept, state.any_sized)?;
      }
      SizedTarget::Tail => {
        index.finish_tail_sized(store, state.next_kept, state.any_sized);
      }
    }
    let kept = state.kept;
    self.step = Step::Done(kept);
    Ok(BatchOutcome::Ended)
  }
}

/// Outcome of pushing one row in [`push_target_row`] or [`push_next_sized_row`].
enum RowStep {
  Pushed,
  Flushed,
  Stop(BatchOutcome),
}

/// Writes one `(key, payload)` row into `target`, enforcing pre-flush pacing for `Sorted` or
/// inserting into `index`'s in-memory tail for `Tail`.
fn push_target_row(
  target: &mut SizedTarget,
  (index, store): (&mut HgIndex, &mut ContentStore),
  (key, payload): (&[u8], &[u8]),
  (ran, allow_flush): (usize, bool),
) -> Result<RowStep, Refused> {
  match target {
    SizedTarget::Sorted(builder) => {
      if let PreFlush::Stop(stop) = check_pre_flush(
        store,
        builder,
        (key.len(), payload.len()),
        (ran, allow_flush),
      )? {
        return Ok(RowStep::Stop(stop));
      }
      let flushed_before = builder.flushed_tables();
      builder.push(
        store,
        NewRow {
          key,
          contents: &[],
          payload,
        },
      )?;
      Ok(if builder.flushed_tables() > flushed_before {
        RowStep::Flushed
      } else {
        RowStep::Pushed
      })
    }
    SizedTarget::Tail => {
      index.insert_sized_tail_row(store, key, payload)?;
      Ok(RowStep::Pushed)
    }
  }
}

/// Pushes the next `b'S'` row in `state`, advancing `(log_at, rev_at, offset)` only after
/// writing succeeds so pre-flush yields or refusals never skip or duplicate a row.
fn push_next_sized_row(
  (index, store): (&mut HgIndex, &mut ContentStore),
  state: &mut SizedRowsState,
  (ran, allow_flush): (usize, bool),
) -> Result<Option<RowStep>, Refused> {
  let Some(&idx) = state.s_order.get(state.log_at) else {
    return Ok(None);
  };
  let Some(log) = state.planned.get(idx) else {
    return Ok(None);
  };
  let Some(&len) = log.fresh_lengths.get(state.rev_at) else {
    state.log_at = state.log_at.saturating_add(1);
    state.rev_at = 0;
    return push_next_sized_row((index, store), state, (ran, allow_flush));
  };
  if state.rev_at == 0 {
    state.offset = log.fresh_start_offset;
  }
  let rev_offset = u32::try_from(state.rev_at).map_err(|_| Refused::LogFull)?;
  let rev = log.fresh_from.saturating_add(rev_offset);
  let (key, body) = HgIndex::sized_row_bytes(
    log.number,
    rev,
    ChunkSpan {
      offset: state.offset,
      len,
    },
  );
  let step = push_target_row(
    &mut state.target,
    (index, store),
    (&key, &body),
    (ran, allow_flush),
  )?;
  if matches!(step, RowStep::Stop(_)) {
    return Ok(Some(step));
  }
  state.offset = state.offset.saturating_add(u64::from(len));
  state.rev_at = state.rev_at.saturating_add(1);
  if state.rev_at >= log.fresh_lengths.len() {
    state.log_at = state.log_at.saturating_add(1);
    state.rev_at = 0;
  }
  Ok(Some(step))
}

/// Inserts `(rev, revision)` into the active same-path bucket, flushing to `logs` only on path change.
fn push_grouped(
  logs: &mut BTreeMap<Vec<u8>, GroupedLog>,
  active: &mut Option<(Vec<u8>, GroupedLog)>,
  rev: u32,
  revision: &Landed,
) {
  if let Some((path, group)) = active.as_mut()
    && path.as_slice() == revision.path.as_slice()
  {
    group.push(rev, revision);
    return;
  }
  flush_active_group(logs, active);
  let mut group = logs
    .remove(&revision.path)
    .unwrap_or_else(|| GroupedLog::for_path(&revision.path));
  group.push(rev, revision);
  *active = Some((revision.path.clone(), group));
}

/// Flushes the active same-path bucket back into `logs`, preserving any earlier entries for that path.
fn flush_active_group(
  logs: &mut BTreeMap<Vec<u8>, GroupedLog>,
  active: &mut Option<(Vec<u8>, GroupedLog)>,
) {
  let Some((path, group)) = active.take() else {
    return;
  };
  match logs.get_mut(&path) {
    Some(existing) => existing.append(group),
    None => {
      logs.insert(path, group);
    }
  }
}

/// Validates and plans one grouped log in canonical path order, accumulating fresh `b'S'` and `b'X'` work.
fn plan_one_log(
  index: &HgIndex,
  store: &ContentStore,
  state: &mut PlanningState,
  path: &[u8],
  grouped: GroupedLog,
) -> Result<(), Refused> {
  let log = log_of(path);
  let (from, lengths, streamable) = match grouped {
    GroupedLog::Changelog(mut items) => {
      let Some((from, lengths)) = sort_and_check_changelog(&mut items)? else {
        return Ok(());
      };
      let streamable = changelog_streamable(index, store, (from, &items));
      (from, lengths, streamable)
    }
    GroupedLog::Other(mut items) => {
      let Some((from, lengths)) = sort_and_check_other(&mut items)? else {
        return Ok(());
      };
      (from, lengths, true)
    }
  };
  let planned = index.plan_sized_log(
    store,
    &mut state.next_kept,
    log,
    ToSize {
      from,
      lengths: &lengths,
      streamable,
    },
  )?;
  match planned {
    PlannedSizedLog::Unsized => {
      state.kept.unsized_logs = state.kept.unsized_logs.saturating_add(1);
    }
    PlannedSizedLog::Sized {
      number,
      number_key,
      fresh_from,
      fresh_start_offset,
      fresh_skip,
      new,
    } => {
      state.any_sized = true;
      state.kept.sized = state.kept.sized.saturating_add(new);
      if let Some(key) = number_key {
        state.x_rows.push((key, number));
      }
      let fresh_lengths = lengths.get(fresh_skip..).unwrap_or_default().to_vec();
      if !fresh_lengths.is_empty() {
        let count = u64::try_from(fresh_lengths.len()).unwrap_or(u64::MAX);
        state.fresh_s_rows = state.fresh_s_rows.saturating_add(count);
        state.planned.push(PlannedLog {
          number,
          fresh_from,
          fresh_start_offset,
          fresh_lengths,
        });
      }
    }
  }
  Ok(())
}

/// Exact encoded table byte length of `fresh_s_rows` `b'S'` rows plus `x_rows` `b'X'` rows and
/// one table frame, matching `Index::seal_due`'s window check (`slates_vcs::table`).
fn batch_table_bytes(fresh_s_rows: u64, x_rows: &[(Vec<u8>, u32)]) -> usize {
  let s_row = body_len(0, SIZED_BODY_BYTES)
    .and_then(|body| row_len(SIZED_KEY_BYTES, body))
    .unwrap_or(usize::MAX);
  let s_count = usize::try_from(fresh_s_rows).unwrap_or(usize::MAX);
  let mut total = TABLE_FRAME_BYTES.saturating_add(s_count.saturating_mul(s_row));
  for (key, _) in x_rows {
    let x_row = body_len(0, REV_BYTES)
      .and_then(|body| row_len(key.len(), body))
      .unwrap_or(usize::MAX);
    total = total.saturating_add(x_row);
  }
  total
}

/// Exact total in-memory tail budget charge for `fresh_s_rows` `b'S'` rows and `x_rows` `b'X'`
/// rows, validated atomically before entering [`SizedTarget::Tail`].
fn batch_tail_charge(fresh_s_rows: u64, x_rows: &[(Vec<u8>, u32)]) -> Option<u64> {
  let s_charge = held_bytes_per_row(SIZED_KEY_BYTES, 0, SIZED_BODY_BYTES)?;
  let mut need = fresh_s_rows.checked_mul(s_charge)?;
  for (key, _) in x_rows {
    let x_charge = held_bytes_per_row(key.len(), 0, REV_BYTES)?;
    need = need.checked_add(x_charge)?;
  }
  Some(need)
}

/// Chooses [`SizedTarget::Sorted`] when the batch exceeds one table window (preventing unmerged
/// runs), or validates tail budget atomically and chooses [`SizedTarget::Tail`] otherwise.
fn choose_target(
  store: &ContentStore,
  fresh_s_rows: u64,
  x_rows: &[(Vec<u8>, u32)],
  expected_rows: u64,
) -> Result<SizedTarget, Refused> {
  if batch_table_bytes(fresh_s_rows, x_rows) > store.window() {
    return Ok(SizedTarget::Sorted(Box::new(SortedRunBuilder::new(
      expected_rows,
    ))));
  }
  let need =
    batch_tail_charge(fresh_s_rows, x_rows).ok_or(IndexRefused::Table(TableRefused::TooLarge))?;
  let room = store.room();
  if need > room {
    return Err(IndexRefused::Content(ContentRefused::OverBudget { need, room }).into());
  }
  Ok(SizedTarget::Tail)
}

/// Transitions out of `Step::Planning`: orders `b'S'` logs by `number` ascending and `b'X'` rows
/// by encoded key ascending, selecting [`SizedTarget::Sorted`] for multi-table batches or
/// [`SizedTarget::Tail`] for single-window batches.
fn finish_planning(
  index: &mut HgIndex,
  store: &mut ContentStore,
  mut state: PlanningState,
) -> Result<Step, Refused> {
  let x_count = u64::try_from(state.x_rows.len()).unwrap_or(u64::MAX);
  let expected_rows = state.fresh_s_rows.saturating_add(x_count);
  if expected_rows == 0 {
    index.finish_tail_sized(store, state.next_kept, state.any_sized);
    return Ok(Step::Done(state.kept));
  }
  let target = choose_target(store, state.fresh_s_rows, &state.x_rows, expected_rows)?;
  let mut s_order: Vec<usize> = (0..state.planned.len()).collect();
  s_order.sort_unstable_by_key(|&idx| state.planned.get(idx).map_or(u32::MAX, |log| log.number));
  state
    .x_rows
    .sort_unstable_by(|left, right| left.0.cmp(&right.0));
  if s_order.is_empty() {
    return Ok(Step::NumberRows(NumberRowsState {
      x_rows: state.x_rows,
      at: 0,
      target,
      next_kept: state.next_kept,
      kept: state.kept,
      any_sized: state.any_sized,
    }));
  }
  Ok(Step::SizedRows(SizedRowsState {
    planned: state.planned,
    s_order,
    log_at: 0,
    rev_at: 0,
    offset: 0,
    x_rows: state.x_rows,
    target,
    next_kept: state.next_kept,
    kept: state.kept,
    any_sized: state.any_sized,
  }))
}

/// Sorts changelog revisions by number, checks contiguity from `from`, and extracts their lengths.
fn sort_and_check_changelog(
  items: &mut [ChangelogRev],
) -> Result<Option<(u32, Vec<u32>)>, Refused> {
  items.sort_by_key(|item| item.rev);
  let Some(first) = items.first() else {
    return Ok(None);
  };
  let from = first.rev;
  let mut lengths = Vec::with_capacity(items.len());
  for (at, item) in (from..).zip(items.iter()) {
    if at != item.rev {
      return Err(Refused::SizedOutOfOrder { rev: item.rev });
    }
    lengths.push(item.len);
  }
  Ok(Some((from, lengths)))
}

/// Sorts manifest or file revisions by number, checks contiguity from `from`, and extracts lengths.
fn sort_and_check_other(items: &mut [(u32, u32)]) -> Result<Option<(u32, Vec<u32>)>, Refused> {
  items.sort_by_key(|(rev, _)| *rev);
  let Some(&(from, _)) = items.first() else {
    return Ok(None);
  };
  let mut lengths = Vec::with_capacity(items.len());
  for (at, &(rev, len)) in (from..).zip(items.iter()) {
    if at != rev {
      return Err(Refused::SizedOutOfOrder { rev });
    }
    lengths.push(len);
  }
  Ok(Some((from, lengths)))
}

/// Whether a stream can send the changelog's `revisions` (from number `from`) as they are kept: each a whole, or a delta
/// against the text of the revision before it (`render`'s `changelog_servable`; 7.2 writes a new changelog without
/// generaldelta). The revision before the first is read back from the index once, its text's identity hashed.
fn changelog_streamable(
  index: &HgIndex,
  store: &ContentStore,
  (from, revisions): (u32, &[ChangelogRev]),
) -> bool {
  let before = from
    .checked_sub(1)
    .and_then(|rev| index.revision_text(store, Log::Changelog, rev))
    .map(|text| *blake3::hash(&text).as_bytes());
  let mut previous = before;
  revisions.iter().all(|revision| {
    let streamable = revision.base.is_none_or(|base| Some(base) == previous);
    previous = Some(revision.identity);
    streamable
  })
}

#[cfg(test)]
#[path = "sized_tests.rs"]
mod tests;
