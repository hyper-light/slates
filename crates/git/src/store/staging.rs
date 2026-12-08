//! A push sealed and staged a unit at a time (A-722 part 4; main's ruling of 2026-11-20: what a push's landing still ran
//! whole in one step held its shard past the watchdog's window at git/git's size).
//!
//! **What.** [`Repository::stage`]'s work (A-722 part 3), and the seal before it ([`Repository::seal`]), cut into units
//! a turn takes as many of as its quantum allows, one at least: a commit's generation number; a held object checked
//! against the index (new, or held already); a new object given its position; pass 1 streaming each new object's `b'o'`
//! row in ascending id order into a [`SortedRunBuilder`]; pass 2 streaming each new object's `b'p'` row in ascending
//! position order by kind; and finalizing the last partial table into the fork ([`Step::Sealing`]). The positions are
//! A-639's, by type and then id, given without sorting the push: the new objects are met in their ids' order and
//! counted by type first, so each type's run starts where the types before it end and each object takes its type's next
//! position.
//!
//! **Pacing.** Within one turn, units of a step run in place in adaptive batches sized from the measured clock rate so
//! the shard clock is sampled O(log N) times per turn rather than once per object, while `quantum.ns == 0` still runs
//! strictly one unit per turn and every phase or kind transition resets the batch stride to one.
//!
//! **One layout.** Because every object in `fresh` is absent from the fork, every assigned position is at least `base`,
//! and `b'o' < b'p'`, streaming object rows then position rows directly through [`SortedRunBuilder`] flushes full tables
//! in exact key order and produces tables, fences, key filters, holds, and charges byte-for-byte identical to inserting
//! all rows into the fork's tail and calling `seal_all`: a push staged in many turns or in one ([`Repository::stage`])
//! leaves the same tables, so a store made again from the log is the live one.
//!
//! **Given back.** A staging refused gives back its fork and sorted-run builder; one abandoned before its end is given
//! back by [`Staging::abandon`].

use slates_vcs::index::SortedRunBuilder;
use slates_vcs::{ContentId, ContentStore, Index, NewRow};

use super::super::hook_view::Quantum;
use super::super::learn::Clock;
use super::super::naming::kind_of;
use super::super::push::{PackEntry, Push, Staged, StoredAt};
use super::super::rows;
use super::{GenerationMap, ObjectIdBuildHasher, PositionMap, Repository, StoreRefused};
use crate::object_name::{Kind, ObjectId};

/// Derived: binary halving so each adaptive clock batch targets half the remaining quantum,
/// converging in O(log N) clock calls without overshooting the turn deadline.
const QUANTUM_HALF_DIVISOR: u128 = 2;

/// Format: git's four object kinds (`Commit`, `Tree`, `Blob`, `Tag`).
const KIND_COUNT: usize = 4;

/// Format: every staged git object writes one `b'o'` object row and one `b'p'` position row.
const ROWS_PER_OBJECT: u64 = 2;

/// Returns the immediate lexicographic predecessor of `id` in `id.format()` so
/// `Push::placed_after(predecessor_id(id).as_ref())` seeks directly to `id` in O(log N) without
/// linearly scanning prior duplicate entries, or `None` for the all-zero id (`Bound::Unbounded`).
fn predecessor_id(id: ObjectId) -> Option<ObjectId> {
  let format = id.format();
  let raw_len = format.raw_len();
  let mut bytes = [0u8; crate::object_name::MAX_RAW_LEN];
  let slice = bytes.get_mut(..raw_len)?;
  slice.copy_from_slice(id.as_bytes());
  for byte in slice.iter_mut().rev() {
    if *byte > 0 {
      *byte = byte.saturating_sub(1);
      return ObjectId::from_bytes(format, slice);
    }
    *byte = u8::MAX;
  }
  None
}

/// Compact staging record for one new object: its id, type, and assigned position (48 bytes vs
/// 144 bytes previously, saving ~40.7 MiB on 424k-object pushes). Full storage metadata (`content`,
/// `len`, and pack `(offset, raw_len, crc, base)`) stays on [`Push`] and streams in lockstep during
/// [`Step::Rows`].
#[derive(Clone, Copy, Debug)]
struct FreshItem {
  id: ObjectId,
  kind: Kind,
  position: u64,
}

/// A new object's entry in the pack it lies in, as staging meets it (A-864): where it begins, its raw length, the CRC32
/// of its raw bytes, and a delta's base by name, its position given once the rows are written.
type InPackFresh = (u64, u64, u32, Option<ObjectId>);

/// Per-kind counters or cursors in `Kind`'s canonical order (`Commit`, `Tree`, `Blob`, `Tag`),
/// avoiding `BTreeMap<Kind, u64>` lookups on the per-object staging path.
#[derive(Clone, Copy, Debug, Default)]
struct KindSlots {
  commit: u64,
  tree: u64,
  blob: u64,
  tag: u64,
}

impl KindSlots {
  /// Returns a mutable reference to `kind`'s slot.
  fn slot_mut(&mut self, kind: Kind) -> &mut u64 {
    match kind {
      Kind::Commit => &mut self.commit,
      Kind::Tree => &mut self.tree,
      Kind::Blob => &mut self.blob,
      Kind::Tag => &mut self.tag,
    }
  }

  /// Increments `kind`'s count by one.
  fn add(&mut self, kind: Kind) {
    let slot = self.slot_mut(kind);
    *slot = slot.saturating_add(1);
  }

  /// Returns the four `(Kind, value)` pairs in `Kind`'s derived ascending order.
  fn ordered(self) -> [(Kind, u64); KIND_COUNT] {
    [
      (Kind::Commit, self.commit),
      (Kind::Tree, self.tree),
      (Kind::Blob, self.blob),
      (Kind::Tag, self.tag),
    ]
  }
}

/// Adaptive per-turn clock pacer: starts at stride 1 so `quantum.ns == 0` executes strictly one
/// unit, and scales batch sizes from measured elapsed time while resetting on phase transitions.
struct TurnPace {
  deadline: u64,
  transition_cap: u64,
  last_sample: u64,
  stride: usize,
  flush_ns: u64,
  worked: bool,
}

