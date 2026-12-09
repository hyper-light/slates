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

use slates_vcs::index::{SortedRunBuilder, TAIL_SLOT_BYTES};
use slates_vcs::table::{TABLE_FRAME_BYTES, body_len, row_len};
use slates_vcs::{ContentRefused, ContentStore, IndexRefused, NewRow, TableRefused};

use super::intake::{CHANGELOG_PATH, KeptText, MANIFEST_PATH};
use crate::Node;
use crate::index::{
  BeginSizedLog, ChunkSpan, ExistingSizedScan, HgIndex, KeptSnapshot, Log, NONE,
  PAYLOAD_BODY_BYTES, PAYLOAD_KEY_BYTES, PayloadId, Placed, PlannedSizedLog, REV_BYTES, Refused,
  SIZED_BODY_BYTES, SIZED_KEY_BYTES, SIZED_LOCATOR_BODY_BYTES, SIZED_RAW_LOCATOR_BODY_BYTES,
  SizedLocator, ToSize, chunk_len_of,
};

/// Derived: binary halving so each adaptive clock batch targets half the remaining quantum,
/// converging in O(log N) clock calls without overshooting the turn deadline (A-970).
const QUANTUM_HALF_DIVISOR: u128 = 2;

/// Stored payload locator of a landed revision persisted into 29-byte (chunk) or 33-byte (raw)
/// `b'S'` rows (LR-1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LandedPlace {
  /// BLAKE3 identity of the landed `Payload` section.
  pub payload_id: [u8; 32],
  /// Byte offset of this revision's stored slice within the `Payload` section.
  pub place_offset: u64,
  /// Byte length of this revision's stored slice within the `Payload` section.
  pub place_len: u32,
  /// Whether the stored bytes are already a revlog chunk (`true`) or raw (`false`).
  pub chunk: bool,
}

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
  /// Stored payload locator (29-byte chunked or 33-byte raw) when landed with a payload id
  /// (`None` when sizing without a payload locator).
  pub place: Option<LandedPlace>,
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

/// `texts`, held as chunks at `places` (one a text, in order: a segment's, made as it landed) in
/// the landed payload identified by `payload_id`, each sized by its chunk's length and carrying its
/// stored chunk locator; refused [`Refused::Unsizable`] where the places are not one a text.
///
/// # Errors
/// [`Refused::Unsizable`].
pub fn chunked(
  texts: &[KeptText],
  places: &[Range<u64>],
  payload_id: [u8; 32],
) -> Result<Vec<Landed>, Refused> {
  if texts.len() != places.len() {
    return Err(Refused::Unsizable { rev: 0 });
  }
  texts
    .iter()
    .zip(places)
    .map(|(kept, place)| {
      let len = place.end.saturating_sub(place.start);
      chunk_len_of(Placed::Chunk(len), 0).map(|chunk_len| {
        let located = LandedPlace {
          payload_id,
          place_offset: place.start,
          place_len: chunk_len,
          chunk: true,
        };
        landed(kept, chunk_len, Some(located))
      })
    })
    .collect()
}

/// `texts`, each delta in `payload` (the changegroup as it arrived) sized as a stream compresses
/// it, once, without a persisted payload locator (legacy/fallback callers).
///
/// # Errors
/// [`Refused::Unsizable`] where a place is past the payload or the compressor refuses.
pub fn raw(texts: &[KeptText], payload: &[u8]) -> Result<Vec<Landed>, Refused> {
  raw_with_locator(texts, payload, None)
}

/// Like [`raw`], attaching each revision's raw slice locator inside `payload_id` (`chunk: false`,
/// 33-byte `b'S'` row) so small unsegmented incremental pushes (`push_inc`) also resolve directly
/// from `HgIndex` with zero `Want::Rows` (LR-1).
///
/// # Errors
/// [`Refused::Unsizable`] where a place is past the payload, exceeds `u32::MAX`, or the compressor
/// refuses.
pub fn raw_located(
  texts: &[KeptText],
  payload: &[u8],
  payload_id: [u8; 32],
) -> Result<Vec<Landed>, Refused> {
  raw_with_locator(texts, payload, Some(payload_id))
}

/// Shared implementation of [`raw`] and [`raw_located`].
fn raw_with_locator(
  texts: &[KeptText],
  payload: &[u8],
  payload_id: Option<[u8; 32]>,
) -> Result<Vec<Landed>, Refused> {
  texts
    .iter()
    .map(|kept| {
      let from = usize::try_from(kept.place.start).map_err(|_| Refused::Unsizable { rev: 0 })?;
      let to = usize::try_from(kept.place.end).map_err(|_| Refused::Unsizable { rev: 0 })?;
      let delta = payload.get(from..to).ok_or(Refused::Unsizable { rev: 0 })?;
      let place = match payload_id {
        Some(payload_id) => Some(LandedPlace {
          payload_id,
          place_offset: kept.place.start,
          place_len: u32::try_from(delta.len()).map_err(|_| Refused::Unsizable { rev: 0 })?,
          chunk: false,
        }),
        None => None,
      };
      chunk_len_of(Placed::Raw(delta), 0).map(|len| landed(kept, len, place))
    })
    .collect()
}

