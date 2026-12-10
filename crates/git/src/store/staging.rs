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
//! **Beside the shard.** Three parts of the work read nothing of the store: putting a pack's objects in the order of
//! their ids, building the run's tables, framed and hashed, and numbering the commits. Where the owner lends
//! [`Helpers`] ([`Staging::helped_by`]) the first two run there, a bucket's or a table's worth a job, their answers
//! taken in the order the jobs were handed while the turns go on; where it lends none, the same work runs in the turns.
//! The position rows are all of one shape, so a table's worth of them is known by count and a job takes their ids
//! alone; an object row's length is its own, but its shape alone tells it ([`RowLengths`]), and it names positions only
//! the turns read, so the turns resolve it and gather the rows up to where a table ends ([`ResolvedRows`]), and the job
//! encodes them. The last rows of objects, which fill no table, go to the run's own builder, where the first position
//! rows join them. The order and the tables are the same either way, and whatever the helpers do meanwhile: their width
//! is read afresh at each job, and one job goes out even where it is none, so a staging whose helpers are gone goes on
//! as its own turns would.
//!
//! **The commits' numbers** are one job, not a table's worth of one, since a commit's number needs its parents': the
//! owner takes it whole ([`Repository::number_apart`], [`Staging::take_numbering`]) with the commits it numbers, which
//! nothing before the first object row reads, and the turn before that row takes them back. A pack sends a commit after
//! what it names as often as before, so the job begins once the pack is whole. It reads no row: the numbers of the
//! parents the repository holds are read for it first, a parent a unit ([`Step::Above`]), and the turn that has read
//! the last of them ends there ([`Step::Offering`]), so the owner takes the job before a turn sorts or numbers anything.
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

use core::task::{Context, Poll};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};

use slates_vcs::IndexRefused;
use slates_vcs::index::{
  HelperAnswer, HelperJob, Helpers, PrebuiltTable, SortedRunBuilder, TableRows, Taken,
};
use slates_vcs::table::{TABLE_FRAME_BYTES, body_len, row_len};
use slates_vcs::{ContentId, ContentRefused, ContentStore, Index, NewRow};

use super::super::hook_view::Quantum;
use super::super::learn::Clock;
use super::super::naming::kind_of;
use super::super::push::{
  Commits, PackEntry, Push, RADIX_BUCKETS, RadixOrder, Staged, StoredAt, sorted_places,
};
use super::super::rows;
use super::{
  GenerationMap, ObjectIdBuildHasher, PositionMap, Repository, StoreRefused, number_all,
  number_from,
};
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

