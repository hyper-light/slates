//! A push sealed and staged a unit at a time (A-722 part 4; main's ruling of 2026-11-20: what a push's landing still ran
//! whole in one step held its shard past the watchdog's window at git/git's size).
//!
//! **What.** [`Repository::stage`]'s work (A-722 part 3), and the seal before it ([`Repository::seal`]), cut into units
//! a turn takes as many of as its quantum allows, one at least: a commit's generation number; a held object checked
//! against the index (new, or held already); a new object given its position; a new object's two rows, its object row
//! and its position row, inserted into the fork; one table of the fork's tail sealed ([`Index::seal_step`]). The
//! positions are A-639's, by type and then id, given without sorting the push: the new objects are met in their ids'
//! order and counted by type first, so each type's run starts where the types before it end and each object takes its
//! type's next position.
//!
//! **Pacing.** Within one turn, units of a step run in place in adaptive batches sized from the measured clock rate so
//! the shard clock is sampled O(log N) times per turn rather than once per object, while `quantum.ns == 0` still runs
//! strictly one unit per turn and every phase transition resets the batch stride to one.
//!
//! **One layout.** Rows inserted one at a time make the tail an insert of them all at once makes, and a tail sealed a
//! table a step makes the run a whole seal makes, so a push staged in many turns or in one ([`Repository::stage`] runs
//! the same units to their end) leaves the same tables: a store made again from the log is the live one.
//!
//! **Given back.** A staging refused gives back its fork; one abandoned before its end is given back by
//! [`Staging::abandon`].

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
  last_sample: u64,
  stride: usize,
}

impl TurnPace {
  /// Starts pacing a turn from `start` until `deadline`, seeded with `initial_stride` (`1` when
  /// `deadline == start` so zero-quantum turns execute strictly one unit).
  fn new(start: u64, deadline: u64, initial_stride: usize) -> TurnPace {
    TurnPace {
      deadline,
      last_sample: start,
      stride: if deadline <= start {
        1
      } else {
        initial_stride.max(1)
      },
    }
  }