/// `kept`'s length `len` and optional stored chunk locator, as [`Landed`].
fn landed(kept: &KeptText, len: u32, place: Option<LandedPlace>) -> Landed {
  Landed {
    path: kept.path.clone(),
    node: kept.node,
    len,
    identity: kept.identity,
    base: kept.base,
    place,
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

/// Per-revision metadata retained during grouping for streamability validation and `SizedLocator`
/// base-revision resolution across changelog, manifest, and file logs.
#[derive(Clone, Copy, Debug)]
struct GroupedRev {
  rev: u32,
  len: u32,
  identity: [u8; 32],
  base: Option<[u8; 32]>,
  place: Option<LandedPlace>,
}

/// Compact per-log grouped revisions collected during `Step::Grouping`.
#[derive(Debug, Default)]
struct GroupedLog {
  items: Vec<GroupedRev>,
}

impl GroupedLog {
  /// Appends one resolved `(rev, revision)` entry into this bucket.
  fn push(&mut self, rev: u32, revision: &Landed) {
    self.items.push(GroupedRev {
      rev,
      len: revision.len,
      identity: revision.identity,
      base: revision.base,
      place: revision.place,
    });
  }

  /// Appends all entries from `other` into `self` when a path reappears non-contiguously.
  fn append(&mut self, mut other: Self) {
    self.items.append(&mut other.items);
  }
}

/// Pre-assigned locator facts before allocating a deduplicated `b'P'` payload index.
#[derive(Clone, Copy, Debug)]
struct PendingLocator {
  place: LandedPlace,
  base_rev: u32,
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
  /// Fresh `(chunk_len, optional SizedLocator)` pairs for `fresh_from ..`.
  fresh_revs: Vec<(u32, Option<SizedLocator>)>,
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
    if matches!(
      outcome,
      BatchOutcome::Transitioned | BatchOutcome::GroupingDone | BatchOutcome::Ended
    ) {
      self.stride = 1;
    }
    if matches!(
      outcome,
      BatchOutcome::YieldForFlush | BatchOutcome::GroupingDone
    ) {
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
      BatchOutcome::YieldForFlush | BatchOutcome::GroupingDone | BatchOutcome::Ended => {
        return true;
      }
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
  /// Completed `Step::Grouping`; yields so callers can drop `landed` and lend `room_needed()`.
  GroupingDone,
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

/// In-progress cooperative span scan for one already-numbered log (`!numbered`) during
/// `Step::Planning` (R9).
#[derive(Debug)]
struct ActiveLogScan {
  path: Vec<u8>,
  lengths: Vec<u32>,
  pending_locators: Vec<Option<PendingLocator>>,
  last_manifest: Option<(u32, PayloadId)>,
  scan: ExistingSizedScan,
}

/// Accumulated state while validating logs in canonical path order (`Step::Planning`).
#[derive(Debug)]
struct PlanningState {
  remaining: VecDeque<(Vec<u8>, GroupedLog)>,
  active_scan: Option<ActiveLogScan>,
  payload_map: BTreeMap<PayloadId, u32>,
  p_rows: Vec<(u32, PayloadId)>,
  planned: Vec<PlannedLog>,
  x_rows: Vec<(Vec<u8>, u32)>,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
  fresh_s_plain: u64,
  fresh_s_chunk_locator: u64,
  fresh_s_raw_locator: u64,
}

/// Exact `ContentStore` tail charge for a zero-content row, matching `Index::tail_cost`
/// (`key_len + body_len(0, payload_len) + TAIL_SLOT_BYTES`).
fn row_tail_charge(key_len: usize, payload_len: usize) -> Option<u64> {
  let body = body_len(0, payload_len)?;
  let bytes = key_len.checked_add(body)?.checked_add(TAIL_SLOT_BYTES)?;
  u64::try_from(bytes).ok()
}

/// Staged single-window `b'S'` + `b'X'` rows buffered across cooperative turns and committed
/// atomically via `HgIndex::insert_sized_tail_batch` in `Step::Sealing`.
///
/// Each staged row charges its exact `tail_cost` to `ContentStore` without mutating `HgIndex`,
/// matching `SortedRunBuilder`'s `buffered_charged` discipline so `abort` or any mid-stream refusal
/// discharges cleanly with zero index mutation.
#[derive(Debug, Default)]
struct TailBatch {
  keys: Vec<u8>,
  payloads: Vec<u8>,
  spans: Vec<(usize, usize)>,
  charged: u64,
}

impl TailBatch {
  /// Reserves flat staging buffers for `expected_rows` staged tail rows.
  fn with_capacity(expected_rows: u64) -> Self {
    let rows = usize::try_from(expected_rows).unwrap_or(0);
    Self {
      keys: Vec::new(),
      payloads: Vec::new(),
      spans: Vec::with_capacity(rows),
      charged: 0,
    }
  }

  /// Stages one `(key, payload)` row and charges its exact `tail_cost` to `store`.
  fn push(&mut self, store: &mut ContentStore, key: &[u8], payload: &[u8]) -> Result<(), Refused> {
    let charge = row_tail_charge(key.len(), payload.len())
      .ok_or(IndexRefused::Table(TableRefused::TooLarge))?;
    store.charge(charge).map_err(IndexRefused::from)?;
    self.keys.extend_from_slice(key);
    self.payloads.extend_from_slice(payload);
    self.spans.push((self.keys.len(), self.payloads.len()));
    self.charged = self.charged.saturating_add(charge);
    Ok(())
  }

  /// Discharges every staged byte from `store` and drops the buffered rows.
  fn abort(mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    let charged = core::mem::take(&mut self.charged);
    if charged > 0 {
      store.discharge(charged)?;
    }
    Ok(())
  }

  /// Discharges staged reservation bytes and commits every staged row atomically into `index`.
  fn commit_into(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    kept: KeptSnapshot,
    any_sized: bool,
  ) -> Result<(), Refused> {
    let mut rows = Vec::with_capacity(self.spans.len());
    let mut key_start = 0_usize;
    let mut payload_start = 0_usize;
    for &(key_end, payload_end) in &self.spans {
      let key = self
        .keys
        .get(key_start..key_end)
        .ok_or(IndexRefused::Table(TableRefused::TooLarge))?;
      let payload = self
        .payloads
        .get(payload_start..payload_end)
        .ok_or(IndexRefused::Table(TableRefused::TooLarge))?;
      rows.push(NewRow {
        key,
        contents: &[],
        payload,
      });
      key_start = key_end;
      payload_start = payload_end;
    }
    let charged = core::mem::take(&mut self.charged);
    if charged > 0 {
      store.discharge(charged).map_err(IndexRefused::from)?;
    }
    index.insert_sized_tail_batch(store, &rows, kept, any_sized)
  }
}

/// Destination for validated fresh `b'S'` and `b'X'` rows, derived from `Index::seal_due`'s
/// exact table-window boundary (`TABLE_FRAME_BYTES + encoded_batch_bytes > store.window()`).
///
/// Multi-table batches (`> store.window()`) stream through one [`SortedRunBuilder`], avoiding
/// dozens of unmerged single-table runs on bulk pushes. Single-window batches (`<= store.window()`,
/// such as small imports or single-commit incremental pushes) stage into [`TailBatch`] and commit
/// atomically into `HgIndex`'s in-memory tail in `Step::Sealing` so hot rows stay in RAM with zero
/// extra runs and zero partial-failure mutation.
#[derive(Debug)]
enum SizedTarget {
  /// Multi-table batch streamed into one sorted run with pre-warmed `KeyFilter`.
  Sorted(Box<SortedRunBuilder>),
  /// Single-window batch staged in memory and committed atomically in `Step::Sealing`.
  Tail(TailBatch),
}

impl SizedTarget {
  /// Number of immutable tables already flushed into `ContentStore`.
  #[cfg(test)]
  fn flushed_tables(&self) -> u64 {
    match self {
      Self::Sorted(builder) => builder.flushed_tables(),
      Self::Tail(_) => 0,
    }
  }

  /// Releases any in-flight tables or staged tail charges from `store`.
  fn abort(self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    match self {
      Self::Sorted(builder) => builder.abort(store),
      Self::Tail(batch) => batch.abort(store),
    }
  }
}

/// Streaming state for Pass 0 (`b'P'` payload-table rows in ascending `payload_idx` order).
#[derive(Debug)]
struct PayloadRowsState {
  p_rows: Vec<(u32, PayloadId)>,
  at: usize,
  planned: Vec<PlannedLog>,
  s_order: Vec<usize>,
  x_rows: Vec<(Vec<u8>, u32)>,
  target: SizedTarget,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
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

/// Finalization state attaching the finished sorted run or committing the staged tail batch.
#[derive(Debug)]
struct SealingState {
  target: SizedTarget,
  next_kept: KeptSnapshot,
  kept: Kept,
  any_sized: bool,
}

/// Explicit state machine for cooperative bulk sizing through one [`SortedRunBuilder`] or atomic
/// single-window [`TailBatch`].
#[derive(Debug)]
enum Step {
  /// Resolving revision numbers from `landed` and grouping by path with an active-log fast cursor.
  Grouping {
    at: usize,
    logs: BTreeMap<Vec<u8>, GroupedLog>,
    active: Option<(Vec<u8>, GroupedLog)>,
    unique_logs: u64,
    path_bytes: u64,
  },
  /// Validating each grouped log in canonical path order and accumulating `KeptRendered` totals.
  Planning(PlanningState),
  /// Pass 0: streaming fresh `b'P'` payload-table rows in ascending `payload_idx` order into `target`.
  PayloadRows(PayloadRowsState),
  /// Pass 1: streaming fresh `b'S'` rows in ascending `(number, rev)` order into `target`.
  SizedRows(SizedRowsState),
  /// Pass 2: streaming fresh `b'X'` log-number rows in ascending key order into `target`.
  NumberRows(NumberRowsState),
  /// Pass 3: pre-warming table 0's `KeyFilter` if needed and committing `target` atomically.
  Sealing(SealingState),
  /// Finished successfully; holds the final [`Kept`] summary.
  Done(Kept),
  /// Aborted or failed; retains the triggering refusal so re-polling never livelocks.
  Ended(Option<Refused>),
}

/// Cooperative multi-turn bulk sizer backed by one [`SortedRunBuilder`] or atomic [`TailBatch`]
/// (module docs).
///
/// Streams all fresh `b'S'` and `b'X'` rows for a landing into one sorted run with pre-warmed
/// `KeyFilter`s (or stages single-window batches for atomic tail insertion) under cooperative R9
/// turn pacing. On any refusal inside [`Self::step_turn`], the in-flight target is aborted
/// automatically; callers dropping an unfinished stager mid-stream must call [`Self::abort`] to
/// release any flushed tables and charges from `ContentStore`.
#[derive(Debug)]
pub struct SizedStager {
  step: Step,
  stride: usize,
  flush_ns: u64,
  room_needed: u64,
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
        unique_logs: 0,
        path_bytes: 0,
      },
      stride: 1,
      flush_ns: 0,
      room_needed: 0,
    }
  }

  /// Whether `self` has finished reading the caller's `landed` slice (so async callers may drop
  /// their `Vec<Landed>` immediately to free RAM before table flushes).
  pub fn is_past_grouping(&self) -> bool {
    !matches!(self.step, Step::Grouping { .. })
  }

  /// Upper-bound `ContentStore` room needed for the remaining sizing work (`0` during read-only
  /// `Grouping`, `Done`, and `Ended`; exact [`HgIndex::sized_charge`] once `Grouping` completes).
  pub fn room_needed(&self) -> u64 {
    self.room_needed
  }

  /// Number of immutable tables already flushed by the in-flight [`SortedRunBuilder`].
  #[cfg(test)]
  pub(crate) fn flushed_tables(&self) -> u64 {
    match &self.step {
      Step::PayloadRows(state) => state.target.flushed_tables(),
      Step::SizedRows(state) => state.target.flushed_tables(),
      Step::NumberRows(state) => state.target.flushed_tables(),
      Step::Sealing(state) => state.target.flushed_tables(),
      _ => 0,
    }
  }

  /// Advances bulk sizing for one cooperatively paced turn up to `quantum_ns` on `clock`.
  ///
  /// On any `Err`, aborts any in-flight target immediately so `store` and `index` remain leak-free
  /// and unchanged; subsequent calls after an `Err` return the saved typed refusal immediately.
  ///
  /// # Errors
  /// [`Refused::SizedOutOfOrder`], [`Refused::RenderedOverflow`], [`Refused::LogFull`],
  /// [`Refused::Unsizable`], or the shared index's refusal.
  pub fn step_turn(
    &mut self,
    index: &mut HgIndex,
    store: &mut ContentStore,
    landed: &[Landed],
    quantum_ns: u64,
    clock: &mut dyn FnMut() -> u64,
  ) -> Result<SizeStep, Refused> {
    match &self.step {
      Step::Done(kept) => return Ok(SizeStep::Done(*kept)),
      Step::Ended(refused) => {
        return Err(refused.clone().unwrap_or(Refused::Unsizable { rev: 0 }));
      }
      _ => {}
    }
    let start = clock();
    let deadline = start.saturating_add(quantum_ns);
    let mut pace = TurnPace::new(start, deadline, self.stride, self.flush_ns);
    loop {
      let outcome = match self.step_batch(index, store, landed, (pace.stride, pace.allow_flush())) {
        Ok(outcome) => outcome,
        Err(refused) => {
          let _ = self.abort_builder(store, Some(refused.clone()));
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

  /// Releases any tables and budget charges held by an in-flight target.
  ///
  /// # Errors
  /// The first [`IndexRefused`] encountered while releasing holds or discharging budget.
  pub fn abort(mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    self.abort_builder(store, None)
  }

  /// Transitions `self.step` to [`Step::Ended`] and aborts any owned target.
  fn abort_builder(
    &mut self,
    store: &mut ContentStore,
    refused: Option<Refused>,
  ) -> Result<(), IndexRefused> {
    self.room_needed = 0;
    match core::mem::replace(&mut self.step, Step::Ended(refused)) {
      Step::PayloadRows(state) => state.target.abort(store),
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
      Step::PayloadRows(_) => self.step_payload_rows(store, (stride, allow_flush)),
      Step::SizedRows(_) => self.step_sized_rows(store, (stride, allow_flush)),
      Step::NumberRows(_) => self.step_number_rows(store, (stride, allow_flush)),
      Step::Sealing(_) => self.step_sealing(index, store, allow_flush),
      Step::Done(_) | Step::Ended(_) => Ok(BatchOutcome::Ended),
    }
  }

  /// Resolves up to `stride` entries of `landed` into per-path buckets; transitions to `Planning`
  /// and computes `self.room_needed` once all entries are grouped, yielding `GroupingDone` so
  /// async callers can drop `landed` and lend `room_needed()` before mutating `store`.
  fn step_grouping(
    &mut self,
    index: &HgIndex,
    store: &ContentStore,
    landed: &[Landed],
    stride: usize,
  ) -> Result<BatchOutcome, Refused> {
    let Step::Grouping {
      at,
      logs,
      active,
      unique_logs,
      path_bytes,
    } = &mut self.step
    else {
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
      push_grouped(logs, active, (unique_logs, path_bytes), rev, revision);
      *at = at.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    if *at < landed.len() {
      return Ok(BatchOutcome::Worked(ran));
    }
    flush_active_group(logs, active);
    let revisions = u64::try_from(*at).unwrap_or(u64::MAX);
    self.room_needed = HgIndex::sized_charge(revisions, (*unique_logs, *path_bytes));
    let remaining: VecDeque<(Vec<u8>, GroupedLog)> = core::mem::take(logs).into_iter().collect();
    self.step = Step::Planning(PlanningState {
      remaining,
      active_scan: None,
      payload_map: BTreeMap::new(),
      p_rows: Vec::new(),
      planned: Vec::new(),
      x_rows: Vec::new(),
      next_kept: index.kept_snapshot(),
      kept: Kept::default(),
      any_sized: false,
      fresh_s_plain: 0,
      fresh_s_chunk_locator: 0,
      fresh_s_raw_locator: 0,
    });
    Ok(BatchOutcome::GroupingDone)
  }

  /// Validates grouped logs in canonical path order, slicing already-numbered log span scans
  /// across `stride` units; transitions to `SizedRows`, `NumberRows`, or `Done` once every log
  /// has been planned.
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
      if state.active_scan.is_some() {
        let budget = stride.saturating_sub(ran);
        ran = ran.saturating_add(advance_active_scan(index, store, state, budget)?);
        continue;
      }
      let Some((path, grouped)) = state.remaining.pop_front() else {
        break;
      };
      start_plan_log(index, store, state, path, grouped)?;
      ran = ran.saturating_add(1);
    }
    if !state.remaining.is_empty() || state.active_scan.is_some() {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::Planning(done) = core::mem::replace(&mut self.step, Step::Ended(None)) else {
      return Ok(BatchOutcome::Ended);
    };
    self.step = finish_planning(index, store, done)?;
    if matches!(self.step, Step::Done(_)) {
      self.room_needed = 0;
      return Ok(BatchOutcome::Ended);
    }
    Ok(BatchOutcome::Transitioned)
  }

  /// Streams up to `stride` fresh `b'P'` payload-table rows in ascending `payload_idx` order.
  fn step_payload_rows(
    &mut self,
    store: &mut ContentStore,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, Refused> {
    let Step::PayloadRows(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0_usize;
    while ran < stride {
      let Some(&(idx, identity)) = state.p_rows.get(state.at) else {
        break;
      };
      let (key, body) = HgIndex::payload_row_bytes(idx, identity);
      match push_target_row(&mut state.target, store, (&key, &body), (ran, allow_flush))? {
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
    if state.at < state.p_rows.len() {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::PayloadRows(done) = core::mem::replace(&mut self.step, Step::Ended(None)) else {
      return Ok(BatchOutcome::Ended);
    };
    self.step = next_after_payloads(done);
    Ok(BatchOutcome::Transitioned)
  }

  /// Streams up to `stride` fresh `b'S'` rows into the active target with pre-flush pacing and
  /// cooperative table-0 `KeyFilter` pre-warming.
  fn step_sized_rows(
    &mut self,
    store: &mut ContentStore,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, Refused> {
    let Step::SizedRows(state) = &mut self.step else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0_usize;
    while ran < stride {
      let Some(outcome) = push_next_sized_row(store, state, (ran, allow_flush))? else {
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
    let Step::SizedRows(done) = core::mem::replace(&mut self.step, Step::Ended(None)) else {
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
      match push_target_row(&mut state.target, store, (key, &body), (ran, allow_flush))? {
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
    let Step::NumberRows(done) = core::mem::replace(&mut self.step, Step::Ended(None)) else {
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

  /// Pre-warms table 0's `KeyFilter` if needed and commits the completed sorted run or staged
  /// single-window tail batch atomically onto `index`.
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
      SizedTarget::Tail(batch) => {
        batch.commit_into(index, store, state.next_kept, state.any_sized)?;
      }
    }
    let kept = state.kept;
    self.room_needed = 0;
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
/// staging into [`TailBatch`] without mutating `HgIndex` for `Tail`.
fn push_target_row(
  target: &mut SizedTarget,
  store: &mut ContentStore,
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
    SizedTarget::Tail(batch) => {
      batch.push(store, key, payload)?;
      Ok(RowStep::Pushed)
    }
  }
}

/// Transitions out of `Step::PayloadRows` into `SizedRows`, `NumberRows`, or `Sealing`.
fn next_after_payloads(done: PayloadRowsState) -> Step {
  if !done.s_order.is_empty() {
    return Step::SizedRows(SizedRowsState {
      planned: done.planned,
      s_order: done.s_order,
      log_at: 0,
      rev_at: 0,
      offset: 0,
      x_rows: done.x_rows,
      target: done.target,
      next_kept: done.next_kept,
      kept: done.kept,
      any_sized: done.any_sized,
    });
  }
  if !done.x_rows.is_empty() {
    return Step::NumberRows(NumberRowsState {
      x_rows: done.x_rows,
      at: 0,
      target: done.target,
      next_kept: done.next_kept,
      kept: done.kept,
      any_sized: done.any_sized,
    });
  }
  Step::Sealing(SealingState {
    target: done.target,
    next_kept: done.next_kept,
    kept: done.kept,
    any_sized: done.any_sized,
  })
}

/// Pushes the next `b'S'` row in `state`, advancing `(log_at, rev_at, offset)` only after
/// writing succeeds so pre-flush yields or refusals never skip or duplicate a row.
fn push_next_sized_row(
  store: &mut ContentStore,
  state: &mut SizedRowsState,
  (ran, allow_flush): (usize, bool),
) -> Result<Option<RowStep>, Refused> {
  let Some(&idx) = state.s_order.get(state.log_at) else {
    return Ok(None);
  };
  let Some(log) = state.planned.get(idx) else {
    return Ok(None);
  };
  let Some(&(len, locator)) = log.fresh_revs.get(state.rev_at) else {
    state.log_at = state.log_at.saturating_add(1);
    state.rev_at = 0;
    return push_next_sized_row(store, state, (ran, allow_flush));
  };
  if state.rev_at == 0 {
    state.offset = log.fresh_start_offset;
  }
  let rev_offset = u32::try_from(state.rev_at).map_err(|_| Refused::LogFull)?;
  let rev = log.fresh_from.saturating_add(rev_offset);
  let span = ChunkSpan {
    offset: state.offset,
    len,
  };
  let step = match locator {
    Some(locator) => {
      let (key, body, body_len) =
        HgIndex::sized_row_bytes_with_locator(log.number, rev, span, locator);
      let slice = body.get(..body_len).unwrap_or(&body);
      push_target_row(&mut state.target, store, (&key, slice), (ran, allow_flush))?
    }
    None => {
      let (key, body) = HgIndex::sized_row_bytes(log.number, rev, span);
      push_target_row(&mut state.target, store, (&key, &body), (ran, allow_flush))?
    }
  };
  if matches!(step, RowStep::Stop(_)) {
    return Ok(Some(step));
  }
  state.offset = state.offset.saturating_add(u64::from(len));
  state.rev_at = state.rev_at.saturating_add(1);
  if state.rev_at >= log.fresh_revs.len() {
    state.log_at = state.log_at.saturating_add(1);
    state.rev_at = 0;
  }
  Ok(Some(step))
}

/// Inserts `(rev, revision)` into the active same-path bucket, tracking `(unique_logs, path_bytes)`
/// in O(1) and flushing to `logs` only on path change.
fn push_grouped(
  logs: &mut BTreeMap<Vec<u8>, GroupedLog>,
  active: &mut Option<(Vec<u8>, GroupedLog)>,
  (unique_logs, path_bytes): (&mut u64, &mut u64),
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
  let mut group = match logs.remove(&revision.path) {
    Some(existing) => existing,
    None => {
      *unique_logs = unique_logs.saturating_add(1);
      *path_bytes =
        path_bytes.saturating_add(u64::try_from(revision.path.len()).unwrap_or(u64::MAX));
      GroupedLog::default()
    }
  };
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

/// Deduplicates `payload_id` inside `state`, assigning a monotonic `b'P'` index on first sight.
fn intern_payload(state: &mut PlanningState, payload_id: [u8; 32]) -> Result<u32, Refused> {
  if let Some(&idx) = state.payload_map.get(&payload_id) {
    return Ok(idx);
  }
  let idx = state.next_kept.alloc_payload()?;
  state.payload_map.insert(payload_id, idx);
  state.p_rows.push((idx, payload_id));
  Ok(idx)
}

/// Records one finalized [`PlannedSizedLog`] into `state`, interning `b'P'` payload indices only
/// for fresh revisions that carry a [`PendingLocator`].
fn record_planned_log(
  state: &mut PlanningState,
  planned: PlannedSizedLog,
  (lengths, pending_locators): (&[u32], &[Option<PendingLocator>]),
  last_manifest: Option<(u32, PayloadId)>,
) -> Result<(), Refused> {
  state.any_sized = true;
  state.kept.sized = state.kept.sized.saturating_add(planned.new);
  if let Some((rev, id)) = last_manifest {
    state.next_kept.set_last_manifest_text(rev, id);
  }
  if let Some(key) = planned.number_key {
    state.x_rows.push((key, planned.number));
  }
  let fresh_lengths = lengths.get(planned.fresh_skip..).unwrap_or_default();
  if fresh_lengths.is_empty() {
    return Ok(());
  }
  let fresh_pending = pending_locators
    .get(planned.fresh_skip..)
    .unwrap_or_default();
  let mut fresh_revs = Vec::with_capacity(fresh_lengths.len());
  for (&len, pending) in fresh_lengths.iter().zip(fresh_pending) {
    let locator = match pending {
      Some(pending) => {
        let payload_idx = intern_payload(state, pending.place.payload_id)?;
        if pending.place.chunk {
          state.fresh_s_chunk_locator = state.fresh_s_chunk_locator.saturating_add(1);
        } else {
          state.fresh_s_raw_locator = state.fresh_s_raw_locator.saturating_add(1);
        }
        Some(SizedLocator {
          payload_idx,
          place_offset: pending.place.place_offset,
          place_len: pending.place.place_len,
          base_rev: pending.base_rev,
          chunk: pending.place.chunk,
        })
      }
      None => {
        state.fresh_s_plain = state.fresh_s_plain.saturating_add(1);
        None
      }
    };
    fresh_revs.push((len, locator));
  }
  state.planned.push(PlannedLog {
    number: planned.number,
    fresh_from: planned.fresh_from,
    fresh_start_offset: planned.fresh_start_offset,
    fresh_revs,
  });
  Ok(())
}

/// Begins planning one grouped log in canonical path order, committing brand-new logs immediately
/// or installing an [`ActiveLogScan`] for cooperative span scanning of already-numbered logs.
fn start_plan_log(
  index: &HgIndex,
  store: &ContentStore,
  state: &mut PlanningState,
  path: Vec<u8>,
  mut grouped: GroupedLog,
) -> Result<(), Refused> {
  let log = log_of(&path);
  let Some((from, lengths)) = sort_and_check_revs(&mut grouped.items)? else {
    return Ok(());
  };
  let streamable = if log == Log::Changelog {
    changelog_streamable(index, store, (from, &grouped.items))
  } else {
    true
  };
  let pending_locators =
    resolve_pending_locators(index, store, &state.next_kept, (log, from, &grouped.items));
  let last_manifest = (log == Log::Manifest)
    .then(|| grouped.items.last().map(|item| (item.rev, item.identity)))
    .flatten();
  match index.begin_sized_log(
    store,
    &mut state.next_kept,
    log,
    ToSize {
      from,
      lengths: &lengths,
      streamable,
    },
  )? {
    BeginSizedLog::Unsized => {
      state.kept.unsized_logs = state.kept.unsized_logs.saturating_add(1);
    }
    BeginSizedLog::Fresh(planned) => {
      record_planned_log(state, planned, (&lengths, &pending_locators), last_manifest)?;
    }
    BeginSizedLog::Existing(scan) => {
      state.active_scan = Some(ActiveLogScan {
        path,
        lengths,
        pending_locators,
        last_manifest,
        scan,
      });
    }
  }
  Ok(())
}

/// Advances the active already-numbered log's span scan by up to `budget` revisions, finalizing
/// its plan once all revisions have been checked.
fn advance_active_scan(
  index: &HgIndex,
  store: &ContentStore,
  state: &mut PlanningState,
  budget: usize,
) -> Result<usize, Refused> {
  let Some(active) = state.active_scan.as_mut() else {
    return Ok(0);
  };
  let scanned = index.scan_sized_spans_chunk(store, &mut active.scan, &active.lengths, budget)?;
  if !active.scan.is_done(active.lengths.len()) {
    return Ok(scanned.max(1));
  }
  let Some(done) = state.active_scan.take() else {
    return Ok(scanned.max(1));
  };
  let log = log_of(&done.path);
  let planned = HgIndex::finish_existing_sized_log(&mut state.next_kept, log, done.scan)?;
  record_planned_log(
    state,
    planned,
    (&done.lengths, &done.pending_locators),
    done.last_manifest,
  )?;
  Ok(scanned.max(1))
}

/// Exact row counts of one sized batch split by `b'S'` payload variant (12B plain, 29B chunk
/// locator, 33B raw locator) so table-window and tail-budget accounting are byte-exact.
#[derive(Clone, Copy, Debug)]
struct SizedBatchCounts {
  p_rows: u64,
  s_plain: u64,
  s_chunk_locator: u64,
  s_raw_locator: u64,
}

/// Exact encoded table byte length of `p_rows`, `b'S'` rows (12B plain + 29B chunk locator + 33B
/// raw locator), and `x_rows` plus one table frame, matching `Index::seal_due`'s window check
/// (`slates_vcs::table`).
fn batch_table_bytes(counts: SizedBatchCounts, x_rows: &[(Vec<u8>, u32)]) -> usize {
  let p_row = body_len(0, PAYLOAD_BODY_BYTES)
    .and_then(|body| row_len(PAYLOAD_KEY_BYTES, body))
    .unwrap_or(usize::MAX);
  let s_plain = body_len(0, SIZED_BODY_BYTES)
    .and_then(|body| row_len(SIZED_KEY_BYTES, body))
    .unwrap_or(usize::MAX);
  let s_chunk_loc = body_len(0, SIZED_LOCATOR_BODY_BYTES)
    .and_then(|body| row_len(SIZED_KEY_BYTES, body))
    .unwrap_or(usize::MAX);
  let s_raw_loc = body_len(0, SIZED_RAW_LOCATOR_BODY_BYTES)
    .and_then(|body| row_len(SIZED_KEY_BYTES, body))
    .unwrap_or(usize::MAX);
  let mut total = TABLE_FRAME_BYTES
    .saturating_add(
      usize::try_from(counts.p_rows)
        .unwrap_or(usize::MAX)
        .saturating_mul(p_row),
    )
    .saturating_add(
      usize::try_from(counts.s_plain)
        .unwrap_or(usize::MAX)
        .saturating_mul(s_plain),
    )
    .saturating_add(
      usize::try_from(counts.s_chunk_locator)
        .unwrap_or(usize::MAX)
        .saturating_mul(s_chunk_loc),
    )
    .saturating_add(
      usize::try_from(counts.s_raw_locator)
        .unwrap_or(usize::MAX)
        .saturating_mul(s_raw_loc),
    );
  for (key, _) in x_rows {
    let x_row = body_len(0, REV_BYTES)
      .and_then(|body| row_len(key.len(), body))
      .unwrap_or(usize::MAX);
    total = total.saturating_add(x_row);
  }
  total
}

/// Exact total in-memory tail budget charge for `p_rows`, `b'S'` rows (12B plain, 29B chunk
/// locator, 33B raw locator), and `x_rows`, matching `Index::tail_cost` byte-for-byte before
/// entering [`SizedTarget::Tail`].
fn batch_tail_charge(counts: SizedBatchCounts, x_rows: &[(Vec<u8>, u32)]) -> Option<u64> {
  let p_charge = row_tail_charge(PAYLOAD_KEY_BYTES, PAYLOAD_BODY_BYTES)?;
  let s_plain = row_tail_charge(SIZED_KEY_BYTES, SIZED_BODY_BYTES)?;
  let s_chunk_loc = row_tail_charge(SIZED_KEY_BYTES, SIZED_LOCATOR_BODY_BYTES)?;
  let s_raw_loc = row_tail_charge(SIZED_KEY_BYTES, SIZED_RAW_LOCATOR_BODY_BYTES)?;
  let mut need = counts
    .p_rows
    .checked_mul(p_charge)?
    .checked_add(counts.s_plain.checked_mul(s_plain)?)?
    .checked_add(counts.s_chunk_locator.checked_mul(s_chunk_loc)?)?
    .checked_add(counts.s_raw_locator.checked_mul(s_raw_loc)?)?;
  for (key, _) in x_rows {
    let x_charge = row_tail_charge(key.len(), REV_BYTES)?;
    need = need.checked_add(x_charge)?;
  }
  Some(need)
}

/// Chooses [`SizedTarget::Sorted`] when the batch exceeds one table window (preventing unmerged
/// runs), or validates tail budget atomically and chooses [`SizedTarget::Tail`] otherwise.
fn choose_target(
  store: &ContentStore,
  row_counts: SizedBatchCounts,
  x_rows: &[(Vec<u8>, u32)],
  expected_rows: u64,
) -> Result<SizedTarget, Refused> {
  if batch_table_bytes(row_counts, x_rows) > store.window() {
    return Ok(SizedTarget::Sorted(Box::new(SortedRunBuilder::new(
      expected_rows,
    ))));
  }
  let need =
    batch_tail_charge(row_counts, x_rows).ok_or(IndexRefused::Table(TableRefused::TooLarge))?;
  let room = store.room();
  if need > room {
    return Err(IndexRefused::Content(ContentRefused::OverBudget { need, room }).into());
  }
  Ok(SizedTarget::Tail(TailBatch::with_capacity(expected_rows)))
}

/// Transitions out of `Step::Planning`: orders `b'P'` rows by ascending `payload_idx`, `b'S'` logs
/// by ascending `number`, and `b'X'` rows by ascending encoded key (`'P' < 'S' < 'X'`).
fn finish_planning(
  index: &mut HgIndex,
  store: &mut ContentStore,
  mut state: PlanningState,
) -> Result<Step, Refused> {
  let p_count = u64::try_from(state.p_rows.len()).unwrap_or(u64::MAX);
  let x_count = u64::try_from(state.x_rows.len()).unwrap_or(u64::MAX);
  let s_count = state
    .fresh_s_plain
    .saturating_add(state.fresh_s_chunk_locator)
    .saturating_add(state.fresh_s_raw_locator);
  let expected_rows = p_count.saturating_add(s_count).saturating_add(x_count);
  if expected_rows == 0 {
    index.insert_sized_tail_batch(store, &[], state.next_kept, state.any_sized)?;
    return Ok(Step::Done(state.kept));
  }
  let counts = SizedBatchCounts {
    p_rows: p_count,
    s_plain: state.fresh_s_plain,
    s_chunk_locator: state.fresh_s_chunk_locator,
    s_raw_locator: state.fresh_s_raw_locator,
  };
  let target = choose_target(store, counts, &state.x_rows, expected_rows)?;
  let mut s_order: Vec<usize> = (0..state.planned.len()).collect();
  s_order.sort_unstable_by_key(|&idx| state.planned.get(idx).map_or(u32::MAX, |log| log.number));
  state
    .x_rows
    .sort_unstable_by(|left, right| left.0.cmp(&right.0));
  if !state.p_rows.is_empty() {
    return Ok(Step::PayloadRows(PayloadRowsState {
      p_rows: state.p_rows,
      at: 0,
      planned: state.planned,
      s_order,
      x_rows: state.x_rows,
      target,
      next_kept: state.next_kept,
      kept: state.kept,
      any_sized: state.any_sized,
    }));
  }
  Ok(next_after_payloads(PayloadRowsState {
    p_rows: Vec::new(),
    at: 0,
    planned: state.planned,
    s_order,
    x_rows: state.x_rows,
    target,
    next_kept: state.next_kept,
    kept: state.kept,
    any_sized: state.any_sized,
  }))
}

/// Sorts grouped revisions by number, checks contiguity from `from`, and extracts their lengths.
fn sort_and_check_revs(items: &mut [GroupedRev]) -> Result<Option<(u32, Vec<u32>)>, Refused> {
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

/// Full-text BLAKE3 identity of existing revision `cand` in `log` when determinable without disk
/// reads (always O(1) for changelog, non-metadata file revisions, whole manifests, and the cached
/// latest manifest text; falls back to resident `revision_text` otherwise).
fn existing_text_identity(
  index: &HgIndex,
  store: &ContentStore,
  kept: &KeptSnapshot,
  log: Log<'_>,
  cand: u32,
) -> Option<[u8; 32]> {
  if log == Log::Changelog {
    return index.changeset(store, cand).map(|row| row.text.0);
  }
  if log == Log::Manifest
    && let Some((last_rev, last_id)) = kept.last_manifest_text()
    && cand == last_rev
  {
    return Some(last_id);
  }
  let row = index.revision(store, log, cand)?;
  if row.base == NONE && row.block.is_none() {
    return Some(row.bytes.0);
  }
  index
    .revision_text(store, log, cand)
    .map(|text| *blake3::hash(&text).as_bytes())
}

/// Shape: three prior revision candidates (`rev - 1`, `p1`, `p2`) probed on incremental pushes.
const PRIOR_CANDIDATE_COUNT: usize = 3;

/// Candidate prior revisions `[rev - 1, p1, p2]` strictly below `rev` to probe on incremental pushes.
fn prior_base_candidates(
  index: &HgIndex,
  store: &ContentStore,
  log: Log<'_>,
  rev: u32,
) -> [u32; PRIOR_CANDIDATE_COUNT] {
  let prev = rev.checked_sub(1).unwrap_or(NONE);
  if log == Log::Changelog {
    return [prev, NONE, NONE];
  }
  let (p1, p2) = index
    .revision(store, log, rev)
    .map_or((NONE, NONE), |row| (row.p1, row.p2));
  [prev, p1, p2]
}

/// Resolves `base_id` to an existing revision `< rev` when sizing an incremental push (`from > 0`).
fn resolve_existing_base_rev(
  index: &HgIndex,
  store: &ContentStore,
  kept: &KeptSnapshot,
  log: Log<'_>,
  (rev, base_id): (u32, PayloadId),
) -> Option<u32> {
  for cand in prior_base_candidates(index, store, log, rev) {
    if cand == NONE || cand >= rev {
      continue;
    }
    if existing_text_identity(index, store, kept, log, cand) == Some(base_id) {
      return Some(cand);
    }
  }
  None
}

/// Resolves [`PendingLocator`] entries for `Log::Changelog`, where non-generaldelta revlog framing
/// requires every delta to reference strictly `rev - 1` (never an earlier revision that happened
/// to hold identical text).
fn resolve_changelog_locators(
  index: &HgIndex,
  store: &ContentStore,
  from: u32,
  items: &[GroupedRev],
) -> Vec<Option<PendingLocator>> {
  let mut prev_id = from
    .checked_sub(1)
    .and_then(|rev| index.changeset(store, rev).map(|row| row.text.0));
  let mut out = Vec::with_capacity(items.len());
  for item in items {
    let base_rev = match item.base {
      None => Some(NONE),
      Some(base_id) if prev_id == Some(base_id) => item.rev.checked_sub(1),
      Some(_) => None,
    };
    prev_id = Some(item.identity);
    let pending = item
      .place
      .zip(base_rev)
      .map(|(place, base_rev)| PendingLocator { place, base_rev });
    out.push(pending);
  }
  out
}

/// Resolves optional [`PendingLocator`] entries for contiguous `items` starting at `from`:
/// `Log::Changelog` checks strictly `rev - 1`; manifest and file logs match `FirstBase`
/// first-revision semantics on `from == 0` and probe `[rev - 1, p1, p2]` + `last_manifest_text` on
/// incremental pushes (`from > 0`).
fn resolve_pending_locators(
  index: &HgIndex,
  store: &ContentStore,
  kept: &KeptSnapshot,
  (log, from, items): (Log<'_>, u32, &[GroupedRev]),
) -> Vec<Option<PendingLocator>> {
  if !items.iter().any(|item| item.place.is_some()) {
    return vec![None; items.len()];
  }
  if log == Log::Changelog {
    return resolve_changelog_locators(index, store, from, items);
  }
  let mut first_by_id: BTreeMap<[u8; 32], u32> = BTreeMap::new();
  let mut out = Vec::with_capacity(items.len());
  for item in items {
    let base_rev = match item.base {
      None => Some(NONE),
      Some(base_id) => first_by_id
        .get(&base_id)
        .copied()
        .filter(|&first| first < item.rev)
        .or_else(|| {
          (from > 0)
            .then(|| resolve_existing_base_rev(index, store, kept, log, (item.rev, base_id)))
            .flatten()
        }),
    };
    first_by_id.entry(item.identity).or_insert(item.rev);
    let pending = item
      .place
      .zip(base_rev)
      .map(|(place, base_rev)| PendingLocator { place, base_rev });
    out.push(pending);
  }
  out
}

/// Whether a stream can send the changelog's `revisions` (from number `from`) as they are kept: each a whole, or a delta
/// against the text of the revision before it (`render`'s `changelog_servable`; 7.2 writes a new changelog without
/// generaldelta). The revision before the first is read back from its changelog row's `ContentId` (plain BLAKE3).
fn changelog_streamable(
  index: &HgIndex,
  store: &ContentStore,
  (from, revisions): (u32, &[GroupedRev]),
) -> bool {
  let before = from
    .checked_sub(1)
    .and_then(|rev| index.changeset(store, rev).map(|row| row.text.0));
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