/// The helpers a staging's owner lent it, for one batch of a turn.
type Beside<'h> = Option<&'h mut (dyn Helpers + 'static)>;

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

  /// `kind`'s slot.
  fn slot(&self, kind: Kind) -> u64 {
    match kind {
      Kind::Commit => self.commit,
      Kind::Tree => self.tree,
      Kind::Blob => self.blob,
      Kind::Tag => self.tag,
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
    if matches!(
      outcome,
      BatchOutcome::Transitioned | BatchOutcome::Offered | BatchOutcome::Ended
    ) {
      self.stride = 1;
    }
    if matches!(
      outcome,
      BatchOutcome::YieldForFlush | BatchOutcome::Waiting | BatchOutcome::Offered
    ) {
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
      BatchOutcome::OffStride => {}
      BatchOutcome::Transitioned => return now >= self.transition_cap,
      BatchOutcome::YieldForFlush
      | BatchOutcome::Waiting
      | BatchOutcome::Offered
      | BatchOutcome::Ended => return true,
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
  /// Executed one bounded unit of another kind than `stride` counts (a chunk of table 0's [`KeyFilter`] pre-warmed
  /// while more remain, a table handed to a helper or adopted from one); preserves `stride` and yields once the turn
  /// deadline is reached.
  OffStride,
  /// Nothing to do until a helper ends a job: yields at once, its stride kept.
  Waiting,
  /// The push's commits are ready to be numbered beside the turns ([`Step::Offering`]): yields at once, whatever the
  /// quantum has left, so the owner may take them before the next unit.
  Offered,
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
  if let Some(outcome) = warm_filter(store, builder)? {
    return Ok(PreFlush::Stop(outcome));
  }
  if !allow_flush {
    return Ok(PreFlush::Stop(BatchOutcome::YieldForFlush));
  }
  Ok(PreFlush::Push)
}

/// Pre-warms one bounded chunk of the [`KeyFilter`] the run's table 0 brings with it, where that table is still to come
/// and the filter is longer than a window; none once it is ready.
fn warm_filter(
  store: &ContentStore,
  builder: &mut SortedRunBuilder,
) -> Result<Option<BatchOutcome>, StoreRefused> {
  if builder.flushed_tables() > 0 || !builder.needs_filter_prep(store) {
    return Ok(None);
  }
  let more = builder.prepare_filter_chunk(store, store.window())?;
  Ok(Some(if more {
    BatchOutcome::OffStride
  } else {
    BatchOutcome::Transitioned
  }))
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
  /// The threads that sort its objects and build its run's tables beside the shard (module docs); none where its turns
  /// do.
  helpers: Option<Box<dyn Helpers>>,
  /// Whether its last turn ended with nothing to do until a helper ends a job.
  waiting: bool,
  /// Where its push's commits' generation numbers are made.
  numbers: Numbers,
  /// The commits numbered on a thread beside the shard ([`Staging::numbered_apart`]).
  numbered_apart: u64,
}

/// Where the generation numbers of a push's commits are made.
#[derive(Debug, Default)]
enum Numbers {
  /// In the turns ([`Step::Generations`]), or made already.
  #[default]
  Turns,
  /// On any thread the owner gives the job to ([`Staging::take_numbering`]), the numbers of the parents the push does
  /// not bring read here for it; in the turns, where it is not taken before they come to number them.
  Ready(GenerationMap),
  /// On that thread, which sends the commits back here.
  Out(Receiver<Numbered>),
}

/// A push's commits as the thread that numbered them sends them back, or with its refusal at a parent nobody holds.
type Numbered = (Commits, Result<(), StoreRefused>);

/// Shape: a push's numbering answers once.
const NUMBERED_ANSWERS: usize = 1;

/// Outcome of inspecting one slot in [`Step::PositionRows`].
enum SlotStep {
  /// Inspected one slot without completing the active kind.
  Advanced,
  /// Completed the active kind (`emitted >= need` or `scan_at >= fresh.len()`).
  KindDone,
  /// Stopped before pushing a flushing `b'p'` row so `TurnPace` checks the clock or pre-warms
  /// table 0's [`KeyFilter`].
  Stop(BatchOutcome),
  /// Stopped before a row that begins a table, the helpers to build it and every table after it.
  Cut,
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

  /// Takes the ids of the rows next in position order from `fresh`, each kind's run in `kinds` in turn, into `ids` until
  /// it holds `rows`, looking at up to `slots` slots: whether every row is taken.
  fn collect(
    &mut self,
    fresh: &[FreshItem],
    kinds: &[(u64, u64, Kind)],
    ids: &mut Vec<ObjectId>,
    (rows, slots): (usize, usize),
  ) -> bool {
    for _ in 0..slots {
      let Some(&(start, end, kind)) = kinds.get(self.kind_at) else {
        return true;
      };
      if ids.len() >= rows {
        return false;
      }
      let item = fresh
        .get(self.scan_at)
        .filter(|_| self.emitted < end.saturating_sub(start));
      let Some(item) = item else {
        self.next_kind();
        continue;
      };
      if item.kind == kind {
        ids.push(item.id);
        self.emitted = self.emitted.saturating_add(1);
      }
      self.scan_at = self.scan_at.saturating_add(1);
    }
    self.kind_at >= kinds.len()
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
    (ran, allow_flush, helped): (usize, bool, bool),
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
      if helped && builder.will_flush_next(store.window(), key.len(), 0, payload.len()) {
        return Ok(SlotStep::Cut);
      }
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

/// What a turn does next of a run's rows whose tables the helpers build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApartStep {
  /// Gathers the next table's rows.
  Gather,
  /// Hands the rows gathered, a table's, to a helper.
  Hand,
  /// Waits for the oldest table out.
  Wait,
  /// Every row is gathered and every table handed over adopted: what is gathered still fills no table.
  Rest,
}

/// The tables of a run out to be built by the helpers, in the run's order.
#[derive(Debug, Default)]
struct TablesOut {
  /// How many are out.
  out: usize,
  /// What they and the rows gathered for the next charge the store until they are adopted, a window each: a table's
  /// most.
  charged: u64,
}

impl TablesOut {
  /// Charges `store` for one more table: whether it may be made beside those out. One always may, so a store with no
  /// room to spare builds them one after another, as its own turns would.
  fn admit(&mut self, store: &mut ContentStore) -> bool {
    let window = crate::to_u64(store.window());
    let charged = store.charge(window).is_ok();
    if charged {
      self.charged = self.charged.saturating_add(window);
    }
    charged || self.out == 0
  }

  /// Whether helpers `width` wide have room for one more table: one always, whatever their width ([`Helpers::hand`]).
  fn has_room(&self, width: usize) -> bool {
    self.out < width.max(1)
  }

  /// Hands `job`, which builds the next table, to `helpers`.
  fn hand(&mut self, helpers: &mut (dyn Helpers + 'static), job: HelperJob) {
    helpers.hand(job);
    self.out = self.out.saturating_add(1);
  }

  /// Adopts the oldest table out into `builder`'s run, where its helper has built it: the rows it was gathered in,
  /// emptied, or none where none is built yet.
  fn adopt(
    &mut self,
    store: &mut ContentStore,
    helpers: &mut (dyn Helpers + 'static),
    builder: &mut SortedRunBuilder,
  ) -> Result<Option<TableRows>, StoreRefused> {
    if self.out == 0 {
      return Ok(None);
    }
    let Some(answer) = answered(helpers)? else {
      return Ok(None);
    };
    let HelperAnswer::Tables(tables, rows) = answer else {
      return Err(IndexRefused::LayerMissing.into());
    };
    self.out = self.out.saturating_sub(1);
    self.give_back(store, false)?;
    for table in &tables? {
      self.adopt_one(store, builder, table)?;
    }
    Ok(Some(rows))
  }

  /// Adopts `table` into `builder`'s run. A store with no room for it beside what the tables still out charge lets
  /// those charges go first, so it refuses nothing the turns alone would have put there.
  fn adopt_one(
    &mut self,
    store: &mut ContentStore,
    builder: &mut SortedRunBuilder,
    table: &PrebuiltTable,
  ) -> Result<(), StoreRefused> {
    let table = core::slice::from_ref(table);
    match builder.adopt_prebuilt_tables(store, table) {
      Err(IndexRefused::Content(ContentRefused::OverBudget { .. })) if self.charged > 0 => {
        self.give_back(store, true)?;
        builder.adopt_prebuilt_tables(store, table)?;
      }
      adopted => adopted?,
    }
    Ok(())
  }

  /// Gives back what one table out charged, as it is adopted, or every one's where `all` are given up.
  fn give_back(&mut self, store: &mut ContentStore, all: bool) -> Result<(), StoreRefused> {
    let given = if all {
      self.charged
    } else {
      self.charged.min(crate::to_u64(store.window()))
    };
    self.charged = self.charged.saturating_sub(given);
    store
      .discharge(given)
      .map_err(|refused| IndexRefused::from(refused).into())
  }
}

/// The position rows whose tables the helpers build, from the row that began the first of them on.
#[derive(Debug)]
struct PositionsApart {
  /// The rows a table holds.
  rows: usize,
  /// The position of the first row in `ids`.
  first: u64,
  /// The ids of the rows of the next table, in position order, as far as they are taken.
  ids: Vec<ObjectId>,
  /// Whether every row is taken.
  taken: bool,
  /// The tables out to be built.
  tables: TablesOut,
}

impl PositionsApart {
  /// What comes next, the helpers `width` wide. Every row is in a table adopted at [`ApartStep::Rest`]: none is left
  /// gathered, to be taken, or out.
  fn next(&mut self, store: &mut ContentStore, width: usize) -> ApartStep {
    if !self.taken && self.ids.len() < self.rows {
      return ApartStep::Gather;
    }
    if self.ids.is_empty() {
      return if self.taken && self.tables.out == 0 {
        ApartStep::Rest
      } else {
        ApartStep::Wait
      };
    }
    if self.tables.has_room(width) && self.tables.admit(store) {
      ApartStep::Hand
    } else {
      ApartStep::Wait
    }
  }
}

/// A new object's row as the turns resolve it: what its entry is a delta against by the position that was given, so the
/// thread that encodes it reads neither the push nor the store. What a commit or a tag names lies beside it, as words
/// ([`Repository::names_into`]).
#[derive(Clone, Copy, Debug)]
struct ResolvedRow {
  /// The object, at its position.
  object: FreshItem,
  /// Its length.
  len: u64,
  /// Its entry in the push's pack; none for one held whole.
  pack: Option<rows::PackedRow>,
}

impl ResolvedRow {
  /// Encodes its payload into `payload`, the object naming `words`, and answers its key.
  fn encode_into(&self, words: &[u64], payload: &mut Vec<u8>) -> rows::RowKey {
    let FreshItem { id, kind, position } = self.object;
    let (commit, tag_target) = match (kind, words) {
      (Kind::Commit, [tree, date, generation, parents @ ..]) => {
        (Some((*tree, *date, *generation, parents)), None)
      }
      (Kind::Tag, [target]) => (None, Some(*target)),
      _ => (None, None),
    };
    rows::encode_parts_into(
      (kind, self.len, position),
      self.pack,
      commit,
      tag_target,
      payload,
    );
    rows::object_key(&id)
  }
}

/// Where a row of [`ResolvedRows`] ends among the words and the contents its table's rows name.
#[derive(Clone, Copy, Debug)]
struct ResolvedEnd {
  /// The end of its words.
  words: usize,
  /// Its content's place.
  content: usize,
}

/// The object rows of one table, resolved by the turns in the ids' order, for any thread to encode and build the table
/// of. What they take is not all a table out is charged for ([`TablesOut`], a window): one of an object in a pack takes no
/// more here than in its table (a SHA-1 blob's 112 bytes against 115), but one of an object held whole, its content named
/// by it alone, takes 144 against 83; and from its building until the answer is taken the table stands beside the same
/// rows encoded, as [`TableRows`] builds it and brings its buffers back.
#[derive(Debug, Default)]
struct ResolvedRows {
  /// The rows, and where each ends in what follows.
  rows: Vec<(ResolvedRow, ResolvedEnd)>,
  /// What their commits and tags name, one row's words after another's.
  words: Vec<u64>,
  /// The contents they lie in, one they share with the row before them once.
  contents: Vec<ContentId>,
  /// The bytes they take in their table.
  bytes: usize,
}

impl ResolvedRows {
  /// None yet, with room for as many as `last` held: the next table's are about as many.
  fn as_long_as(last: &ResolvedRows) -> ResolvedRows {
    let mut next = ResolvedRows::default();
    let _ = next.rows.try_reserve(last.rows.len());
    let _ = next.words.try_reserve(last.words.len());
    next
  }

  /// Takes `row`, naming `words` and lying in `content`, `row_bytes` long in a table.
  fn push(&mut self, row: ResolvedRow, (words, content): (&[u64], ContentId), row_bytes: usize) {
    if self.contents.last() != Some(&content) {
      self.contents.push(content);
    }
    self.words.extend_from_slice(words);
    let end = ResolvedEnd {
      words: self.words.len(),
      content: self.contents.len().saturating_sub(1),
    };
    self.rows.push((row, end));
    self.bytes = self.bytes.saturating_add(row_bytes);
  }

  /// The row at `at` with the words it names and the content it lies in; none past the last.
  fn row(&self, at: usize) -> Option<(&ResolvedRow, &[u64], &[ContentId])> {
    let (row, end) = self.rows.get(at)?;
    let from = at
      .checked_sub(1)
      .and_then(|before| self.rows.get(before))
      .map_or(0, |(_, before)| before.words);
    let words = self.words.get(from..end.words)?;
    let content = self
      .contents
      .get(end.content..end.content.saturating_add(1))?;
    Some((row, words, content))
  }

  /// Encodes the rows into `encoded`, emptied first, and builds the table they fill in a store of `window` bytes: the
  /// answer brings `encoded` back, its rows those encoded here. Refused where they do not fit one table, the turns having
  /// cut them past where the run's builder would.
  fn build(&self, window: usize, mut encoded: TableRows) -> HelperAnswer {
    encoded.clear();
    let mut payload = Vec::new();
    for at in 0..self.rows.len() {
      let Some((row, words, contents)) = self.row(at) else {
        return HelperAnswer::Tables(Err(IndexRefused::LayerMissing), encoded);
      };
      let key = row.encode_into(words, &mut payload);
      let gathered = encoded.gather(
        window,
        NewRow {
          key: &key,
          contents,
          payload: &payload,
        },
      );
      if gathered != Ok(true) {
        let refused = gathered.err().unwrap_or(IndexRefused::LayerMissing);
        return HelperAnswer::Tables(Err(refused), encoded);
      }
    }
    HelperAnswer::Tables(encoded.build(window), encoded)
  }
}

/// The bytes an object row takes in a table, by its type and whether it lies in a pack: what cuts a table's rows before
/// any of them is encoded. Read off the encoder itself ([`RowLengths::measured`]), so a row's format is written once.
#[derive(Clone, Copy, Debug)]
struct RowLengths {
  /// Of an object held whole, a commit's without parents.
  whole: KindSlots,
  /// Of one in a pack, a commit's without parents.
  packed: KindSlots,
  /// What each parent adds.
  parent: u64,
}

impl RowLengths {
  /// What the encoder's rows of each shape take, the objects' ids as long as `id`; none past the integers.
  fn measured(id: &ObjectId) -> Option<RowLengths> {
    let key_len = rows::object_key(id).as_ref().len();
    let mut payload = Vec::new();
    let mut taken = |kind: Kind, pack: Option<rows::PackedRow>, parents: &[u64]| {
      let commit = (kind == Kind::Commit).then_some((0, 0, 0, parents));
      rows::encode_parts_into((kind, 0, 0), pack, commit, None, &mut payload);
      let one_content = body_len(1, payload.len())?;
      row_len(key_len, one_content).map(crate::to_u64)
    };
    let entry = rows::PackedRow {
      offset: 0,
      len: 0,
      crc: 0,
      base: None,
    };
    let (mut whole, mut packed) = (KindSlots::default(), KindSlots::default());
    for (kind, _) in KindSlots::default().ordered() {
      *whole.slot_mut(kind) = taken(kind, None, &[])?;
      *packed.slot_mut(kind) = taken(kind, Some(entry), &[])?;
    }
    let parent = taken(Kind::Commit, None, &[0])?.checked_sub(whole.commit)?;
    Some(RowLengths {
      whole,
      packed,
      parent,
    })
  }

  /// What `row`, naming `words`, takes; none past the integers.
  fn of(&self, row: &ResolvedRow, words: &[u64]) -> Option<usize> {
    let shape = if row.pack.is_some() {
      &self.packed
    } else {
      &self.whole
    };
    let parents = match (row.object.kind, words) {
      (Kind::Commit, [_, _, _, parents @ ..]) => crate::to_u64(parents.len()),
      _ => 0,
    };
    let taken = shape
      .slot(row.object.kind)
      .checked_add(self.parent.checked_mul(parents)?)?;
    usize::try_from(taken).ok()
  }
}

/// The object rows whose tables the helpers build: each resolved by the turns, in the ids' order, and gathered up to
/// where its table ends, then encoded where the table is built.
#[derive(Debug)]
struct ObjectsApart {
  /// The rows gathered for the next table.
  next: ResolvedRows,
  /// What a row of each shape takes.
  lengths: RowLengths,
  /// Whether they fill it: the next object's row begins the table after it.
  full: bool,
  /// Of the last rows, which fill no table, how many the run's own builder has.
  rest: usize,
  /// The encoded rows of a table adopted, for their buffers to encode the next in.
  spare: TableRows,
  /// The tables out to be built.
  tables: TablesOut,
}

impl ObjectsApart {
  /// None gathered yet of the rows of `fresh`; none where it names no object.
  fn of(fresh: &[FreshItem]) -> Option<ObjectsApart> {
    Some(ObjectsApart {
      next: ResolvedRows::default(),
      lengths: RowLengths::measured(&fresh.first()?.id)?,
      full: false,
      rest: 0,
      spare: TableRows::default(),
      tables: TablesOut::default(),
    })
  }

  /// What comes next, the helpers `width` wide, with objects still to resolve where `more`.
  fn next(&mut self, store: &mut ContentStore, (more, width): (bool, usize)) -> ApartStep {
    if self.full {
      return if self.tables.has_room(width) {
        ApartStep::Hand
      } else {
        ApartStep::Wait
      };
    }
    if more {
      return if !self.next.rows.is_empty() || self.tables.admit(store) {
        ApartStep::Gather
      } else {
        ApartStep::Wait
      };
    }
    if self.tables.out > 0 {
      ApartStep::Wait
    } else {
      ApartStep::Rest
    }
  }

  /// Gathers `row`, naming `words` and lying in `content`, or ends the table before it, where the run's builder would
  /// begin the next: what ends the batch, `ran` units in, where the table is full.
  fn gather(
    &mut self,
    window: usize,
    (row, words, content): (ResolvedRow, &[u64], ContentId),
    ran: usize,
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let row_bytes = self
      .lengths
      .of(&row, words)
      .ok_or(IndexRefused::RowPastWindow)?;
    let filled = TABLE_FRAME_BYTES
      .saturating_add(self.next.bytes)
      .saturating_add(row_bytes);
    self.full = !self.next.rows.is_empty() && filled > window;
    if !self.full {
      self.next.push(row, (words, content), row_bytes);
    }
    Ok(self.full.then(|| BatchOutcome::Worked(ran.max(1))))
  }

  /// Hands the rows gathered to `helpers`, to encode and build the table they fill of a store of `window` bytes.
  fn hand(&mut self, window: usize, helpers: &mut (dyn Helpers + 'static)) {
    let after = ResolvedRows::as_long_as(&self.next);
    let rows = core::mem::replace(&mut self.next, after);
    let encoded = core::mem::take(&mut self.spare);
    self.full = false;
    self
      .tables
      .hand(helpers, Box::new(move || rows.build(window, encoded)));
  }

  /// Encodes up to `stride` of the last rows into `payload` and gives them to the run's own `builder`, every table before
  /// them adopted: how many, none once it has them all.
  fn give_rest(
    &mut self,
    store: &mut ContentStore,
    (builder, payload): (&mut SortedRunBuilder, &mut Vec<u8>),
    stride: usize,
  ) -> Result<usize, StoreRefused> {
    // The builder charges each row it takes, in place of what the gathered ones were charged for.
    self.tables.give_back(store, true)?;
    let mut ran = 0_usize;
    while ran < stride
      && let Some((row, words, contents)) = self.next.row(self.rest)
    {
      let key = row.encode_into(words, payload);
      builder.push(
        store,
        NewRow {
          key: &key,
          contents,
          payload,
        },
      )?;
      self.rest = self.rest.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    Ok(ran)
  }
}

/// Where the turns put the object rows they resolve.
enum RowSink<'a> {
  /// The run's builder, each row encoded first, which flushes a table as the next row would pass it.
  Run(&'a mut SortedRunBuilder),
  /// The rows of the next table, for a helper to encode them and build it.
  Apart(&'a mut ObjectsApart),
}

impl RowSink<'_> {
  /// Takes `row`, which names `buffers`' words and lies in `content`, `ran` units into a batch that may flush a table
  /// where `allow_flush`; or leaves it, and answers what ends the batch before it.
  fn take(
    &mut self,
    store: &mut ContentStore,
    (row, content): (ResolvedRow, ContentId),
    RowBuffers { payload, words }: &mut RowBuffers,
    (ran, allow_flush): (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let builder = match self {
      RowSink::Run(builder) => builder,
      RowSink::Apart(apart) => return apart.gather(store.window(), (row, words, content), ran),
    };
    let key = row.encode_into(words, payload);
    let contents = [content];
    let lengths = (key.len(), contents.len(), payload.len());
    if let PreFlush::Stop(outcome) = check_pre_flush(store, builder, lengths, (ran, allow_flush))? {
      return Ok(Some(outcome));
    }
    builder.push(
      store,
      NewRow {
        key: &key,
        contents: &contents,
        payload,
      },
    )?;
    Ok(None)
  }

  /// The tables flushed here so far: none where the helpers build them.
  fn flushed_tables(&self) -> u64 {
    match self {
      RowSink::Run(builder) => builder.flushed_tables(),
      RowSink::Apart(_) => 0,
    }
  }
}

/// The buffers the turns resolve and encode an object row in, reused from row to row: its payload, and the words it
/// names ([`Repository::names_into`]).
#[derive(Debug, Default)]
struct RowBuffers {
  payload: Vec<u8>,
  words: Vec<u64>,
}

/// A staging's step.
#[derive(Debug)]
enum Step {
  /// The generation number of each parent the push does not bring read from the repository's rows, a parent a unit, for
  /// the thread that numbers its commits ([`Numbers::Ready`]), which reads no row. Begun only where one may
  /// ([`Repository::number_apart`]), the repository holding objects.
  Above {
    /// The next of the parents the commits name.
    next: usize,
    /// The numbers read.
    read: GenerationMap,
  },
  /// The commits ready to be numbered beside the turns ([`Numbers::Ready`]), and nothing else begun: the turn that came
  /// here ended, so the owner has had the numbering to take ([`Staging::take_numbering`]). The next turn goes on to what
  /// a seal begins with otherwise, the commits taken or not.
  Offering,
  /// The push's pack's objects put in the order of their ids (module docs): scattered into buckets an object a unit,
  /// then sorted a bucket a unit, or by the helpers. Begun only for a pack of more objects than buckets; a shorter one
  /// is sorted at the first read of it in order.
  Ordering {
    /// The objects not yet sorted.
    order: RadixOrder,
    /// The places sorted so far.
    places: Vec<u32>,
    /// The helpers' jobs out.
    out: usize,
  },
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
    /// The rows whose tables the helpers build; none where the turns do. Boxed, since no other step is as large.
    apart: Option<Box<ObjectsApart>>,
    /// What each row is resolved and encoded in.
    buffers: RowBuffers,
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
    /// The rows whose tables the helpers build, once the rows reach a table they begin.
    apart: Option<PositionsApart>,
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
  /// The staging with `helpers` to sort its objects and build its run's tables beside the shard (module docs); none, or
  /// helpers of no width, leaves both to its turns.
  pub fn helped_by(self, helpers: Option<Box<dyn Helpers>>) -> Staging {
    Staging {
      helpers: helpers.filter(|helpers| helpers.width() > 0),
      ..self
    }
  }

  /// Whether its last turn ended with nothing to do until a helper ends a job: the turns after it do nothing either
  /// until [`Staging::poll_helped`] is ready.
  pub fn is_waiting(&self) -> bool {
    self.waiting
  }

  /// Ready once the staging's next turn has something to do ([`Helpers::poll_ended`]).
  pub fn poll_helped(&mut self, waiting: &mut Context<'_>) -> Poll<()> {
    match self.helpers.as_deref_mut().filter(|_| self.waiting) {
      Some(helpers) => helpers.poll_ended(waiting),
      None => Poll::Ready(()),
    }
  }

  /// Whether it has its push's commits' numbering to give ([`Staging::take_numbering`]).
  pub fn has_numbering(&self) -> bool {
    matches!(self.numbers, Numbers::Ready(_))
  }

  /// The numbering of `push`'s commits, a job for any thread ([`Repository::number_apart`]): it takes the commits with
  /// it, and the turn before the push's first object row takes them back, numbered, or is refused as the turns that
  /// numbered them would be, or where the job was let go unrun. None where there is none to give.
  pub fn take_numbering(&mut self, push: &mut Push) -> Option<Box<dyn FnOnce() + Send>> {
    if !self.has_numbering() {
      return None;
    }
    let (back, numbered) = sync_channel(NUMBERED_ANSWERS);
    let Numbers::Ready(mut numbers) = core::mem::replace(&mut self.numbers, Numbers::Out(numbered))
    else {
      return None;
    };
    let mut commits = push.take_commits();
    Some(Box::new(move || {
      let missing = |id: &ObjectId| Err(StoreRefused::Missing { id: *id });
      let made = number_all(&commits, &mut numbers, &missing);
      commits.number(|id| numbers.get(id).copied().unwrap_or(0));
      // Not sent only where the staging is gone, and with it whoever wanted the numbers.
      let _ = back.try_send((commits, made));
    }))
  }

  /// Whether its last turn ended waiting for its commits' numbering, rather than for a job of its helpers.
  pub fn awaits_numbering(&self) -> bool {
    self.waiting
      && matches!(
        (&self.step, &self.numbers),
        (Step::Rows { .. }, Numbers::Out(_))
      )
  }

  /// The commits of its push numbered on a thread beside the shard, once they are back.
  pub fn numbered_apart(&self) -> u64 {
    self.numbered_apart
  }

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
      Step::Above { .. }
      | Step::Offering
      | Step::Ordering { .. }
      | Step::Packing
      | Step::Forking
      | Step::Sealing { .. }
      | Step::Ended => 0,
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
    Step::PositionRows {
      fork,
      builder,
      apart,
      ..
    } => abandon_run(store, (fork, builder), apart.map(|apart| apart.tables)),
    Step::Rows {
      fork,
      builder,
      apart,
      ..
    } => abandon_run(store, (fork, builder), apart.map(|apart| apart.tables)),
    Step::Sealing { fork, builder, .. } => abandon_run(store, (fork, builder), None),
    Step::Above { .. }
    | Step::Offering
    | Step::Ordering { .. }
    | Step::Generations { .. }
    | Step::Packing
    | Step::Forking
    | Step::Ended => Ok(()),
  }
}

/// Gives back a run under way: what its `tables` out charge, its builder's holds and charges, and its fork. Goes on past
/// a refusal and answers the first.
fn abandon_run(
  store: &mut ContentStore,
  (fork, builder): (Index, SortedRunBuilder),
  tables: Option<TablesOut>,
) -> Result<(), StoreRefused> {
  let charged = tables.map_or(Ok(()), |mut tables| tables.give_back(store, true));
  let built = builder.abort(store);
  let forked = fork.release(store);
  charged.and(built.and(forked).map_err(StoreRefused::from))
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
    let mut numbers = Numbers::Turns;
    Ok(Staging {
      step: ordering(push, &mut numbers),
      stride: 1,
      flush_ns: 0,
      helpers: None,
      waiting: false,
      numbers,
      numbered_apart: 0,
    })
  }

  /// `staging`, a seal just begun, with `push`'s commits to be numbered on a thread beside its turns (module docs), for
  /// an owner that gives one the job ([`Staging::take_numbering`]). Left to the turns where the staging has no helpers,
  /// and for no more commits than the sort has buckets: what the turns order whole (`Push::placed_to_order`) they
  /// number whole.
  pub fn number_apart(&self, push: &Push, staging: Staging) -> Staging {
    if staging.helpers.is_none() || push.commits().by_id().len() <= RADIX_BUCKETS {
      return staging;
    }
    let read = GenerationMap::default();
    let (step, numbers) = if self.next_position == 0 {
      // A repository of no object has no row to read: a parent the push does not bring is nowhere.
      (Step::Offering, Numbers::Ready(read))
    } else {
      (Step::Above { next: 0, read }, Numbers::Turns)
    };
    Staging {
      step,
      numbers,
      ..staging
    }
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
      helpers: None,
      waiting: false,
      numbers: Numbers::Turns,
      numbered_apart: 0,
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
      let outcome = match self.step_batch(store, push, staging, (pace.stride, pace.allow_flush())) {
        Ok(outcome) => outcome,
        Err(refused) => {
          abandon_step(&mut staging.step, store)?;
          return Err(refused);
        }
      };
      staging.waiting = matches!(outcome, BatchOutcome::Waiting);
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

  /// Runs up to `stride` units of `staging`'s step in place, or executes one transition unit at phase end.
  fn step_batch(
    &mut self,
    store: &mut ContentStore,
    push: &mut Push,
    staging: &mut Staging,
    (stride, allow_flush): (usize, bool),
  ) -> Result<BatchOutcome, StoreRefused> {
    if matches!(
      (&staging.step, &staging.numbers),
      (Step::Rows { .. }, Numbers::Out(_))
    ) {
      return take_numbered(push, staging);
    }
    let Staging {
      step,
      helpers,
      numbers,
      ..
    } = staging;
    let helpers = helpers.as_deref_mut();
    match step {
      Step::Above { .. } => Ok(self.above_batch(store, push, (step, numbers), stride)),
      Step::Offering => {
        *step = ordering(push, numbers);
        Ok(BatchOutcome::Transitioned)
      }
      Step::Ordering { .. } => {
        ordering_batch(store.window(), push, (step, helpers, numbers), stride)
      }
      Step::Generations { .. } => self.generations_batch(store, push, step, stride),
      Step::Packing => packing_step(store, push, step),
      Step::Forking => self.forking_step(store, push, step),
      Step::Fresh { .. } => self.fresh_batch(store, push, step, stride),
      Step::Positions { .. } => positions_batch(step, (stride, helpers.is_some())),
      Step::Rows { apart: Some(_), .. } => {
        self.rows_apart_batch(store, push, (step, helpers), stride)
      }
      Step::Rows { .. } => self.rows_batch(store, push, step, (stride, allow_flush)),
      Step::PositionRows { apart: Some(_), .. } => positions_apart_batch(store, (step, helpers)),
      Step::PositionRows { .. } => {
        position_rows_batch(store, step, (stride, allow_flush, helpers.is_some()))
      }
      Step::Sealing { .. } => sealing_step(store, push, step),
      Step::Ended => Ok(BatchOutcome::Ended),
    }
  }

  /// Reads the generation numbers of up to `stride` of the parents `push`'s commits name that it does not bring, and,
  /// every one read, offers its numbering ([`Step::Offering`]).
  fn above_batch(
    &self,
    store: &ContentStore,
    push: &Push,
    (step, numbers): (&mut Step, &mut Numbers),
    stride: usize,
  ) -> BatchOutcome {
    let Step::Above { next, read } = step else {
      return BatchOutcome::Ended;
    };
    let commits = push.commits();
    let mut ran = 0usize;
    while ran < stride
      && let Some(parent) = commits.named().get(*next)
    {
      if !read.contains_key(parent) && !commits.by_id().contains_key(parent) {
        let Ok(generation) = self.indexed_generation(store, parent) else {
          // The turns number the commits instead, and refuse at the parent they come to first, so a push is refused at
          // the same object whether or not its shard has helpers.
          *step = ordering(push, numbers);
          return BatchOutcome::Transitioned;
        };
        read.insert(*parent, generation);
      }
      *next = next.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    if *next < commits.named().len() {
      return BatchOutcome::Worked(ran);
    }
    *numbers = Numbers::Ready(core::mem::take(read));
    *step = Step::Offering;
    BatchOutcome::Offered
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
    let above = |id: &ObjectId| self.indexed_generation(store, id);
    let mut ran = 0usize;
    while ran < stride {
      let Some(id) = ids.get(*next).copied() else {
        break;
      };
      number_from(push.commits(), id, (&mut *done, &mut *stack), &above)?;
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
  /// walk in the order of their ids, recording compact 48-byte [`FreshItem`] entries without duplicating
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
    for (id, number) in push.placed_kinds_after(cursor.as_ref()).take(stride) {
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
    match self.resolve_rows(store, push, step, budget)? {
      Some(outcome) => Ok(outcome),
      None => transition_after_object_rows(step),
    }
  }

  /// [`Self::rows_batch`] where the helpers build the tables: the oldest one built adopted into the run, the rows of the
  /// next resolved and gathered, or those that fill it handed over; then the last rows, which fill none, given to the
  /// run's builder. The run's first table brings its filter with it, pre-warmed before the first row is gathered.
  fn rows_apart_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    (step, helpers): (&mut Step, Beside<'_>),
    stride: usize,
  ) -> Result<BatchOutcome, StoreRefused> {
    let Step::Rows {
      fresh,
      at,
      builder,
      apart: Some(apart),
      buffers,
      ..
    } = step
    else {
      return Ok(BatchOutcome::Ended);
    };
    let helpers = helpers.ok_or(IndexRefused::LayerMissing)?;
    if *at == 0
      && let Some(outcome) = warm_filter(store, builder)?
    {
      return Ok(outcome);
    }
    if let Some(rows) = apart.tables.adopt(store, helpers, builder)? {
      apart.spare = rows;
      return Ok(BatchOutcome::OffStride);
    }
    match apart.next(store, (*at < fresh.len(), helpers.width())) {
      ApartStep::Wait => Ok(BatchOutcome::Waiting),
      ApartStep::Hand => {
        apart.hand(store.window(), helpers);
        Ok(BatchOutcome::OffStride)
      }
      ApartStep::Rest => match apart.give_rest(store, (builder, &mut buffers.payload), stride)? {
        0 => transition_after_object_rows(step),
        ran => Ok(BatchOutcome::Worked(ran)),
      },
      ApartStep::Gather => {
        let gathered = self.resolve_rows(store, push, step, (stride, true))?;
        Ok(gathered.unwrap_or(BatchOutcome::Transitioned))
      }
    }
  }

  /// Resolves the rows of up to `budget.0` objects from the next on into the step's [`RowSink`]: what ended the batch,
  /// none once every object's row is there.
  fn resolve_rows(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    step: &mut Step,
    budget: (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let Step::Rows {
      fresh,
      at,
      positions,
      builder,
      apart,
      buffers,
      ..
    } = step
    else {
      return Ok(Some(BatchOutcome::Ended));
    };
    let mut sink = match apart {
      Some(apart) => RowSink::Apart(apart),
      None => RowSink::Run(builder),
    };
    let into = (&mut sink, buffers);
    match (!push.has_loose(), push.stored_pack()) {
      (true, Some((pack_id, _))) => {
        self.rows_placed_batch(store, push, pack_id, (fresh, at, positions), into, budget)
      }
      _ => self.rows_mixed_batch(store, push, (fresh, at, positions), into, budget),
    }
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
    (fresh, at, positions): (&[FreshItem], &mut usize, &PositionMap),
    (sink, buffers): (&mut RowSink<'_>, &mut RowBuffers),
    (stride, allow_flush): (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let Some(first_item) = fresh.get(*at).copied() else {
      return Ok(None);
    };
    let cursor = predecessor_id(first_item.id);
    let mut ran = 0usize;
    let mut has_external = false;
    let mut stop = None;
    let flushed_before = sink.flushed_tables();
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
          (sink, buffers),
          (ran, allow_flush),
        )? {
          stop = Some(outcome);
          break;
        }
        has_external |= external_ref;
        *at = at.saturating_add(1);
        ran = ran.saturating_add(1);
        if sink.flushed_tables() > flushed_before {
          break;
        }
      }
    }
    if has_external {
      push.note_external_ref_deltas(true);
    }
    let flushed = sink.flushed_tables() > flushed_before;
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
    (fresh, at, positions): (&[FreshItem], &mut usize, &PositionMap),
    (sink, buffers): (&mut RowSink<'_>, &mut RowBuffers),
    (stride, allow_flush): (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let mut ran = 0usize;
    let flushed_before = sink.flushed_tables();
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
        (sink, buffers),
        (ran, allow_flush),
      )? {
        return Ok(Some(outcome));
      }
      *at = at.saturating_add(1);
      ran = ran.saturating_add(1);
      if sink.flushed_tables() > flushed_before {
        break;
      }
    }
    Ok(batch_progress(ran, sink.flushed_tables() > flushed_before))
  }

  /// Resolves `object`'s `b'o'` row: its entry's base by position, and into `words` what it names
  /// ([`Repository::names_into`]).
  fn resolve_object_row(
    &self,
    store: &ContentStore,
    push: &Push,
    positions: &PositionMap,
    (object, len, entry): (FreshItem, u64, Option<InPackFresh>),
    words: &mut Vec<u64>,
  ) -> Result<ResolvedRow, StoreRefused> {
    let pack = match entry {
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
    self.names_into(store, push, positions, (&object.id, object.kind), words)?;
    Ok(ResolvedRow { object, len, pack })
  }

  /// Resolves `object`'s `b'o'` row and puts it in `sink`. Returns `Some(outcome)` when what it meets
  /// there (pre-flush pacing, table-0 filter pre-warming, a full table) stops the batch before it.
  fn try_push_object_row(
    &self,
    store: &mut ContentStore,
    push: &Push,
    positions: &PositionMap,
    (object, content, len, entry): (FreshItem, ContentId, u64, Option<InPackFresh>),
    (sink, buffers): (&mut RowSink<'_>, &mut RowBuffers),
    pacing: (usize, bool),
  ) -> Result<Option<BatchOutcome>, StoreRefused> {
    let row = self.resolve_object_row(
      store,
      push,
      positions,
      (object, len, entry),
      &mut buffers.words,
    )?;
    sink.take(store, (row, content), buffers, pacing)
  }
}

/// The step a seal of `push` begins with: its pack's objects put in order, where that is done apart, else the step after.
fn ordering(push: &Push, numbers: &mut Numbers) -> Step {
  match push.placed_to_order() {
    Some(order) => Step::Ordering {
      order,
      places: Vec::new(),
      out: 0,
    },
    None => after_ordering(push, numbers),
  }
}

/// The step after [`Step::Ordering`]: `push`'s commits numbered in the turns, or, a thread beside them having them
/// (`numbers`), the one after that.
fn after_ordering(push: &Push, numbers: &mut Numbers) -> Step {
  if matches!(numbers, Numbers::Out(_)) {
    return Step::Packing;
  }
  let mut done = match core::mem::take(numbers) {
    Numbers::Ready(read) => read,
    _ => GenerationMap::default(),
  };
  let commits = push.commits().by_id();
  let _ = done.try_reserve(commits.len());
  Step::Generations {
    ids: commits.keys().copied().collect(),
    next: 0,
    done,
    stack: Vec::new(),
  }
}

/// Takes `push`'s commits back from the thread that numbered them, and seals it: what ends the batch, where they are not
/// back yet. Refused as that thread was, or where it let them go.
fn take_numbered(push: &mut Push, staging: &mut Staging) -> Result<BatchOutcome, StoreRefused> {
  let Numbers::Out(numbered) = &staging.numbers else {
    return Ok(BatchOutcome::Transitioned);
  };
  let (commits, made) = match numbered.try_recv() {
    Ok(numbered) => numbered,
    Err(TryRecvError::Empty) => return Ok(BatchOutcome::Waiting),
    Err(TryRecvError::Disconnected) => return Err(IndexRefused::LayerMissing.into()),
  };
  staging.numbers = Numbers::Turns;
  made?;
  staging.numbered_apart = crate::to_u64(commits.by_id().len());
  push.seal_with(commits);
  Ok(BatchOutcome::Transitioned)
}

/// The next of the helpers' answers, where one has come: none while the oldest job runs, refused where its answer will
/// never come, since what it read went with it.
fn answered(helpers: &mut (dyn Helpers + 'static)) -> Result<Option<HelperAnswer>, StoreRefused> {
  match helpers.take() {
    Taken::Answered(answer) => Ok(Some(answer)),
    Taken::Running => Ok(None),
    Taken::Lost => Err(IndexRefused::LayerMissing.into()),
  }
}

/// The rows one table of a store of `window` bytes holds of the position rows of ids as long as `push`'s.
fn position_rows_a_table(window: usize, raw_len: usize) -> Option<usize> {
  let key = rows::position_key(0);
  SortedRunBuilder::rows_per_table(window, (key.len(), 0, raw_len))
}

/// Executes up to `stride` units of [`Step::Ordering`]: objects scattered, then buckets sorted here, or handed to the
/// helpers a table's worth of objects a job, as many jobs out as they are wide; then goes on to the step after.
fn ordering_batch(
  window: usize,
  push: &mut Push,
  (step, helpers, numbers): (&mut Step, Beside<'_>, &mut Numbers),
  stride: usize,
) -> Result<BatchOutcome, StoreRefused> {
  let Step::Ordering { order, places, out } = step else {
    return Ok(BatchOutcome::Ended);
  };
  let scattered = push.scatter_placed(order, stride);
  if scattered > 0 {
    return Ok(BatchOutcome::Worked(scattered));
  }
  let left = match helpers {
    Some(helpers) => {
      let least = position_rows_a_table(window, push.format().raw_len()).unwrap_or(1);
      order_beside(helpers, order, (places, out), least)?
    }
    None => order.next_buckets(1).map(|buckets| {
      places.extend(sorted_places(buckets));
      BatchOutcome::Worked(1)
    }),
  };
  if let Some(outcome) = left {
    return Ok(outcome);
  }
  push.set_placed_order(core::mem::take(places));
  *step = after_ordering(push, numbers);
  Ok(BatchOutcome::Transitioned)
}

/// One unit of [`Step::Ordering`] on the helpers: an answer taken, its places after those before it, or buckets of
/// `least` objects at least handed over, one job at a time where the helpers have no width now. None once every object
/// is sorted: no bucket is left and no job out.
fn order_beside(
  helpers: &mut (dyn Helpers + 'static),
  order: &mut RadixOrder,
  (places, out): (&mut Vec<u32>, &mut usize),
  least: usize,
) -> Result<Option<BatchOutcome>, StoreRefused> {
  if *out > 0
    && let Some(answer) = answered(helpers)?
  {
    let HelperAnswer::Sorted(sorted) = answer else {
      return Err(IndexRefused::LayerMissing.into());
    };
    places.extend(sorted);
    *out = out.saturating_sub(1);
    return Ok(Some(BatchOutcome::Worked(1)));
  }
  if *out < helpers.width().max(1)
    && let Some(buckets) = order.next_buckets(least)
  {
    helpers.hand(Box::new(move || {
      HelperAnswer::Sorted(sorted_places(buckets))
    }));
    *out = out.saturating_add(1);
    return Ok(Some(BatchOutcome::Worked(1)));
  }
  Ok((*out > 0).then_some(BatchOutcome::Waiting))
}

/// One unit of [`Step::PositionRows`] once its tables are built by the helpers: the oldest table built adopted into the
/// run, or the ids of the next one's rows taken and, once they fill it or are the last, handed over. The rows are all of
/// one shape, so a table is cut after as many as the serial builder would put in it, and the run is the same. Seals once
/// every row is in a table adopted.
fn positions_apart_batch(
  store: &mut ContentStore,
  (step, helpers): (&mut Step, Beside<'_>),
) -> Result<BatchOutcome, StoreRefused> {
  let Step::PositionRows {
    kinds,
    fresh,
    cursor,
    apart: Some(apart),
    builder,
    ..
  } = step
  else {
    return Ok(BatchOutcome::Ended);
  };
  let helpers = helpers.ok_or(IndexRefused::LayerMissing)?;
  if apart.tables.adopt(store, helpers, builder)?.is_some() {
    return Ok(BatchOutcome::OffStride);
  }
  match apart.next(store, helpers.width()) {
    ApartStep::Gather => {
      // Derived: the slots of a table's rows were they of one kind, a kind's worth at most passed over a row.
      let slots = apart.rows.saturating_mul(KIND_COUNT);
      apart.taken = cursor.collect(fresh, kinds, &mut apart.ids, (apart.rows, slots));
      Ok(BatchOutcome::Worked(1))
    }
    ApartStep::Hand => {
      hand_positions(store.window(), helpers, apart);
      Ok(BatchOutcome::OffStride)
    }
    ApartStep::Wait => Ok(BatchOutcome::Waiting),
    ApartStep::Rest => Ok(transition_to_sealing(step)),
  }
}

/// Hands the rows `apart` has taken to `helpers`, to build the table they fill.
fn hand_positions(
  window: usize,
  helpers: &mut (dyn Helpers + 'static),
  apart: &mut PositionsApart,
) {
  let ids = core::mem::take(&mut apart.ids);
  let first = apart.first;
  apart.first = first.saturating_add(crate::to_u64(ids.len()));
  apart.tables.hand(
    helpers,
    Box::new(move || {
      let positions = (first..).zip(&ids);
      let built = SortedRunBuilder::build_tables_for_slice(
        window,
        positions.map(|(position, id)| (rows::position_key(position), &[][..], id.as_bytes())),
      );
      HelperAnswer::Tables(built, TableRows::default())
    }),
  );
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
      apart: None,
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
  (stride, allow_flush, helped): (usize, bool, bool),
) -> Result<BatchOutcome, StoreRefused> {
  let Step::PositionRows {
    kinds,
    fresh,
    cursor,
    apart,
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
      (ran, allow_flush, helped),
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
      SlotStep::Cut => {
        *apart =
          Some(positions_apart(store.window(), fresh, *cursor).ok_or(IndexRefused::RowPastWindow)?);
        return Ok(BatchOutcome::Worked(ran.max(1)));
      }
    }
  }
  Ok(if builder.flushed_tables() > flushed_before {
    BatchOutcome::Flushed(ran)
  } else {
    BatchOutcome::Worked(ran)
  })
}

/// The position rows from `cursor` on, which begins a table, for the helpers to build: none where it names no row.
fn positions_apart(
  window: usize,
  fresh: &[FreshItem],
  cursor: PositionCursor,
) -> Option<PositionsApart> {
  let next = fresh.get(cursor.scan_at)?;
  Some(PositionsApart {
    rows: position_rows_a_table(window, next.id.as_bytes().len())?,
    first: next.position,
    ids: Vec::new(),
    taken: false,
    tables: TablesOut::default(),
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

/// Executes up to `stride` position-assignment units in place, or begins [`Step::Rows`], its tables built by the
/// helpers where the staging has any (`helped`).
fn positions_batch(
  step: &mut Step,
  (stride, helped): (usize, bool),
) -> Result<BatchOutcome, StoreRefused> {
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
  let apart = ObjectsApart::of(&fresh).filter(|_| helped).map(Box::new);
  *step = Step::Rows {
    base,
    kinds,
    fresh,
    at: 0,
    positions,
    fork,
    builder: SortedRunBuilder::new(expected_rows),
    apart,
    buffers: RowBuffers::default(),
  };
  Ok(BatchOutcome::Transitioned)
}

/// One unit of [`Step::Sealing`]: flushes the final buffered table of `builder` into `fork` and
/// publishes [`Staged`]. A run without both rows of every object given a position is refused, never published.
fn sealing_step(
  store: &mut ContentStore,
  push: &mut Push,
  step: &mut Step,
) -> Result<BatchOutcome, StoreRefused> {
  let Step::Sealing {
    positions,
    fork,
    builder,
    ..
  } = step
  else {
    return Ok(BatchOutcome::Ended);
  };
  let rows = builder.finish_into(fork, store)?;
  if rows != crate::to_u64(positions.len()).saturating_mul(ROWS_PER_OBJECT) {
    return Err(IndexRefused::LayerMissing.into());
  }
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

  use slates_vcs::index::{HelperAnswer, Helpers, Taken};
  use slates_vcs::{ContentRefused, ContentStore, Index, IndexRefused, NewRow};

  use super::super::super::hook_view::Quantum;
  use super::super::super::learn::Clock;
  use super::super::super::push::{Incoming, Push, PushReachability, RADIX_BUCKETS};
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
    let position_of = |id: &ObjectId| {
      let given = staged.positions.get(id).copied();
      given.or_else(|| repo.indexed_position(store, id)).unwrap()
    };
    let commits: std::collections::BTreeMap<ObjectId, (u64, u64, u64, Vec<u64>)> = push
      .commits()
      .by_id()
      .iter()
      .map(|(id, arrived)| {
        let parents = push.commit_parents(arrived).iter().map(position_of);
        let named = (position_of(&arrived.tree), arrived.date, arrived.generation);
        (*id, (named.0, named.1, named.2, parents.collect()))
      })
      .collect();
    for id in ids {
      let position = staged.positions[&id];
      let held = push.object(&id).unwrap();
      let kind = super::kind_of(held.number).unwrap();
      let (content, pack) = oracle_storage_of(repo, store, push, &staged.positions, &id);
      let tag_target = (kind == Kind::Tag)
        .then(|| push.tag_target(&id))
        .flatten()
        .and_then(|target| repo.position_of(store, &staged.positions, &target).ok());
      let commit = commits
        .get(&id)
        .map(|(tree, date, generation, parents)| (*tree, *date, *generation, parents.as_slice()));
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

  /// Helpers that run each job as it is handed and answer it `lag` asks later, so a staging meets jobs still running,
  /// and as many out as `width` allows.
  #[derive(Debug)]
  struct LateHelpers {
    width: usize,
    lag: usize,
    answers: std::collections::VecDeque<HelperAnswer>,
    asked: usize,
    /// Whether an answer is never to come.
    lost: bool,
  }

  impl LateHelpers {
    fn new(width: usize, lag: usize) -> LateHelpers {
      LateHelpers {
        width,
        lag,
        answers: std::collections::VecDeque::new(),
        asked: 0,
        lost: false,
      }
    }
  }

  impl Helpers for LateHelpers {
    fn width(&self) -> usize {
      self.width
    }

    fn hand(&mut self, job: slates_vcs::index::HelperJob) {
      assert!(self.answers.len() < self.width, "never more out than fit");
      self.answers.push_back(job());
    }

    fn take(&mut self) -> Taken {
      if self.lost {
        return Taken::Lost;
      }
      if self.asked < self.lag {
        self.asked += 1;
        return Taken::Running;
      }
      self.asked = 0;
      self
        .answers
        .pop_front()
        .map_or(Taken::Running, Taken::Answered)
    }
  }

  /// Helpers that come and go, as a shard's bulk helpers do: four wide for the first `live` looks at their width, then
  /// of none for good, or of none and four by turns where they revive. A job handed is answered whatever the width is by
  /// then, as [`Helpers`] promises.
  #[derive(Debug)]
  struct FlickeringHelpers {
    live: usize,
    revives: bool,
    looks: std::cell::Cell<usize>,
    answers: std::collections::VecDeque<HelperAnswer>,
  }

  impl FlickeringHelpers {
    /// Shape: how many jobs may be out while the helpers are there.
    const WIDTH: usize = 4;

    fn boxed(live: usize, revives: bool) -> Box<dyn Helpers> {
      Box::new(FlickeringHelpers {
        live,
        revives,
        looks: std::cell::Cell::new(0),
        answers: std::collections::VecDeque::new(),
      })
    }
  }

  impl Helpers for FlickeringHelpers {
    fn width(&self) -> usize {
      let look = self.looks.get();
      self.looks.set(look + 1);
      let there = look < self.live || (self.revives && (look - self.live) % 2 == 1);
      if there { Self::WIDTH } else { 0 }
    }

    fn hand(&mut self, job: slates_vcs::index::HelperJob) {
      self.answers.push_back(job());
    }

    fn take(&mut self) -> Taken {
      self
        .answers
        .pop_front()
        .map_or(Taken::Running, Taken::Answered)
    }
  }

  /// What a staging of the same push leaves: its rows, its run's tables, the positions it gave and what the store then
  /// holds and counts.
  type StagedRun = (
    Vec<(Vec<u8>, Vec<u8>)>,
    (Vec<Vec<slates_vcs::ContentId>>, [u64; 3]),
    Vec<(ObjectId, u64)>,
    (u64, u64, u64, slates_vcs::ContentCensus),
  );

  /// `objects` pushed in the order given in a pack, sealed and staged a turn of `quantum_ns` at a time with `helpers`:
  /// what it left, and the tables put under the identity helpers built them with.
  fn staged_with(
    objects: &[FixtureObject],
    helpers: Option<Box<dyn Helpers>>,
    quantum_ns: u64,
  ) -> (StagedRun, u64) {
    staged_in(TEST_BUDGET, (objects, true), helpers, quantum_ns).unwrap()
  }

  /// [`staged_with`] in a store of `budget`, the objects in a pack where `packed` and each held whole otherwise; or the
  /// staging's refusal. Everything is given back either way ([`assert_given_back`]).
  fn staged_in(
    budget: u64,
    (objects, packed): (&[FixtureObject], bool),
    helpers: Option<Box<dyn Helpers>>,
    quantum_ns: u64,
  ) -> Result<(StagedRun, u64), StoreRefused> {
    let (mut store, mut repo, mut push) = admitted(objects, packed);
    store.set_budget(budget);
    let staged = staged_whole((&mut store, &mut repo, &mut push), helpers, quantum_ns);
    let left = staged.map(|()| staged_run(&store, &mut push));
    assert_given_back(store, repo, push);
    left
  }

  /// A push of `objects`, in a pack where `packed` and each held whole otherwise, to an empty repository of a store with
  /// room for all of it.
  fn admitted(objects: &[FixtureObject], packed: bool) -> (ContentStore, Repository, Push) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let repo = Repository::new(ObjectFormat::Sha1);
    let push = if packed {
      admit_packed_objects(&mut store, objects)
    } else {
      admit_objects(&mut store, &repo, objects)
    };
    (store, repo, push)
  }

  /// Seals `push` and stages it a turn of `quantum_ns` at a time with `helpers`, to its end or its refusal.
  fn staged_whole(
    (store, repo, push): (&mut ContentStore, &mut Repository, &mut Push),
    helpers: Option<Box<dyn Helpers>>,
    quantum_ns: u64,
  ) -> Result<(), StoreRefused> {
    let mut staging = repo.sealing(store, push)?.helped_by(helpers);
    let mut clock = StepClock(0);
    let mut ended = false;
    while !ended {
      let quantum = Quantum {
        clock: &mut clock,
        ns: quantum_ns,
      };
      ended = repo.stage_turn(store, push, &mut staging, quantum)?;
    }
    Ok(())
  }

  /// What the staging of `push` left in `store`, and the tables put under the identity helpers built them with.
  fn staged_run(store: &ContentStore, push: &mut Push) -> (StagedRun, u64) {
    let staged = push.take_staged().unwrap();
    let rows: Vec<(Vec<u8>, Vec<u8>)> = staged
      .fork
      .iter(store)
      .map(|row| (row.key().to_vec(), row.body().to_vec()))
      .collect();
    for (key, body) in &rows {
      let found = staged.fork.get(store, key);
      assert_eq!(
        found.map(|row| row.body().to_vec()).as_ref(),
        Some(body),
        "every row is found by its key, through the run's filter"
      );
    }
    let tables = (
      staged.fork.run_tables(),
      [
        staged.fork.rows(),
        staged.fork.fences(),
        staged.fork.counters().streamed_rows,
      ],
    );
    let mut positions: Vec<_> = staged.positions.iter().map(|(id, at)| (*id, *at)).collect();
    positions.sort_unstable();
    let holders = push
      .stored_pack()
      .map_or(0, |(pack, _)| store.holders(&pack));
    let held = (store.used(), store.charged(), holders, store.census());
    push.set_staged(staged);
    (
      (rows, tables, positions, held),
      store.counters().prehashed_tables,
    )
  }

  /// Abandons `push` and gives `repo` back, and asserts `store` then holds and charges nothing.
  fn assert_given_back(mut store: ContentStore, repo: Repository, push: Push) {
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!((store.len(), store.used(), store.charged()), (0, 0, 0));
  }

  /// W13.2-E item 3 (A-722, §4.17.2). Do: stage a push of more objects than the sort has buckets, of four kinds, its
  /// objects arriving in their own order and in the reverse of it, with no helpers, and with helpers one job and
  /// sixteen wide, each answer some asks late, in unit turns and in one. Expect: every staging leaves the same rows in
  /// the ids' order, each found by its key, the same tables, positions, holds and charges, and its ids ascending
  /// whatever order they came in; every table of objects' and positions' rows but the one that holds both built by the
  /// helpers where there are any, and none where there are none; nothing held once the push is abandoned.
  #[test]
  fn radix_sort_and_parallel_sorted_run_match_serial_metadata_and_filter_oracle() {
    let mut objects = multi_kind_fixture("radix", 60, None);
    objects.extend(make_sha1_blobs("radix-blob", 2 * RADIX_BUCKETS));
    let ((rows, tables, positions, held), apart) = staged_with(&objects, None, u64::MAX);
    assert_eq!(apart, 0, "no helpers, no table built apart");
    assert_eq!(positions.len(), objects.len());
    let object_rows = rows.get(..objects.len()).unwrap();
    let mut ids: Vec<ObjectId> = objects.iter().map(|object| object.id).collect();
    ids.sort_unstable();
    for ((key, _), id) in object_rows.iter().zip(&ids) {
      assert_eq!(key.get(1..), Some(id.as_bytes()), "the ids' order");
    }
    // The one table that holds the last objects' rows and the first positions' is the turns'.
    let built_apart = tables.1[1] - 1;
    for (width, lag, quantum_ns) in [(1, 0, u64::MAX), (1, 3, 0), (16, 0, 0), (16, 5, u64::MAX)] {
      let helpers = || Some(Box::new(LateHelpers::new(width, lag)) as Box<dyn Helpers>);
      let (run, apart) = staged_with(&objects, helpers(), quantum_ns);
      let label = format!("{width} wide, {lag} asks late, {quantum_ns} ns a turn");
      assert_eq!(
        run,
        (rows.clone(), tables.clone(), positions.clone(), held),
        "{label}"
      );
      assert_eq!(apart, built_apart, "{label}: every other table built apart");
    }
    // The same objects the other way round lie elsewhere in their pack, so their rows differ, but not in order.
    objects.reverse();
    let ((reversed, ..), _) =
      staged_with(&objects, Some(Box::new(LateHelpers::new(16, 1))), u64::MAX);
    let keys = |rows: &[(Vec<u8>, Vec<u8>)]| -> Vec<Vec<u8>> {
      rows.iter().map(|(key, _)| key.clone()).collect()
    };
    assert_eq!(
      keys(&reversed),
      keys(&rows),
      "one order whatever came first"
    );
  }

  /// W13.2-E review R1, P1 (A-722, §4.17.2): a shard's helpers may all be gone at any look at their width. Do: stage a
  /// push of more objects than the sort has buckets with helpers gone for good after one look, a few, and so on to past
  /// the last job, and with helpers that come and go at every look. Expect: each staging leaves the rows, tables,
  /// positions, holds and charges a staging with no helpers leaves, every object found by its name and by its position.
  /// Red before: the first look at no width with position rows left sealed the run without them.
  #[test]
  fn dynamic_zero_helper_width_must_not_truncate_order_or_position_tables() {
    let mut objects = multi_kind_fixture("flicker", 20, None);
    objects.extend(make_sha1_blobs("flicker-blob", RADIX_BUCKETS));
    let (serial, _) = staged_with(&objects, None, u64::MAX);
    assert_eq!(
      serial.0.len(),
      2 * objects.len(),
      "an object row and a position row an object"
    );
    // Past the most looks a staging takes: one a job of each kind, and one a wait.
    for live in (1..2 * objects.len()).step_by(13) {
      let (run, _) = staged_with(
        &objects,
        Some(FlickeringHelpers::boxed(live, false)),
        u64::MAX,
      );
      assert_eq!(
        run.0.len(),
        serial.0.len(),
        "gone after {live} looks: rows lost"
      );
      assert_eq!(run, serial, "gone after {live} looks");
    }
    for quantum_ns in [0, u64::MAX] {
      let (run, _) = staged_with(
        &objects,
        Some(FlickeringHelpers::boxed(1, true)),
        quantum_ns,
      );
      assert_eq!(run, serial, "coming and going, {quantum_ns} ns a turn");
    }
  }

  /// W13.2-E item 3 beyond a pack. Do: stage a push of objects each held whole, of four kinds, with no helpers and with
  /// helpers one job and sixteen wide. Expect: the same rows, tables, positions, holds and charges each way, its tables
  /// built by the helpers where there are any.
  #[test]
  fn objects_held_whole_leave_the_same_tables_with_helpers() {
    let mut objects = multi_kind_fixture("whole", 60, None);
    objects.extend(make_sha1_blobs("whole-blob", RADIX_BUCKETS));
    let loose = (objects.as_slice(), false);
    let (serial, apart) = staged_in(TEST_BUDGET, loose, None, u64::MAX).unwrap();
    assert_eq!(apart, 0);
    for (width, lag, quantum_ns) in [(1, 2, u64::MAX), (16, 1, 0)] {
      let helpers: Box<dyn Helpers> = Box::new(LateHelpers::new(width, lag));
      let (run, apart) = staged_in(TEST_BUDGET, loose, Some(helpers), quantum_ns).unwrap();
      assert_eq!(run, serial, "{width} wide");
      assert!(apart > 0, "{width} wide: no table built apart");
    }
  }

  /// W13.2-E item 3 in a store with no room to spare. Do: find the least budget a push's staging with no helpers is
  /// taken in, then stage the same push in it with helpers one job and sixteen wide, and in one byte less. Expect: the
  /// helpers' stagings are taken too and leave the same, what their tables out charge never standing in the way; a byte
  /// less is refused typed either way, everything given back.
  #[test]
  fn helpers_take_every_budget_the_turns_alone_take() {
    let objects = make_sha1_blobs("tight-blob", RADIX_BUCKETS + 40);
    let pack = (objects.as_slice(), true);
    let alone = |budget| staged_in(budget, pack, None, u64::MAX);
    let (mut refused, mut taken) = (0, TEST_BUDGET);
    while taken - refused > 1 {
      let budget = refused + (taken - refused) / 2;
      match alone(budget) {
        Ok(_) => taken = budget,
        Err(_) => refused = budget,
      }
    }
    let (serial, _) = alone(taken).unwrap();
    for width in [1, 16] {
      let helpers = || Some(Box::new(LateHelpers::new(width, 1)) as Box<dyn Helpers>);
      let (run, apart) = staged_in(taken, pack, helpers(), u64::MAX).unwrap();
      assert_eq!(run, serial, "{width} wide");
      assert!(apart > 0, "{width} wide: no table built apart");
      assert!(
        matches!(
          staged_in(refused, pack, helpers(), u64::MAX),
          Err(StoreRefused::Index(IndexRefused::Content(
            ContentRefused::OverBudget { .. }
          )))
        ),
        "{width} wide, a byte short"
      );
    }
  }

  /// W13.2-E item 3 abandoned. Do: stage a push a unit a turn with helpers whose answers come late, and abandon it at
  /// the first turn that finds two of its position tables out. Expect: the two charged to the store, and nothing held or
  /// charged once the staging and the push are given back.
  #[test]
  fn a_staging_abandoned_with_tables_out_gives_their_charge_back() {
    let objects = make_sha1_blobs("out-blob", RADIX_BUCKETS);
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_packed_objects(&mut store, &objects);
    let mut staging = repo
      .sealing(&mut store, &mut push)
      .unwrap()
      .helped_by(Some(Box::new(LateHelpers::new(4, 9))));
    let out = |step: &super::Step| match step {
      super::Step::PositionRows {
        apart: Some(apart), ..
      } => (apart.tables.out, apart.tables.charged),
      _ => (0, 0),
    };
    step_until(&mut repo, &mut store, &mut push, &mut staging, |step| {
      out(step).0 == 2
    });
    let windows = u64::try_from(2 * TEST_WINDOW).unwrap();
    assert_eq!(out(&staging.step), (2, windows));
    assert!(store.charged() >= windows);
    staging.abandon(&mut store).unwrap();
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!((store.len(), store.used(), store.charged()), (0, 0, 0));
  }

  /// W13.2-E item 3's way out. Do: stage the same push with helpers whose answers never come. Expect: the staging is
  /// refused typed rather than waited for, ended, and nothing of it is held once the push is abandoned.
  #[test]
  fn a_staging_whose_helpers_are_lost_is_refused_and_holds_nothing() {
    let objects = make_sha1_blobs("lost-blob", 2 * RADIX_BUCKETS);
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = admit_packed_objects(&mut store, &objects);
    let lost = LateHelpers {
      lost: true,
      ..LateHelpers::new(4, 0)
    };
    let mut staging = repo
      .sealing(&mut store, &mut push)
      .unwrap()
      .helped_by(Some(Box::new(lost)));
    let mut clock = StepClock(0);
    let refused = loop {
      let turn = repo.stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut clock,
          ns: u64::MAX,
        },
      );
      match turn {
        Ok(ended) => assert!(!ended, "never staged"),
        Err(refused) => break refused,
      }
    };
    assert!(
      matches!(refused, StoreRefused::Index(IndexRefused::LayerMissing)),
      "{refused:?}"
    );
    assert!(staging.is_ended());
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!((store.len(), store.used(), store.charged()), (0, 0, 0));
  }

  /// What a push's owner does with the numbering its staging gives ([`super::Staging::take_numbering`]).
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  enum Numberer {
    /// Is never given it: the staging has no helpers.
    Unasked,
    /// Runs it on another thread as soon as it is given.
    AtOnce,
    /// Takes it as soon as it is given, and runs it only once the staging has nothing else to wait for.
    OnceAwaited,
    /// Never takes it.
    Never,
    /// Takes it and lets it go unrun.
    LetsGo,
  }

  /// Runs `numbering` to its end on a thread of its own.
  fn run_on_another_thread(numbering: Box<dyn FnOnce() + Send>) {
    std::thread::spawn(numbering).join().unwrap();
  }

  /// Stages `push` in turns of `quantum_ns` with four helpers, or none for [`Numberer::Unasked`], its numbering left to
  /// `numberer`: the commits numbered apart, or the staging's refusal.
  fn staged_numbered_by(
    (store, repo, push): (&mut ContentStore, &mut Repository, &mut Push),
    numberer: Numberer,
    quantum_ns: u64,
  ) -> Result<u64, StoreRefused> {
    let helpers =
      (numberer != Numberer::Unasked).then(|| Box::new(LateHelpers::new(4, 0)) as Box<dyn Helpers>);
    let staging = repo.sealing(store, push)?.helped_by(helpers);
    let mut staging = repo.number_apart(push, staging);
    let mut taken = None;
    let mut clock = StepClock(0);
    let mut ended = false;
    while !ended {
      if numberer != Numberer::Never && staging.has_numbering() {
        taken = staging.take_numbering(push);
      }
      if numberer == Numberer::LetsGo {
        taken = None;
      }
      if (numberer == Numberer::AtOnce || staging.awaits_numbering())
        && let Some(numbering) = taken.take()
      {
        run_on_another_thread(numbering);
      }
      let quantum = Quantum {
        clock: &mut clock,
        ns: quantum_ns,
      };
      ended = repo.stage_turn(store, push, &mut staging, quantum)?;
    }
    Ok(staging.numbered_apart())
  }

  /// A commit of `tree` over `parents`, its message `word`.
  fn commit_over(tree: &FixtureObject, parents: &[ObjectId], word: &str) -> FixtureObject {
    let parents: String = parents.iter().map(|id| format!("parent {id}\n")).collect();
    let who = "A <a@example.com> 1700000000 +0000";
    let commit = format!(
      "tree {}\n{parents}author {who}\ncommitter {who}\n\n{word}\n",
      tree.id
    );
    make_object(Kind::Commit, commit.into_bytes())
  }

  /// A line of `count` commits over one tree, the first over `from` where there is one, with the tree and its file: a
  /// pack's worth, the newest commit first.
  fn commit_line(from: Option<ObjectId>, count: usize) -> Vec<FixtureObject> {
    let file = make_object(Kind::Blob, b"one file\n".to_vec());
    let mut tree = b"100644 f.txt\0".to_vec();
    tree.extend_from_slice(file.id.as_bytes());
    let tree = make_object(Kind::Tree, tree);
    let mut objects = vec![file, tree.clone()];
    let mut parent = from;
    for at in 0..count {
      let commit = commit_over(&tree, parent.as_slice(), &at.to_string());
      parent = Some(commit.id);
      objects.push(commit);
    }
    objects.reverse();
    objects
  }

  /// W13.2-E2a (A-1000; A-614's generation numbers made beside the shard). Do: stage a push of a line of more commits
  /// than the sort has buckets, its owner running the numbering it is given on another thread at once, only once the
  /// staging waits for it, and never; then letting it go unrun. Expect: the same rows, tables, positions, holds and
  /// charges whoever numbered the commits, every commit numbered apart by the first two owners and none by the third,
  /// whose turns number them; the last refused, typed, with nothing held after.
  #[test]
  fn commits_are_numbered_alike_by_any_thread_and_by_the_turns() {
    let count = RADIX_BUCKETS + 1;
    let objects = commit_line(None, count);
    let staged_by = |numberer: Numberer| {
      let (mut store, mut repo, mut push) = admitted(&objects, true);
      let staged = staged_numbered_by((&mut store, &mut repo, &mut push), numberer, 0);
      let left = staged.map(|apart| (staged_run(&store, &mut push), apart));
      assert_given_back(store, repo, push);
      left
    };
    let (turns, none) = staged_by(Numberer::Never).unwrap();
    assert_eq!(none, 0, "the turns numbered them");
    for numberer in [Numberer::AtOnce, Numberer::OnceAwaited] {
      let (run, apart) = staged_by(numberer).unwrap();
      assert_eq!(run, turns, "{numberer:?}");
      assert_eq!(apart, u64::try_from(count).unwrap(), "{numberer:?}");
    }
    assert_eq!(
      staged_by(Numberer::LetsGo).map(drop),
      Err(IndexRefused::LayerMissing.into())
    );
  }

  /// A store, and a repository in it that holds `objects`, its green at the last commit among them; one of no object for
  /// none.
  fn holding(objects: &[FixtureObject]) -> (ContentStore, Repository) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    if let Some(head) = objects.iter().rfind(|object| object.kind == Kind::Commit) {
      let mut push = admit_packed_objects(&mut store, objects);
      repo.seal(&store, &mut push).unwrap();
      repo.stage(&mut store, &mut push).unwrap();
      let moved = repo.admit(&store, &push, 1, Some(head.id)).unwrap();
      repo.commit(&mut store, &mut push, &[moved]).unwrap();
    }
    (store, repo)
  }

  /// `objects` pushed, in a pack where `packed` and each held whole otherwise, to a repository that holds `held`, staged
  /// as [`staged_numbered_by`] does: what it left and the objects nothing in the push names, with the commits numbered
  /// apart; or the staging's refusal. Everything is given back either way.
  fn numbered_over(
    held: &[FixtureObject],
    (objects, packed): (&[FixtureObject], bool),
    (numberer, quantum_ns): (Numberer, u64),
  ) -> Result<((StagedRun, PushReachability), u64), StoreRefused> {
    let (mut store, mut repo) = holding(held);
    let mut push = if packed {
      admit_packed_objects(&mut store, objects)
    } else {
      admit_objects(&mut store, &repo, objects)
    };
    let staged = staged_numbered_by((&mut store, &mut repo, &mut push), numberer, quantum_ns);
    let left = staged.map(|apart| {
      let named = push.reachability().clone();
      ((staged_run(&store, &mut push).0, named), apart)
    });
    assert_given_back(store, repo, push);
    left
  }

  /// W13.2-E2a review R1, P2 (A-1000). Do: stage a line of more commits than the sort has buckets, to a repository that
  /// holds the commit it begins over and to one that holds nothing, in a pack and each object held whole, a unit a turn
  /// and in turns no clock ends, its owner running the numbering it is given at once, and never taking it. Expect: every
  /// commit numbered apart for the first owner each time, since no turn goes on past where the numbering is ready, and
  /// none for the second; and the same rows, tables, positions, holds, charges and objects nothing in the push names,
  /// whoever numbered them. Red before: 0 numbered apart over the repository's commit, but for the pack a unit a turn;
  /// and, each held whole in the empty repository, every commit among the objects nothing names, its commits sealed once
  /// without them.
  #[test]
  fn commits_are_numbered_apart_however_they_are_held_and_whatever_the_repository_holds() {
    let count = RADIX_BUCKETS + 1;
    let seed = multi_kind_fixture("held", 4, None);
    let below = seed.iter().rfind(|object| object.kind == Kind::Commit);
    let cases = [
      (
        seed.as_slice(),
        commit_line(below.map(|object| object.id), count),
      ),
      (&[], commit_line(None, count)),
    ];
    for (held, objects) in &cases {
      for (packed, quantum_ns) in [(true, 0), (true, u64::MAX), (false, 0), (false, u64::MAX)] {
        let staged_by = |numberer: Numberer| {
          numbered_over(held, (objects, packed), (numberer, quantum_ns)).unwrap()
        };
        let label = format!(
          "over {} objects, packed {packed}, {quantum_ns} ns a turn",
          held.len()
        );
        let (turns, none) = staged_by(Numberer::Never);
        let (beside, apart) = staged_by(Numberer::AtOnce);
        assert_eq!(
          (apart, none),
          (u64::try_from(count).unwrap(), 0),
          "{label}: numbered apart"
        );
        assert_eq!(beside, turns, "{label}");
      }
    }
  }

  /// The first commit of `tree` over `parents` whose id `accept` takes, its message `word` and a count.
  fn commit_named(
    tree: &FixtureObject,
    (parents, word): (&[ObjectId], &str),
    accept: impl Fn(&ObjectId) -> bool,
  ) -> FixtureObject {
    (0..)
      .map(|at: u32| commit_over(tree, parents, &format!("{word} {at}")))
      .find(|commit| accept(&commit.id))
      .unwrap()
  }

  /// W13.2-E2a review R1, P4. Do: stage a push of more commits than the sort has buckets, one of them over a parent
  /// nobody holds and, below another commit, one over a second such parent, the first met first both in the order the
  /// commits came in and in their ids', the second first by the turns, which number a commit after those below it; in a
  /// pack and each held whole, to a repository that holds objects and to one of none, with no helpers, and with an owner
  /// that never takes the numbering, runs it at once, and only once it is waited for. Expect: the same refusal each time,
  /// naming the parent the turns alone are refused at. Red before: with helpers, over a repository that holds objects,
  /// the parents read ahead were refused at the other one.
  #[test]
  fn a_parent_nobody_holds_is_refused_as_the_same_object_whoever_numbers_the_commits() {
    let first_byte = |id: &ObjectId| id.as_bytes().first().copied().unwrap_or(0);
    let absent = |word: &str| make_object(Kind::Commit, word.as_bytes().to_vec()).id;
    let (met_first, named_first) = (absent("below the turns' first"), absent("first to arrive"));
    let seed = multi_kind_fixture("refused", 4, None);
    let mut objects = commit_line(None, RADIX_BUCKETS);
    let tree = objects
      .iter()
      .find(|object| object.kind == Kind::Tree)
      .cloned()
      .unwrap();
    let below = commit_named(&tree, (&[met_first], "below"), |id| first_byte(id) >= 0x80);
    let above = commit_named(&tree, (&[below.id], "above"), |id| first_byte(id) < 0x40);
    let beside = commit_named(&tree, (&[named_first], "beside"), |id| {
      (0x40..0x80).contains(&first_byte(id))
    });
    objects.splice(0..0, [beside, above, below]);
    for held in [seed.as_slice(), &[]] {
      for packed in [true, false] {
        for numberer in [
          Numberer::Unasked,
          Numberer::Never,
          Numberer::AtOnce,
          Numberer::OnceAwaited,
        ] {
          let refused = numbered_over(held, (&objects, packed), (numberer, 0)).map(drop);
          assert_eq!(
            refused,
            Err(StoreRefused::Missing { id: met_first }),
            "{numberer:?} over {} objects, packed {packed}",
            held.len()
          );
        }
      }
    }
  }
}