  /// Samples `clock`, updates `stride`, and returns `true` once the turn's deadline has been met.
  fn check(&mut self, clock: &mut dyn Clock, outcome: BatchOutcome) -> bool {
    if matches!(outcome, BatchOutcome::Transitioned | BatchOutcome::Ended) {
      self.stride = 1;
    }
    let now = clock.now_ns();
    if now >= self.deadline {
      return true;
    }
    let elapsed = now.saturating_sub(self.last_sample);
    self.last_sample = now;
    match outcome {
      BatchOutcome::Worked(ran) => self.adapt(ran, elapsed, self.deadline.saturating_sub(now)),
      BatchOutcome::Transitioned => {}
      BatchOutcome::Ended => return true,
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
  /// Executed `usize` units inside the current phase without transitioning.
  Worked(usize),
  /// Executed one phase-transition unit (or one seal/pack/fork unit).
  Transitioned,
  /// Staging reached [`Step::Ended`].
  Ended,
}

/// A push's seal and stage under way (module docs).
#[derive(Debug)]
pub struct Staging {
  /// What comes next.
  step: Step,
  /// Learned adaptive batch stride persisted across consecutive turns in the same phase (reset to
  /// `1` on every phase transition so `quantum.ns == 0` still runs strictly one unit).
  stride: usize,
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
  /// Each new object's rows inserted into the fork, an object a unit.
  Rows {
    /// The next position as the fork was made.
    base: u64,
    /// The runs of positions given each type (`Staged::kinds`).
    kinds: Vec<(u64, u64, Kind)>,
    /// The new objects.
    fresh: Vec<FreshItem>,
    /// The next one to write.
    at: usize,
    /// The positions given.
    positions: PositionMap,
    /// The fork written into.
    fork: Index,
    /// Reused row-payload scratch buffer avoiding per-object `Vec<u8>` allocations.
    payload_buf: Vec<u8>,
    /// Reused commit-parent position buffer avoiding per-commit `Vec<u64>` allocations.
    parents_buf: Vec<u64>,
  },
  /// The fork's tail sealed, a table a unit.
  Sealing {
    /// The next position as the fork was made.
    base: u64,
    /// The runs of positions given each type.
    kinds: Vec<(u64, u64, Kind)>,
    /// The positions given.
    positions: PositionMap,
    /// The fork sealed.
    fork: Index,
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
      Step::Fresh { fresh, .. } | Step::Positions { fresh, .. } | Step::Rows { fresh, .. } => {
        crate::to_u64(fresh.capacity())
          .saturating_mul(crate::to_u64(core::mem::size_of::<FreshItem>()))
      }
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

/// Releases any fork held by `step` and transitions it to [`Step::Ended`].
fn abandon_step(step: &mut Step, store: &mut ContentStore) -> Result<(), StoreRefused> {
  match core::mem::replace(step, Step::Ended) {
    Step::Fresh { fork, .. }
    | Step::Positions { fork, .. }
    | Step::Rows { fork, .. }
    | Step::Sealing { fork, .. } => fork.release(store).map_err(StoreRefused::from),
    _ => Ok(()),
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
    let mut pace = TurnPace::new(start, start.saturating_add(quantum.ns), staging.stride);
    loop {
      let outcome = match self.step_batch(store, push, &mut staging.step, pace.stride) {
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
    stride: usize,
  ) -> Result<BatchOutcome, StoreRefused> {
    match step {
      Step::Generations { .. } => self.generations_batch(store, push, step, stride),
      Step::Packing => packing_step(store, push, step),
      Step::Forking => self.forking_step(store, push, step),
      Step::Fresh { .. } => self.fresh_batch(store, push, step, stride),
      Step::Positions { .. } => positions_batch(step, stride),
      Step::Rows { .. } => self.rows_batch(store, push, step, stride),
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

  /// Executes up to `stride` row-insertion units in place, or begins [`Step::Sealing`].
  fn rows_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    step: &mut Step,
    stride: usize,
  ) -> Result<BatchOutcome, StoreRefused> {
    let Step::Rows {
      fresh,
      at,
      positions,
      fork,
      payload_buf,
      parents_buf,
      ..
    } = step
    else {
      return Ok(BatchOutcome::Ended);
    };
    let ran = match (!push.has_loose(), push.stored_pack()) {
      (true, Some((pack_id, _))) => self.rows_placed_batch(
        store,
        push,
        pack_id,
        (fresh, at, positions, fork, payload_buf, parents_buf),
        stride,
      )?,
      _ => self.rows_mixed_batch(
        store,
        push,
        (fresh, at, positions, fork, payload_buf, parents_buf),
        stride,
      )?,
    };
    if ran > 0 {
      return Ok(BatchOutcome::Worked(ran));
    }
    let Step::Rows {
      base,
      kinds,
      positions,
      fork,
      ..
    } = core::mem::replace(step, Step::Ended)
    else {
      return Ok(BatchOutcome::Ended);
    };
    *step = Step::Sealing {
      base,
      kinds,
      positions,
      fork,
    };
    Ok(BatchOutcome::Transitioned)
  }

  /// Pack-only fast path for [`Self::rows_batch`]: walks `push.placed_after` in lockstep with
  /// `fresh[*at..]` so each row reads its length and precomputed pack entry in O(1) amortized
  /// without per-item `BTreeMap` descents or copying metadata into `fresh`.
  fn rows_placed_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    pack_id: ContentId,
    (fresh, at, positions, fork, payload_buf, parents_buf): (
      &[FreshItem],
      &mut usize,
      &PositionMap,
      &mut Index,
      &mut Vec<u8>,
      &mut Vec<u64>,
    ),
    stride: usize,
  ) -> Result<usize, StoreRefused> {
    let cursor = (*at)
      .checked_sub(1)
      .and_then(|prev| fresh.get(prev))
      .map(|item| item.id);
    let mut ran = 0usize;
    let mut has_external = false;
    {
      let mut placed_iter = push.placed_after(cursor.as_ref());
      while ran < stride {
        let Some(item) = fresh.get(*at).copied() else {
          break;
        };
        let Some((_, _, len, offset, precomputed)) =
          placed_iter.find(|(placed_id, ..)| *placed_id == item.id)
        else {
          return Err(StoreRefused::Unreadable { id: item.id });
        };
        let (entry, external_ref) =
          self.entry_for_placed(store, push, &item.id, offset, precomputed)?;
        has_external |= external_ref;
        self.rows_of(
          store,
          push,
          positions,
          (item, pack_id, len, Some(entry)),
          (fork, payload_buf, parents_buf),
        )?;
        *at = at.saturating_add(1);
        ran = ran.saturating_add(1);
      }
    }
    if has_external {
      push.note_external_ref_deltas(true);
    }
    Ok(ran)
  }

  /// General fallback for [`Self::rows_batch`] when loose quarantine objects are present.
  fn rows_mixed_batch(
    &self,
    store: &mut ContentStore,
    push: &mut Push,
    (fresh, at, positions, fork, payload_buf, parents_buf): (
      &[FreshItem],
      &mut usize,
      &PositionMap,
      &mut Index,
      &mut Vec<u8>,
      &mut Vec<u64>,
    ),
    stride: usize,
  ) -> Result<usize, StoreRefused> {
    let mut ran = 0usize;
    while ran < stride {
      let Some(item) = fresh.get(*at).copied() else {
        break;
      };
      let held = push
        .object(&item.id)
        .ok_or(StoreRefused::Unreadable { id: item.id })?;
      let (content, pack) = self.stored_for_row(store, push, &item.id)?;
      self.rows_of(
        store,
        push,
        positions,
        (item, content, held.len, pack),
        (fork, payload_buf, parents_buf),
      )?;
      *at = at.saturating_add(1);
      ran = ran.saturating_add(1);
    }
    Ok(ran)
  }

  /// Inserts `object`'s rows into `fork`: its object row, with a commit's part, and its position row.
  fn rows_of(
    &self,
    store: &mut ContentStore,
    push: &Push,
    positions: &PositionMap,
    (object, content, len, offset): (FreshItem, ContentId, u64, Option<InPackFresh>),
    (fork, payload_buf, parents_buf): (&mut Index, &mut Vec<u8>, &mut Vec<u64>),
  ) -> Result<(), StoreRefused> {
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
    let key = rows::object_key(&id);
    let contents = [content];
    fork.insert(
      store,
      NewRow {
        key: &key,
        contents: &contents,
        payload: payload_buf,
      },
    )?;
    let key = rows::position_key(position);
    fork.insert(
      store,
      NewRow {
        key: &key,
        contents: &[],
        payload: id.as_bytes(),
      },
    )?;
    Ok(())
  }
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
  *step = Step::Rows {
    base,
    kinds,
    fresh,
    at: 0,
    positions,
    fork,
    payload_buf: Vec::new(),
    parents_buf: Vec::new(),
  };
  Ok(BatchOutcome::Transitioned)
}

/// One unit of [`Step::Sealing`]: seals one table of the fork's tail, publishing [`Staged`] when
/// finished.
fn sealing_step(
  store: &mut ContentStore,
  push: &mut Push,
  step: &mut Step,
) -> Result<BatchOutcome, StoreRefused> {
  let Step::Sealing { fork, .. } = step else {
    return Ok(BatchOutcome::Ended);
  };
  if !fork.seal_step(store)? {
    return Ok(BatchOutcome::Transitioned);
  }
  let Step::Sealing {
    base,
    kinds,
    positions,
    fork,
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