impl TurnPace {
  /// Starts pacing a turn from `start` until `deadline`, seeded with `(initial_stride, flush_ns)`
  /// (`stride = 1` when `deadline <= start` so zero-quantum turns execute strictly one unit).
  fn new(start: u64, deadline: u64, initial_stride: usize, flush_ns: u64) -> TurnPace {
    let half = u64::try_from(
      u128::from(deadline.saturating_sub(start))
        .checked_div(QUANTUM_HALF_DIVISOR)
        .unwrap_or(0),
    )
    .unwrap_or(u64::MAX);
    TurnPace {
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

  /// Whether a table flush may start on the next batch without stacking onto an already
  /// half-spent turn or exceeding the remaining quantum based on the last measured flush time.
  /// Always `true` before the first batch of a turn so every turn makes strict forward progress
  /// (including `quantum.ns == 0`).
  fn allow_flush(&self) -> bool {
    !self.worked
      || (self.last_sample < self.transition_cap
        && self.deadline.saturating_sub(self.last_sample) >= self.flush_ns)
  }

  /// Samples `clock`, updates `stride` (and `flush_ns` after a table flush), and returns `true`
  /// once the turn's deadline has been met (or a phase/kind/pre-flush boundary arrives without
  /// enough remaining quantum to absorb the next step).
  fn check(&mut self, clock: &mut dyn Clock, outcome: BatchOutcome) -> bool {
    self.worked = true;
    if matches!(outcome, BatchOutcome::Transitioned | BatchOutcome::Ended) {
      self.stride = 1;
    }
    if matches!(outcome, BatchOutcome::YieldForFlush) {
      return true;
    }
    let now = clock.now_ns();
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

  /// Updates `stride` from the last batch's `ran` count, `elapsed` ns, and `remaining` ns.
  fn adapt(&mut self, ran: usize, elapsed: u64, remaining: u64) {
    let doubled = self.stride.saturating_add(self.stride).max(1);
    if elapsed == 0 {
      self.stride = doubled;
      return;
    }
    let target = u128::from(remaining)
      .checked_div(QUANTUM_HALF_DIVISOR)
      .unwrap_or(0);
    let units = u128::from(crate::to_u64(ran))
      .saturating_mul(target)
      .checked_div(u128::from(elapsed))
      .unwrap_or(1);
    let next = usize::try_from(units).unwrap_or(usize::MAX);
    self.stride = next.clamp(1, doubled);
  }
}

/// Outcome of one in-place step batch.
enum BatchOutcome {
  /// Executed `usize` units inside the current phase without transitioning or flushing.
  Worked(usize),
  /// Executed `usize` units ending with a table flush so `TurnPace` records its measured duration.
  Flushed(usize),
  /// Executed `usize` units and stopped before a flushing row so `TurnPace` checks the clock
  /// (yielding unless enough quantum remains for the flush).
  BeforeFlush(usize),
  /// Stopped before a flushing row at batch start because insufficient quantum remains on this
  /// turn; yields immediately so the flush starts on a fresh turn.
  YieldForFlush,
  /// Pre-warmed one bounded chunk (`store.window()` bytes) of table 0's [`KeyFilter`] while more
  /// chunks remain; preserves `stride` and yields once the turn deadline is reached.
  FilterChunk,
  /// Executed one phase-transition, kind-transition, seal/pack/fork, or final filter-prep unit.
  Transitioned,
  /// Staging reached [`Step::Ended`].
  Ended,
}

/// Action to take before pushing a row that would flush `builder`'s active table.
enum PreFlush {
  /// Proceed with pushing the row (which will flush the active table).
  Push,
  /// Stop this batch immediately and return this outcome to `TurnPace`.
  Stop(BatchOutcome),
}

/// Enforces bounded flush pacing and cooperative table-0 [`KeyFilter`] pre-warming before a row
/// that would flush `builder`'s active table.
fn check_pre_flush(
  store: &ContentStore,
  builder: &mut SortedRunBuilder,
  (key_len, contents_len, payload_len): (usize, usize, usize),
  (ran, allow_flush): (usize, bool),
) -> Result<PreFlush, StoreRefused> {
  if !builder.will_flush_next(store.window(), key_len, contents_len, payload_len) {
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

/// A push's seal and stage under way (module docs).
#[derive(Debug)]
pub struct Staging {
  /// What comes next.
  step: Step,
  /// Learned adaptive batch stride persisted across consecutive turns in the same phase
  /// (`TurnPace::new` forces `stride = 1` unconditionally when `quantum.ns == 0` via
  /// `deadline <= start`, and `TurnPace::check` resets `stride = 1` on every phase and kind
  /// transition).
  stride: usize,
  /// Measured elapsed nanoseconds of the most recent table flush, used by `TurnPace::allow_flush`
  /// so a flush never starts with less remaining quantum than the observed flush cost.
  flush_ns: u64,
}

/// Outcome of inspecting one slot in [`Step::PositionRows`].
enum SlotStep {
  /// Inspected one slot without completing the active kind.
  Advanced,
  /// Completed the active kind (`emitted >= need` or `scan_at >= fresh.len()`).
  KindDone,
  /// Stopped before pushing a flushing `b'p'` row so `TurnPace` checks the clock or pre-warms
  /// table 0's [`KeyFilter`].
  Stop(BatchOutcome),
}

/// Streaming cursor walking `fresh` in ascending `(kind, position)` order without sorting or
/// allocating an auxiliary position array.
#[derive(Clone, Copy, Debug, Default)]
struct PositionCursor {
  kind_at: usize,
  scan_at: usize,
  emitted: u64,
}

impl PositionCursor {
  /// Advances `self` to the beginning of the next kind run.
  fn next_kind(&mut self) {
    self.kind_at = self.kind_at.saturating_add(1);
    self.scan_at = 0;
    self.emitted = 0;
  }

  /// Inspects the single slot at `self.scan_at` for `target_kind`, checking pre-flush pacing and
  /// emitting its `b'p'` row before advancing `self` so a pre-flush yield or `OverBudget` refusal
  /// leaves `self` untouched with zero skipped or duplicated rows.
  fn step_slot(
    &mut self,
    store: &mut ContentStore,
    builder: &mut SortedRunBuilder,
    fresh: &[FreshItem],
    (target_kind, need): (Kind, u64),
    (ran, allow_flush): (usize, bool),
  ) -> Result<SlotStep, StoreRefused> {
    if self.emitted >= need {
      return Ok(SlotStep::KindDone);
    }
    let Some(&item) = fresh.get(self.scan_at) else {
      return Ok(SlotStep::KindDone);
    };
    let next_emitted = if item.kind == target_kind {
      let key = rows::position_key(item.position);
      let payload = item.id.as_bytes();
      if let PreFlush::Stop(outcome) = check_pre_flush(
        store,
        builder,
        (key.len(), 0, payload.len()),
        (ran, allow_flush),
      )? {
        return Ok(SlotStep::Stop(outcome));
      }
      builder.push(
        store,
        NewRow {
          key: &key,
          contents: &[],
          payload,
        },
      )?;
      self.emitted.saturating_add(1)
    } else {
      self.emitted
    };
    self.scan_at = self.scan_at.saturating_add(1);
    self.emitted = next_emitted;
    if self.emitted >= need || self.scan_at >= fresh.len() {
      Ok(SlotStep::KindDone)
    } else {
      Ok(SlotStep::Advanced)
    }
  }
}

/// A staging's step.
#[derive(Debug)]
enum Step {
  /// Each commit's generation number, a commit a unit.
  Generations {
    /// The push's commits.
    ids: Vec<ObjectId>,
    /// The next to number.
    next: usize,
    /// The numbers so far.
    done: GenerationMap,
    /// Reused iterative DFS stack across commits.
    stack: Vec<(ObjectId, bool)>,
  },
  /// The push's pack, put in the content store as one content as it arrived, finished (A-722's record v4: each
  /// object's row names where it lies there, never a second copy inflated); none for a push whose pack brought no
  /// object, or whose pack is finished already (a stage made again).
  Packing,
  /// The fork the rows are written into made, and the next position read: what the staging is current against. A
  /// landing after it moves the index's rows or its next position, so the commit stages the push again (A-722 part
  /// 4b's race, found by reading after the 100-push run: a fork made at the rows' step met rows another push landed
  /// meanwhile).
  Forking,
  /// Each held object checked against the index, an object a unit.
  Fresh {
    /// The fork, made as the staging began.
    fork: Index,
    /// The next position as the fork was made.
    base: u64,
    /// The last object checked.
    after: Option<ObjectId>,
    /// The new objects, in their ids' order.
    fresh: Vec<FreshItem>,
    /// The new objects of each type.
    kinds: KindSlots,
  },
  /// Each new object given its position, an object a unit.
  Positions {
    /// The fork.
    fork: Index,
    /// The next position as the fork was made.
    base: u64,
    /// The new objects.
    fresh: Vec<FreshItem>,
    /// The next one to place.
    at: usize,
    /// Each type's next position.
    next_of: KindSlots,
    /// The positions given.
    positions: PositionMap,
  },
  /// Pass 1: each new object's `b'o'` row streamed in ascending id order into `builder`.
  Rows {
    /// The next position as the fork was made.
    base: u64,
    /// The runs of positions given each type (`Staged::kinds`).
    kinds: Vec<(u64, u64, Kind)>,
    /// The new objects, in strictly ascending id order.
    fresh: Vec<FreshItem>,
    /// The next object row to stream.
    at: usize,
    /// The positions given.
    positions: PositionMap,
    /// The fork awaiting the completed sorted run.
    fork: Index,
    /// Streaming sorted-run builder flushing full tables directly to the store.
    builder: SortedRunBuilder,
    /// Reused row-payload scratch buffer avoiding per-object `Vec<u8>` allocations.
    payload_buf: Vec<u8>,
    /// Reused commit-parent position buffer avoiding per-commit `Vec<u64>` allocations.
    parents_buf: Vec<u64>,
  },
  /// Pass 2: each new object's `b'p'` row streamed in ascending position order (by `kinds`) into
  /// `builder`.
  PositionRows {
    /// The next position as the fork was made.
    base: u64,
    /// The runs of positions given each type (`Staged::kinds`).
    kinds: Vec<(u64, u64, Kind)>,
    /// The new objects, in ascending position order within each kind.
    fresh: Vec<FreshItem>,
    /// Next `(kind, scan, emitted)` position cursor.
    cursor: PositionCursor,
    /// The positions given.
    positions: PositionMap,
    /// The fork awaiting the completed sorted run.
    fork: Index,
    /// Streaming sorted-run builder continuing from pass 1.
    builder: SortedRunBuilder,
  },
  /// Flushes the builder's final partial table into `fork` and publishes [`Staged`].
  Sealing {
    /// The next position as the fork was made.
    base: u64,
    /// The runs of positions given each type.
    kinds: Vec<(u64, u64, Kind)>,
    /// The positions given.
    positions: PositionMap,
    /// The fork receiving the completed run.
    fork: Index,
    /// Streaming sorted-run builder holding at most one final partial table.
    builder: SortedRunBuilder,
  },
  /// Staged, or given back.
  Ended,
}

/// A clock that never moves: a staging run to its end in one call ([`Repository::stage`]).
pub(super) struct Unbounded;

impl Clock for Unbounded {
  fn now_ns(&mut self) -> u64 {
    0
  }
}

impl Staging {
  /// Gives back what a staging ended before its end holds: its fork.
  pub fn abandon(mut self, store: &mut ContentStore) -> Result<(), StoreRefused> {
    abandon_step(&mut self.step, store)
  }

  /// Whether the staging has ended.
  pub fn is_ended(&self) -> bool {
    matches!(self.step, Step::Ended)
  }

  /// Transient staging buffer bytes retained by `Step::Generations` or `fresh` (zero once in
  /// `Step::Sealing` or `Step::Ended`; used by memory-bound tests).
  #[cfg(test)]
  pub(crate) fn transient_bytes(&self) -> u64 {
    match &self.step {
      Step::Generations {
        ids, done, stack, ..
      } => crate::to_u64(ids.capacity())
        .saturating_mul(crate::to_u64(core::mem::size_of::<ObjectId>()))
        .saturating_add(
          crate::to_u64(done.capacity())
            .saturating_mul(crate::to_u64(core::mem::size_of::<(ObjectId, u64)>())),
        )
        .saturating_add(
          crate::to_u64(stack.capacity())
            .saturating_mul(crate::to_u64(core::mem::size_of::<(ObjectId, bool)>())),
        ),
      Step::Fresh { fresh, .. }
      | Step::Positions { fresh, .. }
      | Step::Rows { fresh, .. }
      | Step::PositionRows { fresh, .. } => crate::to_u64(fresh.capacity())
        .saturating_mul(crate::to_u64(core::mem::size_of::<FreshItem>())),
      Step::Packing | Step::Forking | Step::Sealing { .. } | Step::Ended => 0,
    }
  }

  /// Whether staging is currently in [`Step::Sealing`] (for eager-drop tests).
  #[cfg(test)]
  pub(crate) fn is_sealing(&self) -> bool {
    matches!(self.step, Step::Sealing { .. })
  }
}

/// Shape: byte size of [`FreshItem`] exposed for memory-budget unit tests.
#[cfg(test)]
pub(crate) const FRESH_ITEM_SIZE: usize = core::mem::size_of::<FreshItem>();

/// Releases any fork and sorted-run builder held by `step` and transitions it to [`Step::Ended`].
fn abandon_step(step: &mut Step, store: &mut ContentStore) -> Result<(), StoreRefused> {
  match core::mem::replace(step, Step::Ended) {
    Step::Fresh { fork, .. } | Step::Positions { fork, .. } => {
      fork.release(store).map_err(StoreRefused::from)
    }
    Step::Rows { fork, builder, .. }
    | Step::PositionRows { fork, builder, .. }
    | Step::Sealing { fork, builder, .. } => {
      let first = builder.abort(store);
      let second = fork.release(store);
      first.and(second).map_err(StoreRefused::from)
    }
    Step::Generations { .. } | Step::Packing | Step::Forking | Step::Ended => Ok(()),
  }
}

impl Repository {
  /// A seal and stage of `push` begun (module docs): its commits numbered, then its new objects staged. A push staged
  /// before gives its stage back first.
  pub fn sealing(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
  ) -> Result<Staging, StoreRefused> {
    self.same_format(push)?;
    if let Some(old) = push.take_staged() {
      old.fork.release(store)?;
    }
    let mut done = GenerationMap::with_hasher(ObjectIdBuildHasher::new());
    let _ = done.try_reserve(push.commits().len());
    Ok(Staging {
      step: Step::Generations {
        ids: push.commits().keys().copied().collect(),
        next: 0,
        done,
        stack: Vec::new(),
      },
      stride: 1,
      flush_ns: 0,
    })
  }

  /// A stage of `push`, sealed, begun (module docs): its new objects staged. A push staged before gives its stage back
  /// first.
  pub fn staging(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
  ) -> Result<Staging, StoreRefused> {
    self.same_format(push)?;
    if !push.is_sealed() {
      return Err(StoreRefused::Unsealed);
    }
    if let Some(old) = push.take_staged() {
      old.fork.release(store)?;
    }
    Ok(Staging {
      step: Step::Packing,
      stride: 1,
      flush_ns: 0,
    })
  }

  /// One turn of `staging` (module docs): a unit at least, then units until the quantum is spent. Whether `push` is
  /// staged. Refused, the staging is given back and ended.
  pub fn stage_turn(
    &mut self,
    store: &mut ContentStore,
    push: &mut Push,
    staging: &mut Staging,
    quantum: Quantum<'_>,
  ) -> Result<bool, StoreRefused> {
    let start = quantum.clock.now_ns();
    let mut pace = TurnPace::new(
      start,
      start.saturating_add(quantum.ns),
      staging.stride,
      staging.flush_ns,
    );
    loop {
      let outcome = match self.step_batch(
        store,
        push,
        &mut staging.step,
        (pace.stride, pace.allow_flush()),
      ) {
        Ok(outcome) => outcome,
        Err(refused) => {
          abandon_step(&mut staging.step, store)?;
          return Err(refused);
        }
      };
      if matches!(outcome, BatchOutcome::Ended) {
        staging.stride = 1;
        return Ok(true);
      }
      if pace.check(quantum.clock, outcome) {
        staging.stride = pace.stride;
        staging.flush_ns = pace.flush_ns;
        return Ok(false);
      }
    }
  }

  /// [`Self::stage_turn`]s to the end in one call: `staging` whole.
  pub(super) fn stage_whole(
    &mut self,
    store: &mut ContentStore,
    push: &mut Push,
    mut staging: Staging,
  ) -> Result<(), StoreRefused> {
    let mut clock = Unbounded;
    while !self.stage_turn(
      store,
      push,
      &mut staging,
      Quantum {
        clock: &mut clock,
        ns: u64::MAX,
      },
    )? {}
    Ok(())
  }

  /// Runs up to `stride` units of `step` in place, or executes one transition unit at phase end.
  fn step_batch(
    &mut self,
    store: &mut ContentStore,
    push: &mut Push,
    step: &mut Step,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, StoreRefused> {
    match step {
      Step::Generations { .. } => self.generations_batch(store, push, step, stride),
      Step::Packing => packing_step(store, push, step),
      Step::Forking => self.forking_step(store, push, step),
      Step::Fresh { .. } => self.fresh_batch(store, push, step, stride),
      Step::Positions { .. } => positions_batch(step, stride),
      Step::Rows { .. } => self.rows_batch(store, push, step, (stride, allow_flush)),
      Step::PositionRows { .. } => position_rows_batch(store, step, (stride, allow_flush)),
      Step::Sealing { .. } => sealing_step(store, push, step),
      Step::Ended => Ok(BatchOutcome::Ended),
    }
  }

  /// Executes up to `stride` commit generation units in place, or seals `push` when complete.
  fn generations_batch(
    &self,
    store: &ContentStore,
    push: &mut Push,
    step: &mut Step,
    stride: usize,
  ) -> Result<BatchOutcome, StoreRefused> {
    let Step::Generations {
      ids,
      next,
      done,
      stack,
    } = step
    else {
      return Ok(BatchOutcome::Ended);
    };
    let mut ran = 0usize;
    while ran < stride {
      let Some(id) = ids.get(*next).copied() else {
        break;
      };
      self.generations_from(store, push, id, done, stack)?;
      *next = next.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    if ran > 0 {
      return Ok(BatchOutcome::Worked(ran));
    }
    push.seal_with_lookup(|id| done.get(id).copied().unwrap_or(0));
    *step = Step::Packing;
    Ok(BatchOutcome::Transitioned)
  }

  /// Creates the staging fork and pre-reserves the fresh-object buffer for `push.len()`.
  fn forking_step(
    &mut self,
    store: &mut ContentStore,
    push: &Push,
    step: &mut Step,
  ) -> Result<BatchOutcome, StoreRefused> {
    let mut fresh = Vec::new();
    let _ = fresh.try_reserve(push.len());
    *step = Step::Fresh {
      fork: self.index.fork(store)?,
      base: self.next_position,
      after: None,
      fresh,
      kinds: KindSlots::default(),
    };
    Ok(BatchOutcome::Transitioned)
  }

  /// Resolves `(InPackFresh, external_ref)` for a pack-placed entry, recording any away window
  /// before returning `Malformed`.
  fn entry_for_placed(
    &self,
    store: &ContentStore,
    push: &Push,
    id: &ObjectId,
    offset: u64,
    precomputed: Option<PackEntry>,
  ) -> Result<(InPackFresh, bool), StoreRefused> {
    match push.entry_of_placed(store, id, offset, precomputed) {
      Ok(Some(entry)) => Ok((
        (offset, entry.raw_len, entry.crc, entry.base),
        entry.external_ref,
      )),
      Ok(None) => Err(StoreRefused::Malformed { id: *id }),
      Err(waited) => {
        self.wait_for(waited);
        Err(StoreRefused::Malformed { id: *id })
      }
    }
  }

  /// The content the row of the push's object `id` names and its entry there: its own content, held whole; or the push's
  /// pack its staging put in the store ([`Step::Packing`]) and the entry, its place, raw length, CRC32 and base read
  /// where it lies there (A-864, `Push::entry_of`). Any let-go window encountered across the entry's header or body is
  /// noted via [`Repository::wait_for`] before returning `Malformed` so restaging brings it back.
  fn stored_for_row(
    &self,
    store: &ContentStore,
    push: &mut Push,
    id: &ObjectId,
  ) -> Result<(ContentId, Option<InPackFresh>), StoreRefused> {
    match push.stored(id) {
      Some(StoredAt::Whole(content)) => Ok((content, None)),
      Some(StoredAt::InPack(place)) => match push.entry_of(store, id) {
        Ok(Some(entry)) => {
          push.note_external_ref_deltas(entry.external_ref);
          Ok((
            place.pack,
            Some((place.offset, entry.raw_len, entry.crc, entry.base)),
          ))
        }
        Ok(None) => Err(StoreRefused::Malformed { id: *id }),
        Err(waited) => {
          self.wait_for(waited);
          Err(StoreRefused::Malformed { id: *id })
        }
      },
      None => Err(StoreRefused::Unreadable { id: *id }),
    }
  }

  /// Executes up to `stride` fresh-object census units in place, or begins [`Step::Positions`].
  fn fresh_batch(
    &self,
    store: &ContentStore,
    push: &Push,
    step: &mut Step,
    stride: usize,
  ) -> Result<BatchOutcome, StoreRefused> {
    let Step::Fresh {
      after,
      fresh,
      kinds,
      ..
    } = step
    else {
      return Ok(BatchOutcome::Ended);
    };
    let ran = match (!push.has_loose(), push.stored_pack()) {
      (true, Some(_)) => self.fresh_placed_batch(store, push, (after, fresh, kinds), stride)?,
      _ => self.fresh_mixed_batch(store, push, (after, fresh, kinds), stride)?,
    };
    if ran > 0 {
      return Ok(BatchOutcome::Worked(ran));
    }
    self.transition_to_positions(step)
  }

  /// Pack-only fast path for [`Self::fresh_batch`]: streams `stride` placed objects in a single
  /// `BTreeMap` range walk, recording compact 48-byte [`FreshItem`] entries without duplicating
  /// pack metadata that [`Self::rows_placed_batch`] streams in lockstep.
  fn fresh_placed_batch(
    &self,
    store: &ContentStore,
    push: &Push,
    (after, fresh, kinds): (&mut Option<ObjectId>, &mut Vec<FreshItem>, &mut KindSlots),
    stride: usize,
  ) -> Result<usize, StoreRefused> {
    let mut ran = 0usize;
    let cursor = *after;
    for (id, number, ..) in push.placed_after(cursor.as_ref()).take(stride) {
      ran = ran.saturating_add(1);
      *after = Some(id);
      if self.has_indexed(store, &id) {
        continue;
      }
      let kind = kind_of(number).ok_or(StoreRefused::Malformed { id })?;
      fresh.push(FreshItem {
        id,
        kind,
        position: 0,
      });
      kinds.add(kind);
    }
    Ok(ran)
  }

  /// General fallback for [`Self::fresh_batch`] when loose quarantine objects are present.
  fn fresh_mixed_batch(
    &self,
    store: &ContentStore,
    push: &Push,
    (after, fresh, kinds): (&mut Option<ObjectId>, &mut Vec<FreshItem>, &mut KindSlots),
    stride: usize,
  ) -> Result<usize, StoreRefused> {
    let mut ran = 0usize;
    while ran < stride {
      let Some((id, held)) = push.held_after(after.as_ref()) else {
        break;
      };
      ran = ran.saturating_add(1);
      *after = Some(id);
      if self.has_indexed(store, &id) {
        continue;
      }
      let kind = kind_of(held.number).ok_or(StoreRefused::Malformed { id })?;
      fresh.push(FreshItem {
        id,
        kind,
        position: 0,
      });
      kinds.add(kind);
    }
    Ok(ran)
  }

  /// Transitions `step` from [`Step::Fresh`] to [`Step::Positions`] once every held object is seen.
  fn transition_to_positions(&self, step: &mut Step) -> Result<BatchOutcome, StoreRefused> {
    let Step::Fresh {
      fork,
      base,
      fresh,
      kinds,
      ..
    } = core::mem::replace(step, Step::Ended)
    else {
      return Ok(BatchOutcome::Ended);
    };
    let next_of = match compute_kind_starts(base, kinds) {
      Ok(next_of) => next_of,
      Err(refused) => {
        *step = Step::Fresh {
          fork,
          base,
          after: None,
          fresh,
          kinds,
        };
        return Err(refused);
      }
    };
    let mut positions = PositionMap::with_hasher(ObjectIdBuildHasher::new());
    let _ = positions.try_reserve(fresh.len());
    *step = Step::Positions {
      fork,
      base,
      fresh,
      at: 0,
      next_of,
      positions,
    };
    Ok(BatchOutcome::Transitioned)
  }

  /// Executes up to `stride` object-row streaming units in place, then transitions to
  /// [`Step::PositionRows`] (or directly to [`Step::Sealing`] when `fresh` is empty).
  fn rows_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    step: &mut Step,
    budget: (usize, bool),
  ) -> Result<BatchOutcome, StoreRefused> {
    let Step::Rows {
      fresh,
      at,
      positions,
      builder,
      payload_buf,
      parents_buf,
      ..
    } = step
    else {
      return Ok(BatchOutcome::Ended);
    };
    let outcome = match (!push.has_loose(), push.stored_pack()) {
      (true, Some((pack_id, _))) => self.rows_placed_batch(
        store,
        push,
        pack_id,
        (fresh, at, positions, builder, payload_buf, parents_buf),
        budget,
      )?,
      _ => self.rows_mixed_batch(
        store,
        push,
        (fresh, at, positions, builder, payload_buf, parents_buf),
        budget,
      )?,
    };
    if let Some(outcome) = outcome {
      return Ok(outcome);
    }
    transition_after_object_rows(step)
  }

  /// Pack-only fast path for [`Self::rows_batch`]: starts directly at `fresh[*at]` via its exact
  /// lexicographic predecessor (O(log N), zero linear duplicate-gap scans) and advances in lockstep
  /// with `fresh[*at..]` in O(1) amortized on dense packs while seeking past any sparse duplicate
  /// gap in O(log N).
  fn rows_placed_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    pack_id: ContentId,
    (fresh, at, positions, builder, payload_buf, parents_buf): (
      &[FreshItem],
      &mut usize,
      &PositionMap,
      &mut SortedRunBuilder,
      &mut Vec<u8>,
      &mut Vec<u64>,
    ),
    (stride, allow_flush): (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let Some(first_item) = fresh.get(*at).copied() else {
      return Ok(None);
    };
    let cursor = predecessor_id(first_item.id);
    let mut ran = 0usize;
    let mut has_external = false;
    let mut stop = None;
    let flushed_before = builder.flushed_tables();
    {
      let mut placed_iter = push.placed_after(cursor.as_ref());
      while ran < stride {
        let Some(item) = fresh.get(*at).copied() else {
          break;
        };
        let (len, entry, external_ref) = match placed_iter.next() {
          Some((placed_id, _, len, offset, precomputed)) if placed_id == item.id => {
            let (entry, external_ref) =
              self.entry_for_placed(store, push, &item.id, offset, precomputed)?;
            (len, entry, external_ref)
          }
          Some((placed_id, ..)) if placed_id < item.id => {
            let pred = predecessor_id(item.id);
            placed_iter = push.placed_after(pred.as_ref());
            self.next_placed_entry(store, push, &mut placed_iter, &item.id)?
          }
          _ => return Err(StoreRefused::Unreadable { id: item.id }),
        };
        if let Some(outcome) = self.try_push_object_row(
          store,
          push,
          positions,
          (item, pack_id, len, Some(entry)),
          (builder, payload_buf, parents_buf),
          (ran, allow_flush),
        )? {
          stop = Some(outcome);
          break;
        }
        has_external |= external_ref;
        *at = at.saturating_add(1);
        ran = ran.saturating_add(1);
        if builder.flushed_tables() > flushed_before {
          break;
        }
      }
    }
    if has_external {
      push.note_external_ref_deltas(true);
    }
    let flushed = builder.flushed_tables() > flushed_before;
    Ok(stop.or_else(|| batch_progress(ran, flushed)))
  }

  /// Reads the next entry from `placed_iter` and verifies it matches `id`, resolving its pack
  /// entry and external-ref flag.
  fn next_placed_entry(
    &self,
    store: &ContentStore,
    push: &Push,
    placed_iter: &mut impl Iterator<Item = (ObjectId, u8, u64, u64, Option<PackEntry>)>,
    id: &ObjectId,
  ) -> Result<(u64, InPackFresh, bool), StoreRefused> {
    let Some((_, _, len, offset, precomputed)) =
      placed_iter.next().filter(|(placed_id, ..)| placed_id == id)
    else {
      return Err(StoreRefused::Unreadable { id: *id });
    };
    let (entry, external_ref) = self.entry_for_placed(store, push, id, offset, precomputed)?;
    Ok((len, entry, external_ref))
  }

  /// General fallback for [`Self::rows_batch`] when loose quarantine objects are present.
  fn rows_mixed_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    (fresh, at, positions, builder, payload_buf, parents_buf): (
      &[FreshItem],
      &mut usize,
      &PositionMap,
      &mut SortedRunBuilder,
      &mut Vec<u8>,
      &mut Vec<u64>,
    ),
    (stride, allow_flush): (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let mut ran = 0usize;
    let flushed_before = builder.flushed_tables();
    while ran < stride {
      let Some(item) = fresh.get(*at).copied() else {
        break;
      };
      let held = push
        .object(&item.id)
        .ok_or(StoreRefused::Unreadable { id: item.id })?;
      let (content, pack) = self.stored_for_row(store, push, &item.id)?;
      if let Some(outcome) = self.try_push_object_row(
        store,
        push,
        positions,
        (item, content, held.len, pack),
        (builder, payload_buf, parents_buf),
        (ran, allow_flush),
      )? {
        return Ok(Some(outcome));
      }
      *at = at.saturating_add(1);
      ran = ran.saturating_add(1);
      if builder.flushed_tables() > flushed_before {
        break;
      }
    }
    Ok(batch_progress(
      ran,
      builder.flushed_tables() > flushed_before,
    ))
  }

  /// Encodes `object`'s `b'o'` row into `payload_buf` and returns its stack key.
  fn encode_object_row(
    &self,
    store: &ContentStore,
    push: &Push,
    positions: &PositionMap,
    (object, len, offset): (FreshItem, u64, Option<InPackFresh>),
    (payload_buf, parents_buf): (&mut Vec<u8>, &mut Vec<u64>),
  ) -> Result<rows::RowKey, StoreRefused> {
    let FreshItem { id, kind, position } = object;
    let pack = match offset {
      Some((offset, raw, crc, base)) => Some(rows::PackedRow {
        offset,
        len: raw,
        crc,
        base: base
          .map(|base| self.position_of(store, positions, &base))
          .transpose()?,
      }),
      None => None,
    };
    let tag_target = if kind == Kind::Tag {
      push
        .tag_target(&id)
        .and_then(|target| self.position_of(store, positions, &target).ok())
    } else {
      None
    };
    let commit = self
      .commit_parts_into(store, push, positions, (&id, kind), parents_buf)?
      .map(|(tree, date, generation)| (tree, date, generation, parents_buf.as_slice()));
    rows::encode_parts_into((kind, len, position), pack, commit, tag_target, payload_buf);
    Ok(rows::object_key(&id))
  }

  /// Encodes `object`'s `b'o'` row, checks pre-flush pacing / table-0 filter pre-warming, and
  /// pushes it into `builder`. Returns `Some(outcome)` when pre-flush pacing stops the batch
  /// before pushing.
  fn try_push_object_row(
    &self,
    store: &mut ContentStore,
    push: &Push,
    positions: &PositionMap,
    (object, content, len, offset): (FreshItem, ContentId, u64, Option<InPackFresh>),
    (builder, payload_buf, parents_buf): (&mut SortedRunBuilder, &mut Vec<u8>, &mut Vec<u64>),
    pacing: (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let key = self.encode_object_row(
      store,
      push,
      positions,
      (object, len, offset),
      (payload_buf, parents_buf),
    )?;
    if let PreFlush::Stop(outcome) =
      check_pre_flush(store, builder, (key.len(), 1, payload_buf.len()), pacing)?
    {
      return Ok(Some(outcome));
    }
    let contents = [content];
    builder.push(
      store,
      NewRow {
        key: &key,
        contents: &contents,
        payload: payload_buf,
      },
    )?;
    Ok(None)
  }
}

/// Transitions [`Step::Rows`] to [`Step::PositionRows`] (dropping object-row scratch buffers),
/// or directly to [`Step::Sealing`] when `fresh` is empty.
fn transition_after_object_rows(step: &mut Step) -> Result<BatchOutcome, StoreRefused> {
  let Step::Rows {
    base,
    kinds,
    fresh,
    positions,
    fork,
    builder,
    ..
  } = core::mem::replace(step, Step::Ended)
  else {
    return Ok(BatchOutcome::Ended);
  };
  *step = if fresh.is_empty() {
    Step::Sealing {
      base,
      kinds,
      positions,
      fork,
      builder,
    }
  } else {
    Step::PositionRows {
      base,
      kinds,
      fresh,
      cursor: PositionCursor::default(),
      positions,
      fork,
      builder,
    }
  };
  Ok(BatchOutcome::Transitioned)
}

/// Eagerly drops `fresh` and transitions [`Step::PositionRows`] to [`Step::Sealing`].
fn transition_to_sealing(step: &mut Step) -> BatchOutcome {
  let Step::PositionRows {
    base,
    kinds,
    positions,
    fork,
    builder,
    ..
  } = core::mem::replace(step, Step::Ended)
  else {
    return BatchOutcome::Ended;
  };
  *step = Step::Sealing {
    base,
    kinds,
    positions,
    fork,
    builder,
  };
  BatchOutcome::Transitioned
}

/// Inspects up to `stride` bounded `FreshItem` slots in `Step::PositionRows`, emitting `b'p'` rows
/// in ascending position order for the active kind and returning [`BatchOutcome::Transitioned`]
/// whenever a kind finishes (so `TurnPace` resets `stride = 1` across kind density transitions) or
/// when the final kind transitions to [`Step::Sealing`].
fn position_rows_batch(
  store: &mut ContentStore,
  step: &mut Step,
  (stride, allow_flush): (usize, bool),
) -> Result<BatchOutcome, StoreRefused> {
  let Step::PositionRows {
    kinds,
    fresh,
    cursor,
    builder,
    ..
  } = step
  else {
    return Ok(BatchOutcome::Ended);
  };
  let Some(&(start, end, target_kind)) = kinds.get(cursor.kind_at) else {
    return Ok(transition_to_sealing(step));
  };
  let need = end.saturating_sub(start);
  let mut ran = 0usize;
  let flushed_before = builder.flushed_tables();
  while ran < stride {
    match cursor.step_slot(
      store,
      builder,
      fresh,
      (target_kind, need),
      (ran, allow_flush),
    )? {
      SlotStep::Advanced => {
        ran = ran.saturating_add(1);
        if builder.flushed_tables() > flushed_before {
          break;
        }
      }
      SlotStep::KindDone => {
        cursor.next_kind();
        return Ok(if cursor.kind_at >= kinds.len() {
          transition_to_sealing(step)
        } else {
          BatchOutcome::Transitioned
        });
      }
      SlotStep::Stop(outcome) => return Ok(outcome),
    }
  }
  Ok(if builder.flushed_tables() > flushed_before {
    BatchOutcome::Flushed(ran)
  } else {
    BatchOutcome::Worked(ran)
  })
}

/// Maps `(ran, flushed)` at batch end to `Flushed` or `Worked` (`None` when zero units ran).
fn batch_progress(ran: usize, flushed: bool) -> Option<BatchOutcome> {
  if ran == 0 {
    return None;
  }
  Some(if flushed {
    BatchOutcome::Flushed(ran)
  } else {
    BatchOutcome::Worked(ran)
  })
}

/// Computes each kind's starting position run from `base` and per-kind counts (A-639: by type,
/// then id), refusing on position-space exhaustion.
fn compute_kind_starts(base: u64, counts: KindSlots) -> Result<KindSlots, StoreRefused> {
  let mut next_of = KindSlots::default();
  let mut start = base;
  for (kind, count) in counts.ordered() {
    *next_of.slot_mut(kind) = start;
    start = start
      .checked_add(count)
      .filter(|end| *end < u64::MAX)
      .ok_or(StoreRefused::PositionsExhausted)?;
  }
  Ok(next_of)
}

/// One unit of [`Step::Packing`]: finishes the push's pack if placed objects exist, then advances
/// to [`Step::Forking`].
fn packing_step(
  store: &mut ContentStore,
  push: &mut Push,
  step: &mut Step,
) -> Result<BatchOutcome, StoreRefused> {
  if push.has_placed() {
    push.finish_pack(store)?;
  }
  *step = Step::Forking;
  Ok(BatchOutcome::Transitioned)
}

/// Executes up to `stride` position-assignment units in place, or begins [`Step::Rows`].
fn positions_batch(step: &mut Step, stride: usize) -> Result<BatchOutcome, StoreRefused> {
  let Step::Positions {
    fresh,
    at,
    next_of,
    positions,
    ..
  } = step
  else {
    return Ok(BatchOutcome::Ended);
  };
  let mut ran = 0usize;
  while ran < stride {
    let Some(item) = fresh.get_mut(*at) else {
      break;
    };
    let next = next_of.slot_mut(item.kind);
    item.position = *next;
    positions.insert(item.id, *next);
    *next = next.saturating_add(1);
    *at = at.saturating_add(1);
    ran = ran.saturating_add(1);
  }
  if ran > 0 {
    return Ok(BatchOutcome::Worked(ran));
  }
  let Step::Positions {
    fork,
    base,
    fresh,
    next_of,
    positions,
    ..
  } = core::mem::replace(step, Step::Ended)
  else {
    return Ok(BatchOutcome::Ended);
  };
  // Each type's positions run from where the types before it, in their order, end to its own next (A-639).
  let mut start = base;
  let kinds = next_of
    .ordered()
    .into_iter()
    .filter_map(|(kind, end)| {
      let run = (start < end).then_some((start, end, kind));
      start = end;
      run
    })
    .collect();
  let expected_rows = crate::to_u64(fresh.len()).saturating_mul(ROWS_PER_OBJECT);
  *step = Step::Rows {
    base,
    kinds,
    fresh,
    at: 0,
    positions,
    fork,
    builder: SortedRunBuilder::new(expected_rows),
    payload_buf: Vec::new(),
    parents_buf: Vec::new(),
  };
  Ok(BatchOutcome::Transitioned)
}

/// One unit of [`Step::Sealing`]: flushes the final buffered table of `builder` into `fork` and
/// publishes [`Staged`].
fn sealing_step(
  store: &mut ContentStore,
  push: &mut Push,
  step: &mut Step,
) -> Result<BatchOutcome, StoreRefused> {
  let Step::Sealing { fork, builder, .. } = step else {
    return Ok(BatchOutcome::Ended);
  };
  builder.finish_into(fork, store)?;
  let Step::Sealing {
    base,
    kinds,
    positions,
    fork,
    ..
  } = core::mem::replace(step, Step::Ended)
  else {
    return Ok(BatchOutcome::Ended);
  };
  push.set_staged(Staged {
    fork,
    positions,
    base,
    kinds,
  });
  Ok(BatchOutcome::Ended)
}

#[cfg(test)]
mod tests {
  use std::convert::Infallible;

  use slates_vcs::{ContentRefused, ContentStore, Index, IndexRefused, NewRow};

  use super::super::super::hook_view::Quantum;
  use super::super::super::learn::Clock;
  use super::super::super::push::{Incoming, Push};
  use super::super::super::rows;
  use super::super::{Repository, StoreRefused};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};

  /// Shape: small window so a ~30-object multi-kind push spans 12+ tables.
  const TEST_WINDOW: usize = 256;

  /// Shape: ample test store budget for staging oracle and abandon checks.
  const TEST_BUDGET: u64 = 16 << 20;

  /// Deterministic monotonic test clock advancing 1 ns per call.
  struct StepClock(u64);

  impl Clock for StepClock {
    fn now_ns(&mut self) -> u64 {
      let now = self.0;
      self.0 = self.0.saturating_add(1);
      now
    }
  }

  /// One generated git object (kind, id, raw bytes) for multi-kind staging fixtures.
  #[derive(Clone)]
  struct FixtureObject {
    kind: Kind,
    id: ObjectId,
    bytes: Vec<u8>,
  }

  /// Creates one raw git object of `kind` with `bytes`.
  fn make_object(kind: Kind, bytes: Vec<u8>) -> FixtureObject {
    let id = name_of(ObjectFormat::Sha1, kind, &bytes).unwrap();
    FixtureObject { kind, id, bytes }
  }

  /// Builds a multi-kind object set (blobs, trees, root + child + merge commits, annotated tags)
  /// large enough to span 12+ 256-byte tables.
  fn multi_kind_fixture(
    tag_prefix: &str,
    blob_count: usize,
    parent: Option<ObjectId>,
  ) -> Vec<FixtureObject> {
    let mut objects = Vec::new();
    let mut tree_bytes = Vec::new();
    for idx in 0..blob_count {
      let blob = make_object(
        Kind::Blob,
        format!("{tag_prefix}-blob-{idx:04}\n").into_bytes(),
      );
      tree_bytes.extend_from_slice(format!("100644 f{idx:04}.txt\0").as_bytes());
      tree_bytes.extend_from_slice(blob.id.as_bytes());
      objects.push(blob);
    }
    let tree = make_object(Kind::Tree, tree_bytes);
    let root_parent = parent.map_or_else(String::new, |p| format!("parent {p}\n"));
    let c0 = make_object(
      Kind::Commit,
      format!(
        "tree {}\n{root_parent}author A <a@e> 100 +0000\ncommitter A <a@e> 100 +0000\n\n{tag_prefix}-c0\n",
        tree.id
      )
      .into_bytes(),
    );
    let c1 = make_object(
      Kind::Commit,
      format!(
        "tree {}\nparent {}\nauthor A <a@e> 101 +0000\ncommitter A <a@e> 101 +0000\n\n{tag_prefix}-c1\n",
        tree.id, c0.id
      )
      .into_bytes(),
    );
    let merge = make_object(
      Kind::Commit,
      format!(
        "tree {}\nparent {}\nparent {}\nauthor A <a@e> 102 +0000\ncommitter A <a@e> 102 +0000\n\n{tag_prefix}-m\n",
        tree.id, c0.id, c1.id
      )
      .into_bytes(),
    );
    let tag = make_object(
      Kind::Tag,
      format!(
        "object {}\ntype commit\ntag {tag_prefix}-v1\ntagger A <a@e> 103 +0000\n\nannotated\n",
        merge.id
      )
      .into_bytes(),
    );
    objects.extend([tree, c0, c1, merge, tag]);
    objects
  }

  /// Admits `objects` into a fresh `Push` using loose quarantine objects.
  fn admit_objects(store: &mut ContentStore, repo: &Repository, objects: &[FixtureObject]) -> Push {
    let mut push = Push::new(ObjectFormat::Sha1);
    let naming = repo.naming();
    for object in objects {
      push
        .admit::<_, Infallible>(
          store,
          &naming,
          Incoming {
            kind: object.kind,
            claimed: Some(object.id),
            content: &object.bytes,
            depth: 0,
          },
        )
        .unwrap();
    }
    push
  }

  /// Admits `objects` into a fresh pack-placed `Push` exercising the `rows_placed_batch` fast path.
  fn admit_packed_objects(store: &mut ContentStore, objects: &[FixtureObject]) -> Push {
    let pack = crate::pack::of_whole(
      ObjectFormat::Sha1,
      objects.iter().map(|o| (o.kind, o.bytes.as_slice())),
    )
    .unwrap();
    let mut push = Push::new(ObjectFormat::Sha1);
    push.extend_pack(store, &pack).unwrap();
    for (idx, object) in objects.iter().enumerate() {
      let offset = 12u64 + u64::try_from(idx).unwrap() * 32;
      let incoming = Incoming {
        kind: object.kind,
        claimed: Some(object.id),
        content: &object.bytes,
        depth: 0,
      };
      push
        .admit_placed_named_with_entry::<Infallible>(
          store,
          (incoming, offset),
          object.id,
          (24, 0x1357_2468 + u32::try_from(idx).unwrap(), None),
        )
        .unwrap();
    }
    push
  }

  /// Resolves `(content, Option<PackedRow>)` for the reference oracle from either loose or packed storage.
  fn oracle_storage_of(
    repo: &Repository,
    store: &ContentStore,
    push: &Push,
    positions: &super::PositionMap,
    id: &ObjectId,
  ) -> (slates_vcs::ContentId, Option<rows::PackedRow>) {
    match push.stored(id).unwrap() {
      super::StoredAt::Whole(content) => (content, None),
      super::StoredAt::InPack(place) => {
        let entry = push.entry_of(store, id).unwrap().unwrap();
        let base = entry
          .base
          .map(|base| repo.position_of(store, positions, &base).unwrap());
        (
          place.pack,
          Some(rows::PackedRow {
            offset: place.offset,
            len: entry.raw_len,
            crc: entry.crc,
            base,
          }),
        )
      }
    }
  }

  /// Reference oracle: builds a fork from `repo`'s index using `Index::insert` + `Index::seal_all`
  /// on the exact same fresh objects and assigned positions as `staged`.
  fn build_reference_fork(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &Push,
    staged: &super::super::super::push::Staged,
  ) -> Index {
    let mut ref_fork = repo.index.fork(store).unwrap();
    let mut ids: Vec<ObjectId> = staged.positions.keys().copied().collect();
    ids.sort();
    let mut payload_buf = Vec::new();
    let mut parents_buf = Vec::new();
    for id in ids {
      let position = staged.positions[&id];
      let held = push.object(&id).unwrap();
      let kind = super::kind_of(held.number).unwrap();
      let (content, pack) = oracle_storage_of(repo, store, push, &staged.positions, &id);
      let tag_target = (kind == Kind::Tag)
        .then(|| push.tag_target(&id))
        .flatten()
        .and_then(|target| repo.position_of(store, &staged.positions, &target).ok());
      let commit = repo
        .commit_parts_into(
          store,
          push,
          &staged.positions,
          (&id, kind),
          &mut parents_buf,
        )
        .unwrap()
        .map(|(tree, date, generation)| (tree, date, generation, parents_buf.as_slice()));
      rows::encode_parts_into(
        (kind, held.len, position),
        pack,
        commit,
        tag_target,
        &mut payload_buf,
      );
      let obj_key = rows::object_key(&id);
      ref_fork
        .insert(
          store,
          NewRow {
            key: &obj_key,
            contents: &[content],
            payload: &payload_buf,
          },
        )
        .unwrap();
      let pos_key = rows::position_key(position);
      ref_fork
        .insert(
          store,
          NewRow {
            key: &pos_key,
            contents: &[],
            payload: id.as_bytes(),
          },
        )
        .unwrap();
    }
    ref_fork.seal_all(store).unwrap();
    ref_fork
  }

  /// Drives `repo.stage_turn` to completion with `quantum_ns` and returns the turn count.
  fn drive_to_end(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &mut Push,
    quantum_ns: u64,
  ) -> usize {
    let mut staging = repo.sealing(store, push).unwrap();
    let mut clock = StepClock(0);
    let mut turns = 0usize;
    loop {
      turns += 1;
      if repo
        .stage_turn(
          store,
          push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: quantum_ns,
          },
        )
        .unwrap()
      {
        assert!(staging.is_ended());
        return turns;
      }
    }
  }

  /// Stages `objects` on top of an optional `seed` push and returns `(repo, store, push, ref_fork)`.
  fn stage_and_build_oracle(
    seed: Option<&[FixtureObject]>,
    objects: &[FixtureObject],
    quantum_ns: u64,
  ) -> (Repository, ContentStore, Push, Index) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    if let Some(seed_objs) = seed {
      let mut seed_push = admit_objects(&mut store, &repo, seed_objs);
      drive_to_end(&mut repo, &mut store, &mut seed_push, u64::MAX);
      let tip = seed_objs
        .iter()
        .rev()
        .find(|o| o.kind == Kind::Commit)
        .unwrap()
        .id;
      let mv = repo.admit(&store, &seed_push, 1, Some(tip)).unwrap();
      repo.commit(&mut store, &mut seed_push, &[mv]).unwrap();
    }
    let mut push = admit_objects(&mut store, &repo, objects);
    drive_to_end(&mut repo, &mut store, &mut push, quantum_ns);
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    push.set_staged(staged);
    (repo, store, push, ref_fork)
  }

  /// Asserts exact byte-for-byte parity between the staged streaming fork and `ref_fork`, plus
  /// non-vacuity (`streamed_rows == expected_rows`, `lookups == 0`).
  fn assert_staged_matches_oracle(
    store: &ContentStore,
    staged: &super::super::super::push::Staged,
    ref_fork: &Index,
    expected_rows: u64,
    min_tables: u64,
  ) {
    assert!(staged.fork.fences() >= min_tables);
    assert_eq!(
      (
        staged.fork.run_tables(),
        staged.fork.rows(),
        staged.fork.fences(),
        staged.fork.counters().streamed_rows,
        staged.fork.counters().lookups,
      ),
      (
        ref_fork.run_tables(),
        ref_fork.rows(),
        ref_fork.fences(),
        expected_rows,
        0,
      )
    );
    let streamed_rows: Vec<_> = staged
      .fork
      .iter(store)
      .map(|r| (r.key().to_vec(), r.body().to_vec()))
      .collect();
    let ref_rows: Vec<_> = ref_fork
      .iter(store)
      .map(|r| (r.key().to_vec(), r.body().to_vec()))
      .collect();
    assert_eq!(streamed_rows, ref_rows);
  }

  /// Releases `ref_fork`, `push`, and `repo` and verifies `store` is completely empty.
  fn cleanup_oracle_run(repo: Repository, mut store: ContentStore, push: Push, ref_fork: Index) {
    ref_fork.release(&mut store).unwrap();
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!(
      (store.is_empty(), store.used(), store.charged()),
      (true, 0, 0)
    );
  }

  /// A-722, §4.17.2. Do: stage a multi-kind pack-placed push (`rows_placed_batch` hot path) and a
  /// single-object push through `SortedRunBuilder` and compare against the reference `insert` +
  /// `seal_all` oracle. Expect: exact byte-for-byte table `ContentId`, fence, row, and budget
  /// parity with `lookups == 0` and zero leaks on release.
  #[test]
  fn staging_pack_placed_stream_matches_reference_oracle_and_single_object() {
    let packed = multi_kind_fixture("pack", 26, None);
    let expected_rows = u64::try_from(packed.len() * 2).unwrap();
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_packed_objects(&mut store, &packed);
    drive_to_end(&mut repo, &mut store, &mut push, u64::MAX);
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 12);
    push.set_staged(staged);
    cleanup_oracle_run(repo, store, push, ref_fork);

    // Single-object, single-table push.
    let single = vec![make_object(Kind::Blob, b"only-blob\n".to_vec())];
    let (repo_s, store_s, push_s, ref_s) = stage_and_build_oracle(None, &single, 0);
    assert_staged_matches_oracle(&store_s, push_s.staged().unwrap(), &ref_s, 2, 1);
    assert_eq!(push_s.staged().unwrap().fork.fences(), 1);
    cleanup_oracle_run(repo_s, store_s, push_s, ref_s);
  }

  /// A-722, §4.17.2. Do: stage a multi-kind (Commit + Tree + Blob + Tag) push spanning 12+ tables
  /// under both full-quantum and `quantum.ns == 0` unit stepping, then stage an incremental push
  /// over an existing repository (mixing duplicate + fresh objects across all 4 kinds) and an
  /// empty-fresh push. Expect: exact byte-for-byte table `ContentId`, fence, row, and budget
  /// parity with the reference `insert` + `seal_all` oracle, with `lookups == 0`.
  #[test]
  fn staging_sorted_stream_matches_reference_oracle_across_modes_and_incremental() {
    let initial = multi_kind_fixture("init", 26, None);
    let expected_init_rows = u64::try_from(initial.len() * 2).unwrap();

    // 1. Full quantum vs reference oracle.
    let (repo_full, store_full, push_full, ref_full) =
      stage_and_build_oracle(None, &initial, u64::MAX);
    let staged_full = push_full.staged().unwrap();
    assert_staged_matches_oracle(&store_full, staged_full, &ref_full, expected_init_rows, 12);
    let full_tables = staged_full.fork.run_tables();
    cleanup_oracle_run(repo_full, store_full, push_full, ref_full);

    // 2. Unit-stepped (`quantum.ns == 0`) vs reference oracle and full-quantum tables.
    let (repo_unit, store_unit, push_unit, ref_unit) = stage_and_build_oracle(None, &initial, 0);
    let staged_unit = push_unit.staged().unwrap();
    assert_staged_matches_oracle(&store_unit, staged_unit, &ref_unit, expected_init_rows, 12);
    assert_eq!(staged_unit.fork.run_tables(), full_tables);
    cleanup_oracle_run(repo_unit, store_unit, push_unit, ref_unit);

    // 3. Incremental push (some duplicate objects + fresh multi-kind objects) vs reference oracle.
    let seed_tip = initial
      .iter()
      .rev()
      .find(|o| o.kind == Kind::Commit)
      .unwrap()
      .id;
    let mut inc = multi_kind_fixture("inc", 12, Some(seed_tip));
    let expected_inc_rows = u64::try_from(inc.len() * 2).unwrap();
    inc.extend_from_slice(&initial[..4]);
    let (repo_inc, store_inc, push_inc, ref_inc) = stage_and_build_oracle(Some(&initial), &inc, 0);
    assert_staged_matches_oracle(
      &store_inc,
      push_inc.staged().unwrap(),
      &ref_inc,
      expected_inc_rows,
      18,
    );
    cleanup_oracle_run(repo_inc, store_inc, push_inc, ref_inc);

    // 4. Empty-fresh push (all objects already indexed) produces zero new runs.
    let (repo_dup, store_dup, push_dup, ref_dup) =
      stage_and_build_oracle(Some(&initial), &initial[..3], 0);
    assert_staged_matches_oracle(&store_dup, push_dup.staged().unwrap(), &ref_dup, 0, 12);
    cleanup_oracle_run(repo_dup, store_dup, push_dup, ref_dup);
  }

  /// Steps a fresh staging for `stop_after` unit turns, abandons it, and verifies zero store leaks.
  fn assert_abandon_after_turns(objects: &[FixtureObject], stop_after: usize) -> bool {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_objects(&mut store, &repo, objects);
    let before = (store.used(), store.charged(), store.census());
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    let mut clock = StepClock(0);
    let mut ended = false;
    for _ in 0..stop_after {
      if repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: 0,
          },
        )
        .unwrap()
      {
        ended = true;
        break;
      }
    }
    staging.abandon(&mut store).unwrap();
    if !ended {
      assert_eq!(
        (store.used(), store.charged(), store.census()),
        before,
        "abandon after {stop_after} turns leaked store state"
      );
    }
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!(
      (store.is_empty(), store.used(), store.charged()),
      (true, 0, 0)
    );
    ended
  }

  /// A-722, §4.17.2. Do: abandon a multi-kind, multi-table staging at every single unit turn from
  /// `0` through completion (covering `Generations`, `Packing`, `Forking`, `Fresh`, `Positions`,
  /// `Rows` mid-table and post-flush, `PositionRows` mid-table and post-flush, and `Sealing`).
  /// Expect: every abandoned turn restores exact pre-staging `ContentStore` holds and charges.
  #[test]
  fn staging_abandon_at_every_unit_turn_releases_all_tables_and_holds() {
    let objects = multi_kind_fixture("abnd", 10, None);
    let mut turn = 0usize;
    while !assert_abandon_after_turns(&objects, turn) {
      turn += 1;
    }
    assert!(
      turn > objects.len() * 3,
      "must traverse every staging phase"
    );
  }

  /// Advances staging until `at_step(&staging.step)` holds, tightens budget to `store.used()`,
  /// asserts `OverBudget` refusal on the next turn, and confirms zero leaked holds or charges.
  fn assert_over_budget_at_phase(objects: &[FixtureObject], at_step: fn(&super::Step) -> bool) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_objects(&mut store, &repo, objects);
    let before = (store.used(), store.charged(), store.census());
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    let mut clock = StepClock(0);
    while !at_step(&staging.step) {
      assert!(
        !repo
          .stage_turn(
            &mut store,
            &mut push,
            &mut staging,
            Quantum {
              clock: &mut clock,
              ns: 0,
            },
          )
          .unwrap()
      );
    }
    store.set_budget(store.used());
    let err = repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut clock,
          ns: 0,
        },
      )
      .unwrap_err();
    assert!(matches!(
      err,
      StoreRefused::Index(IndexRefused::Content(ContentRefused::OverBudget { .. }))
    ));
    assert!(staging.is_ended());
    assert_eq!((store.used(), store.charged(), store.census()), before);
    store.set_budget(TEST_BUDGET);
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert!(store.is_empty());
  }

  /// A-722, §4.2. Do: exhaust store budget mid-`Rows` (after flushing tables), mid-`PositionRows`,
  /// and at `Sealing`. Expect: typed `OverBudget` refusal, staging marked ended, and zero leaked
  /// holds or charges in `ContentStore`.
  #[test]
  fn staging_mid_stream_over_budget_refuses_and_leaves_zero_leaks() {
    let objects = multi_kind_fixture("oob", 10, None);
    assert_over_budget_at_phase(
      &objects,
      |step| matches!(step, super::Step::Rows { at, .. } if *at == 6),
    );
    assert_over_budget_at_phase(&objects, |step| {
      matches!(
        step,
        super::Step::PositionRows {
          kinds,
          fresh,
          cursor,
          ..
        } if cursor.kind_at > 0
          && kinds
            .get(cursor.kind_at)
            .zip(fresh.get(cursor.scan_at))
            .is_some_and(|(&(_, _, kind), item)| item.kind == kind)
      )
    });
    assert_over_budget_at_phase(&objects, |step| matches!(step, super::Step::Sealing { .. }));
  }

  /// Deterministic test clock returning `0` for `zero_reads` samples, then `deadline`.
  struct DeadlineClock {
    zero_reads: usize,
    deadline: u64,
  }

  impl Clock for DeadlineClock {
    fn now_ns(&mut self) -> u64 {
      if self.zero_reads == 0 {
        return self.deadline;
      }
      self.zero_reads -= 1;
      0
    }
  }

  /// Mines one SHA-1 annotated tag targeting `target` whose object id satisfies `accept`.
  fn mine_tag(target: ObjectId, prefix: &str, accept: impl Fn(&ObjectId) -> bool) -> FixtureObject {
    let mut nonce = 0u64;
    loop {
      let bytes = format!(
        "object {target}\ntype blob\ntag {prefix}-{nonce:08}\ntagger A <a@e> 1 +0000\n\nt\n"
      )
      .into_bytes();
      let obj = make_object(Kind::Tag, bytes);
      if accept(&obj.id) {
        return obj;
      }
      nonce += 1;
    }
  }

  /// Admits `blobs` and `tags` as a lightweight SHA-1 pack-placed push for pacing tests.
  fn admit_blobs_and_tags_placed(
    store: &mut ContentStore,
    blobs: &[FixtureObject],
    tags: &[FixtureObject],
  ) -> Push {
    let mut push = Push::new(ObjectFormat::Sha1);
    push.extend_pack(store, &[0u8; 64]).unwrap();
    for (idx, object) in blobs.iter().chain(tags.iter()).enumerate() {
      let offset = 12u64 + u64::try_from(idx).unwrap() * 16;
      let incoming = Incoming {
        kind: object.kind,
        claimed: Some(object.id),
        content: &object.bytes,
        depth: 0,
      };
      push
        .admit_placed_named_with_entry::<Infallible>(
          store,
          (incoming, offset),
          object.id,
          (16, u32::try_from(idx).unwrap(), None),
        )
        .unwrap();
    }
    push
  }

  /// Builds `count` SHA-1 blobs with prefix `prefix`.
  fn make_sha1_blobs(prefix: &str, count: usize) -> Vec<FixtureObject> {
    (0..count)
      .map(|idx| make_object(Kind::Blob, format!("{prefix}-{idx:06}\n").into_bytes()))
      .collect()
  }

  /// Advances `staging` unit-by-unit (`quantum.ns == 0`) until `stop(&staging.step)` holds.
  fn step_until(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &mut Push,
    staging: &mut super::Staging,
    stop: impl Fn(&super::Step) -> bool,
  ) -> usize {
    let mut clock = StepClock(0);
    let mut turns = 0usize;
    while !stop(&staging.step) {
      assert!(
        !repo
          .stage_turn(
            store,
            push,
            staging,
            Quantum {
              clock: &mut clock,
              ns: 0,
            },
          )
          .unwrap()
      );
      turns += 1;
    }
    turns
  }

  /// A-722, A-928, R9. Do: stage 1,800 Blobs + 200 Tags (with one Tag mined to sort at `fresh[0]`),
  /// ramp `TurnPace::stride` across `Step::PositionRows` on `Kind::Blob` so the `Blob -> Tag`
  /// transition occurs on the exact batch where the deadline expires, then execute one `quantum.ns = 1`
  /// turn. Expect: `TurnPace::stride` resets to `1` on the kind transition so the next 1-ns turn
  /// writes strictly 1 Tag row (42 B, never 200 rows), and final staging matches the oracle.
  #[test]
  fn staging_position_rows_resets_stride_on_kind_transition_at_deadline() {
    let pos_row_bytes: u64 = 42;
    let blobs = make_sha1_blobs("stride-blob", 1800);
    let min_blob = blobs.iter().map(|o| o.id).min().unwrap();
    let mut tags = vec![mine_tag(blobs[0].id, "first-tag", |id| *id < min_blob)];
    for idx in 0..199usize {
      let bytes = format!(
        "object {}\ntype blob\ntag pad-tag-{idx:04}\ntagger A <a@e> 1 +0000\n\nt\n",
        blobs[0].id
      )
      .into_bytes();
      tags.push(make_object(Kind::Tag, bytes));
    }
    let mut store = ContentStore::new(64 << 20, 4 << 20).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, &blobs, &tags);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      matches!(step, super::Step::PositionRows { .. })
    });

    // 11 zero reads = start + 10 doubling batches (1+2+...+512 = 1023 slots); batch 11 (stride
    // 1024) finishes all 1800 Blobs within slots 1023..2000 and transitions Blob -> Tag at t=100.
    let before_blobs = store.used();
    let mut blob_clock = DeadlineClock {
      zero_reads: 11,
      deadline: 100,
    };
    let done = repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut blob_clock,
          ns: 100,
        },
      )
      .unwrap();
    assert!(!done);
    assert_eq!(
      store.used().saturating_sub(before_blobs),
      u64::try_from(blobs.len()).unwrap() * pos_row_bytes,
      "non-vacuity: all 1800 Blob position rows must be emitted on the transition turn"
    );

    // Next 1-ns turn starts Kind::Tag with stride reset to 1; fresh[0] is our mined Tag -> 1 row.
    let before_tag = store.used();
    let mut tag_clock = StepClock(0);
    let done = repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut tag_clock,
          ns: 1,
        },
      )
      .unwrap();
    assert!(!done);
    assert_eq!(
      store.used().saturating_sub(before_tag),
      pos_row_bytes,
      "Tag turn after Blob -> Tag transition must write strictly 1 Tag row (42 B)"
    );

    // Finish staging and verify exact parity with the reference oracle.
    let mut finish_clock = StepClock(0);
    while !repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut finish_clock,
          ns: u64::MAX,
        },
      )
      .unwrap()
    {}
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    let expected_rows = u64::try_from((blobs.len() + tags.len()) * 2).unwrap();
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 1);
    push.set_staged(staged);
    cleanup_oracle_run(repo, store, push, ref_fork);
  }

  /// A-722, A-928, R9. Do: stage 200 Blobs + 1 Tag mined to sort strictly after every Blob
  /// (`fresh[200]`) under `quantum.ns == 0`. Expect: `Step::PositionRows` inspects strictly one
  /// slot per unit turn (200 zero-write turns skipping Blobs + 1 turn emitting the tail Tag and
  /// transitioning to `Step::Sealing`), and the resulting fork matches the reference oracle.
  #[test]
  fn staging_position_rows_unit_stepping_inspects_one_slot_per_turn() {
    let pos_row_bytes: u64 = 42;
    let blobs = make_sha1_blobs("unit-blob", 200);
    let max_blob = blobs.iter().map(|o| o.id).max().unwrap();
    let tail_tag = mine_tag(blobs[0].id, "tail-tag", |id| *id > max_blob);
    let mut store = ContentStore::new(64 << 20, 4 << 20).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, &blobs, &[tail_tag]);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();

    step_until(
      &mut repo,
      &mut store,
      &mut push,
      &mut staging,
      |step| matches!(step, super::Step::PositionRows { cursor, .. } if cursor.kind_at == 1),
    );

    let mut clock = StepClock(0);
    let mut skip_turns = 0usize;
    let mut emit_delta = 0u64;
    while matches!(staging.step, super::Step::PositionRows { .. }) {
      let before = store.used();
      assert!(
        !repo
          .stage_turn(
            &mut store,
            &mut push,
            &mut staging,
            Quantum {
              clock: &mut clock,
              ns: 0,
            },
          )
          .unwrap()
      );
      let delta = store.used().saturating_sub(before);
      if delta == 0 {
        skip_turns += 1;
      } else {
        emit_delta = delta;
      }
    }
    assert_eq!((skip_turns, emit_delta), (blobs.len(), pos_row_bytes));
    assert!(staging.is_sealing());
    assert_eq!(staging.transient_bytes(), 0);
    assert!(
      repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: 0,
          },
        )
        .unwrap()
    );
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    let expected_rows = u64::try_from((blobs.len() + 1) * 2).unwrap();
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 1);
    push.set_staged(staged);
    cleanup_oracle_run(repo, store, push, ref_fork);
  }

  /// Creates one raw SHA-256 git object of `kind` with `bytes`.
  fn make_sha256_object(kind: Kind, bytes: Vec<u8>) -> FixtureObject {
    let id = name_of(ObjectFormat::Sha256, kind, &bytes).unwrap();
    FixtureObject { kind, id, bytes }
  }

  /// Builds a SHA-256 multi-kind fixture: 16 blobs, 1 tree, 2 commits, and 1 annotated tag.
  fn sha256_multi_kind_fixture() -> (Vec<FixtureObject>, Vec<FixtureObject>, ObjectId) {
    let mut blobs = Vec::new();
    let mut tree_bytes = Vec::new();
    for idx in 0..16usize {
      let blob = make_sha256_object(Kind::Blob, format!("sha256-blob-{idx:04}\n").into_bytes());
      tree_bytes.extend_from_slice(format!("100644 s{idx:04}.txt\0").as_bytes());
      tree_bytes.extend_from_slice(blob.id.as_bytes());
      blobs.push(blob);
    }
    let tree = make_sha256_object(Kind::Tree, tree_bytes);
    let c0 = make_sha256_object(
      Kind::Commit,
      format!(
        "tree {}\nauthor A <a@e> 100 +0000\ncommitter A <a@e> 100 +0000\n\nsha256-c0\n",
        tree.id
      )
      .into_bytes(),
    );
    let c1 = make_sha256_object(
      Kind::Commit,
      format!(
        "tree {}\nparent {}\nauthor A <a@e> 101 +0000\ncommitter A <a@e> 101 +0000\n\nsha256-c1\n",
        tree.id, c0.id
      )
      .into_bytes(),
    );
    let tag = make_sha256_object(
      Kind::Tag,
      format!(
        "object {}\ntype commit\ntag sha256-v1\ntagger A <a@e> 102 +0000\n\nt\n",
        c1.id
      )
      .into_bytes(),
    );
    let tip = c1.id;
    let packed = blobs[..8].to_vec();
    let mut loose = blobs[8..].to_vec();
    loose.extend([tree, c0, c1, tag]);
    (packed, loose, tip)
  }

  /// A-722, §4.17.2. Do: stage and commit a mixed pack-placed + loose `ObjectFormat::Sha256` push
  /// spanning all four kinds under unit stepping (`quantum.ns == 0`), comparing the staged fork
  /// against the reference oracle before committing. Expect: byte-for-byte oracle parity, every
  /// packed and loose SHA-256 object readable after `commit`, and zero store leaks on release.
  #[test]
  fn staging_sha256_mixed_loose_and_pack_placed_matches_oracle_and_commits() {
    let (packed, loose, tip) = sha256_multi_kind_fixture();
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha256);
    let naming = repo.naming();
    let mut push = Push::new(ObjectFormat::Sha256);
    let pack = crate::pack::of_whole(
      ObjectFormat::Sha256,
      packed.iter().map(|o| (o.kind, o.bytes.as_slice())),
    )
    .unwrap();
    push.extend_pack(&mut store, &pack).unwrap();
    for (idx, object) in packed.iter().enumerate() {
      let incoming = Incoming {
        kind: object.kind,
        claimed: Some(object.id),
        content: &object.bytes,
        depth: 0,
      };
      push
        .admit_placed_named_with_entry::<Infallible>(
          &store,
          (incoming, 12u64 + u64::try_from(idx).unwrap() * 32),
          object.id,
          (24, 100 + u32::try_from(idx).unwrap(), None),
        )
        .unwrap();
    }
    for object in &loose {
      push
        .admit::<_, Infallible>(
          &mut store,
          &naming,
          Incoming {
            kind: object.kind,
            claimed: Some(object.id),
            content: &object.bytes,
            depth: 0,
          },
        )
        .unwrap();
    }

    drive_to_end(&mut repo, &mut store, &mut push, 0);
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    let expected_rows = u64::try_from((packed.len() + loose.len()) * 2).unwrap();
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 8);
    ref_fork.release(&mut store).unwrap();
    push.set_staged(staged);

    let mv = repo.admit(&store, &push, 1, Some(tip)).unwrap();
    repo.commit(&mut store, &mut push, &[mv]).unwrap();
    for object in packed.iter().chain(loose.iter()) {
      assert!(
        repo.object(&store, &object.id).is_some(),
        "missing SHA-256 object {}",
        object.id
      );
    }
    repo.release(&mut store).unwrap();
    assert_eq!(
      (store.is_empty(), store.used(), store.charged()),
      (true, 0, 0)
    );
  }

  /// Asserts that small pushes (`count` objects) on macOS arm64's 256 KiB window complete in
  /// strictly 1 turn at `500 µs` quantum with zero extra filter-prep or pre-flush turns.
  fn assert_small_push_single_turn_256k(count: usize) {
    let window_256k: usize = 256 << 10;
    let budget_64g: u64 = 64u64 << 30;
    let quantum_500us: u64 = 500_000;
    let blobs = make_sha1_blobs(&format!("small-{count}"), count);
    let mut store = ContentStore::new(budget_64g, window_256k).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, &blobs, &[]);
    let turns = drive_to_end(&mut repo, &mut store, &mut push, quantum_500us);
    assert_eq!(
      turns, 1,
      "small {count}-object push on 256 KiB window must finish in strictly 1 turn"
    );
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert!(store.is_empty());
  }

  /// Steps `Step::Rows` unit-by-unit until the first zero-store-delta filter-prep turn runs.
  fn step_until_filter_prep_turn(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &mut Push,
    staging: &mut super::Staging,
  ) -> bool {
    let mut clock = StepClock(0);
    while matches!(staging.step, super::Step::Rows { .. }) {
      let used_before = store.used();
      let done = repo
        .stage_turn(
          store,
          push,
          staging,
          Quantum {
            clock: &mut clock,
            ns: 0,
          },
        )
        .unwrap();
      assert!(!done);
      if store.used() == used_before {
        return true;
      }
    }
    false
  }

  /// Exercises abandoning `Staging` mid-`prepare_filter_chunk` and confirms exact store recovery.
  fn assert_abandon_mid_filter_prep(blobs: &[FixtureObject]) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, blobs, &[]);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      matches!(step, super::Step::Forking)
    });
    let before_abort = (store.used(), store.charged(), store.census());
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      matches!(step, super::Step::Rows { .. })
    });
    assert!(matches!(
      &staging.step,
      super::Step::Rows { builder, .. } if builder.needs_filter_prep(&store)
    ));
    assert!(
      step_until_filter_prep_turn(&mut repo, &mut store, &mut push, &mut staging),
      "non-vacuity: 300-object push on 256 B window must hit filter pre-warming before table 0 flush"
    );
    staging.abandon(&mut store).unwrap();
    assert_eq!(
      (store.used(), store.charged(), store.census()),
      before_abort
    );
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert!(store.is_empty());
  }

  /// Counts cooperative filter-prep unit turns before table 0 flushes and checks oracle parity.
  fn assert_chunked_filter_prep_oracle(blobs: &[FixtureObject]) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, blobs, &[]);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      matches!(step, super::Step::Rows { .. })
    });
    let mut unit_clock = StepClock(0);
    let mut prep_turns = 0usize;
    while let super::Step::Rows { at, builder, .. } = &staging.step {
      if builder.flushed_tables() > 0 {
        break;
      }
      let at_before = *at;
      let used_before = store.used();
      let done = repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut unit_clock,
            ns: 0,
          },
        )
        .unwrap();
      assert!(!done);
      let same_row = matches!(&staging.step, super::Step::Rows { at, .. } if *at == at_before);
      if same_row && store.used() == used_before {
        prep_turns += 1;
      }
    }
    assert!(
      prep_turns >= 2,
      "expected >= 2 cooperative filter-prep turns before table-0 flush, got {prep_turns}"
    );
    while !repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut unit_clock,
          ns: u64::MAX,
        },
      )
      .unwrap()
    {}
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    let expected_rows = u64::try_from(blobs.len() * 2).unwrap();
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 10);
    push.set_staged(staged);
    cleanup_oracle_run(repo, store, push, ref_fork);
  }

  /// Deterministic test clock returning `0` for `zero_reads` samples, then stepping through
  /// `after` (repeating the final timestamp once exhausted).
  struct ScriptClock<'a> {
    zero_reads: usize,
    after: &'a [u64],
    idx: usize,
  }

  impl Clock for ScriptClock<'_> {
    fn now_ns(&mut self) -> u64 {
      if self.zero_reads > 0 {
        self.zero_reads -= 1;
        return 0;
      }
      let now = self
        .after
        .get(self.idx)
        .copied()
        .or_else(|| self.after.last().copied())
        .unwrap_or(0);
      if self.idx + 1 < self.after.len() {
        self.idx += 1;
      }
      now
    }
  }

  /// Runs one non-terminal staging turn with `clock` and `quantum_ns` and returns `(at, flushed)`
  /// from `Step::Rows`.
  fn run_rows_turn(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &mut Push,
    staging: &mut super::Staging,
    clock: &mut dyn Clock,
    quantum_ns: u64,
  ) -> (usize, u64) {
    let done = repo
      .stage_turn(
        store,
        push,
        staging,
        Quantum {
          clock,
          ns: quantum_ns,
        },
      )
      .unwrap();
    assert!(!done);
    let super::Step::Rows { at, builder, .. } = &staging.step else {
      panic!("expected Step::Rows, got {:?}", staging.step);
    };
    (*at, builder.flushed_tables())
  }

  /// Exercises 256 KiB pre-flush yielding on both `transition_cap` (table 0) and adaptive
  /// `flush_ns` below `transition_cap` (table 1), then checks exact oracle parity.
  fn assert_256k_pre_flush_and_adaptive_flush_ns() {
    let window_256k: usize = 256 << 10;
    let budget_64g: u64 = 64u64 << 30;
    let quantum_500us: u64 = 500_000;
    let blobs = make_sha1_blobs("win256k", 6_500);
    let mut store = ContentStore::new(budget_64g, window_256k).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_blobs_and_tags_placed(&mut store, &blobs, &[]);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      matches!(step, super::Step::Rows { .. })
    });

    // 1. Batch 12 hits table 0's boundary at t = 300 us (>= transition_cap 250 us): yields before flush.
    let mut pre0 = DeadlineClock {
      zero_reads: 12,
      deadline: 300_000,
    };
    let (at0, flushed0) = run_rows_turn(
      &mut repo,
      &mut store,
      &mut push,
      &mut staging,
      &mut pre0,
      quantum_500us,
    );
    assert!(
      at0 > 2_047,
      "non-vacuity: batch 12 must buffer into table 0"
    );
    assert_eq!(
      flushed0, 0,
      "must yield before table-0 flush past transition_cap"
    );

    // 2. Fresh turn flushes table 0 in 350 us and records flush_ns = 350 us.
    let mut flush0 = ScriptClock {
      zero_reads: 1,
      after: &[350_000, quantum_500us],
      idx: 0,
    };
    let (_, flushed_after0) = run_rows_turn(
      &mut repo,
      &mut store,
      &mut push,
      &mut staging,
      &mut flush0,
      quantum_500us,
    );
    assert_eq!(flushed_after0, 1);

    // 3. Table 1 boundary at t = 200 us (< 250 us transition_cap, remaining 300 us < 350 us): yields.
    let mut pre1 = DeadlineClock {
      zero_reads: 12,
      deadline: 200_000,
    };
    let (_, flushed_pre1) = run_rows_turn(
      &mut repo,
      &mut store,
      &mut push,
      &mut staging,
      &mut pre1,
      quantum_500us,
    );
    assert_eq!(
      flushed_pre1, 1,
      "adaptive flush_ns must yield before table-1 flush when remaining < measured flush time"
    );

    // 4. Fresh turn starts at t = 0 (allow_flush = true) and flushes table 1 cleanly.
    let mut flush1 = DeadlineClock {
      zero_reads: 1,
      deadline: quantum_500us,
    };
    let (_, flushed_after1) = run_rows_turn(
      &mut repo,
      &mut store,
      &mut push,
      &mut staging,
      &mut flush1,
      quantum_500us,
    );
    assert_eq!(flushed_after1, 2);

    let mut finish_clock = StepClock(0);
    while !repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut finish_clock,
          ns: u64::MAX,
        },
      )
      .unwrap()
    {}
    let staged = push.take_staged().unwrap();
    let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
    let expected_rows = u64::try_from(blobs.len() * 2).unwrap();
    assert_staged_matches_oracle(&store, &staged, &ref_fork, expected_rows, 3);
    push.set_staged(staged);
    cleanup_oracle_run(repo, store, push, ref_fork);
  }

  /// A-722, A-928, R9. Do: (1) stage 6,500 pack-placed blobs on macOS arm64's 256 KiB window at
  /// `500 µs` quantum with deterministic clocks exercising both `transition_cap` and adaptive
  /// `flush_ns` pre-flush yields; (2) exercise cooperative chunked `KeyFilter` pre-warming and
  /// mid-prep `abandon` on a 300-object push; (3) stage small pushes (`1`, `10`, `200` objects) on
  /// the 256 KiB window. Expect: both pre-flush guards yield before flushing and flush cleanly on
  /// the next fresh turn, chunked filter prep runs in bounded turns with zero leaks on abandon and
  /// byte-for-byte oracle parity, and small pushes finish in strictly 1 turn.
  #[test]
  fn staging_pre_flush_yields_past_transition_cap_and_prewarms_large_filter_chunks() {
    assert_256k_pre_flush_and_adaptive_flush_ns();
    let prep_blobs = make_sha1_blobs("prep-blob", 300);
    assert_abandon_mid_filter_prep(&prep_blobs);
    assert_chunked_filter_prep_oracle(&prep_blobs);
    assert_small_push_single_turn_256k(1);
    assert_small_push_single_turn_256k(10);
    assert_small_push_single_turn_256k(200);
  }

  /// W11-A (`tests-assert-behaviour`): verifies `predecessor_id` handles all-zero ids, single-byte
  /// decrement, multi-byte borrow across zero runs, and max ids across both SHA-1 (20 B) and
  /// SHA-256 (32 B), and that `rows_placed_batch` stages sparse fresh objects separated by large
  /// duplicate gaps bit-for-bit identically to the reference oracle across single-unit turns.
  #[test]
  fn predecessor_id_and_sparse_duplicate_gap_staging_match_oracle() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
      let n = format.raw_len();
      let zero = ObjectId::null(format);
      assert_eq!(super::predecessor_id(zero), None);

      let mut one_bytes = vec![0u8; n];
      one_bytes[n - 1] = 1;
      let one = ObjectId::from_bytes(format, &one_bytes).unwrap();
      assert_eq!(super::predecessor_id(one), Some(zero));

      let mut borrow_bytes = vec![0u8; n];
      borrow_bytes[0] = 0x10;
      let borrow_id = ObjectId::from_bytes(format, &borrow_bytes).unwrap();
      let mut expected = vec![0xFFu8; n];
      expected[0] = 0x0F;
      let expected_id = ObjectId::from_bytes(format, &expected).unwrap();
      assert_eq!(super::predecessor_id(borrow_id), Some(expected_id));
      assert!(expected_id < borrow_id);

      let max_id = ObjectId::from_bytes(format, &vec![0xFFu8; n]).unwrap();
      let mut max_prev = vec![0xFFu8; n];
      max_prev[n - 1] = 0xFE;
      assert_eq!(
        super::predecessor_id(max_id),
        ObjectId::from_bytes(format, &max_prev)
      );
    }

    // Seed 120 already-indexed blobs, then push a pack containing all 120 duplicates plus 5 fresh
    // blobs scattered across the id space; stage with quantum=0 (1 unit/turn) and quantum=MAX
    // and assert exact oracle parity.
    let base_blobs = make_sha1_blobs("dup-base", 120);
    let mut mixed = base_blobs.clone();
    mixed.extend(make_sha1_blobs("sparse-fresh", 5));
    for quantum_ns in [0u64, u64::MAX] {
      let mut store = ContentStore::new(1 << 24, 1 << 12).unwrap();
      let mut repo = Repository::new(ObjectFormat::Sha1);
      let mut seed = admit_packed_objects(&mut store, &base_blobs);
      repo.seal(&store, &mut seed).unwrap();
      repo.stage(&mut store, &mut seed).unwrap();
      let mv = repo
        .admit(&store, &seed, 1, Some(base_blobs[0].id))
        .unwrap();
      repo.commit(&mut store, &mut seed, &[mv]).unwrap();

      let mut push = admit_packed_objects(&mut store, &mixed);
      let mut staging = repo.sealing(&mut store, &mut push).unwrap();
      let mut clock = StepClock(0);
      while !repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: quantum_ns,
          },
        )
        .unwrap()
      {}
      let staged = push.take_staged().unwrap();
      let ref_fork = build_reference_fork(&mut repo, &mut store, &push, &staged);
      assert_staged_matches_oracle(&store, &staged, &ref_fork, 10, 1);
      push.set_staged(staged);
      cleanup_oracle_run(repo, store, push, ref_fork);
    }
  }
}
