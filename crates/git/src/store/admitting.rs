//! A move admitted a unit at a time (A-722 part 4c; main's ruling of 2026-11-20: what a push's decision ran whole held
//! its shard past the watchdog's window at git/git's size).
//!
//! **What.** [`Repository::admit`]'s work (A-614's D(k) and reached set) cut into units a turn takes as many of as its
//! quantum allows, one at least: an object the walk of what a fast-forward brings meets, where its green's sets are
//! known; a commit the fast-forward's descent by generation number meets. A create and a rewrite are admitted with no
//! walk (A-614 amended, main's ruling (A) of 2026-11-21): their sets are the closure of their heads, derived on first
//! read (`super::deriving`), as is a fast-forward's over sets never walked. Each is made at a base, found here (A-850):
//! another green's version whose head is its head or the commit its tags peel to, else, a commit a unit, the nearest
//! commit back by generation number that a committed version's head peels to (the repository's peeled map); its first
//! version brings what its head reaches beyond the base, and the push's record names the base for its replay.
//! [`Repository::admit`] runs the same units to their end, so a move admitted in one turn or many is the same move, and
//! the store's counters count it alike.
//!
//! **Still true at its append.** A move holds the green's head it was admitted from; the commit refuses one whose green
//! moved since (`check_moves`). Objects the walk found new that another landing indexed meanwhile are positioned by
//! their rows, so a move admitted turns before its append lands as one admitted at it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, BinaryHeap, HashMap};

use slates_vcs::ContentStore;

use super::super::hook_view::Quantum;
use super::super::learn::Clock;
use super::super::positions::Positions;
use super::super::push::Push;
use super::{
  Chain, Members, Move, ObjectIdBuildHasher, Place, Reach, Repository, StagedAt, StoreRefused,
};
use crate::object_name::{Kind, ObjectId};

/// A base version visible to intra-batch A-850 admission searches before its commit lands
/// (Wave 12-C): either a committed `(green, version)` in the repository or an earlier move staged
/// in the same non-atomic batch identified by its monotonic per-push slot id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedBase {
  /// A committed version `(green, version)` in the repository.
  Committed(u64, usize),
  /// An earlier move staged in the same non-atomic batch, identified by its monotonic per-push
  /// slot id and resolved to `(resolved_green, version)` once surviving greens are assigned.
  Pending(u64),
}

/// Peeled commit tips staged earlier in the current non-atomic batch (`commit -> StagedBase`),
/// preserving A-850's first-entry-wins rule without SipHash overhead.
#[derive(Clone, Debug, Default)]
pub struct StagedPeeled(HashMap<ObjectId, StagedBase, ObjectIdBuildHasher>);

impl StagedPeeled {
  /// Shape: bytes of one staged peeled-commit entry for admission charging. Derived from the type.
  pub const ENTRY_BYTES: usize = core::mem::size_of::<(ObjectId, StagedBase)>();

  /// Whether no staged peeled tips are present.
  pub fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  /// Number of distinct staged peeled commits tracked.
  pub fn len(&self) -> usize {
    self.0.len()
  }

  /// Looks up the first staged base recorded for `commit`.
  pub fn get(&self, commit: &ObjectId) -> Option<StagedBase> {
    self.0.get(commit).copied()
  }

  /// Notes `base` under `commit` if no earlier entry already owns `commit`; returns whether a new
  /// entry was inserted.
  pub fn insert_if_absent(&mut self, commit: ObjectId, base: StagedBase) -> bool {
    match self.0.entry(commit) {
      Entry::Vacant(slot) => {
        slot.insert(base);
        true
      }
      Entry::Occupied(_) => false,
    }
  }

  /// Clears every staged tip while retaining capacity for reuse across batches.
  pub fn clear(&mut self) {
    self.0.clear();
  }
}

/// Derived: binary halving so adaptive clock pacing in [`Repository::admit_turn`] targets half the
/// remaining turn quantum, converging in O(log N) clock reads without overshooting the deadline.
const ADMIT_QUANTUM_HALF_DIVISOR: u128 = 2;

/// Adaptive per-turn clock pacer for [`Repository::admit_turn`]: starts at stride 1 so
/// `quantum.ns == 0` executes strictly one unit, scaling batch stride from measured clock rate.
struct AdmitPace {
  deadline: u64,
  last_sample: u64,
  stride: usize,
}

impl AdmitPace {
  /// Starts pacing an admission turn from `start` until `deadline`.
  fn new(start: u64, deadline: u64) -> AdmitPace {
    AdmitPace {
      deadline,
      last_sample: start,
      stride: 1,
    }
  }

  /// Samples `clock`, updates `stride`, and returns `true` once `deadline` has been reached.
  fn check(&mut self, clock: &mut dyn Clock, ran: usize) -> bool {
    let now = clock.now_ns();
    if now >= self.deadline {
      return true;
    }
    let elapsed = now.saturating_sub(self.last_sample);
    self.last_sample = now;
    let doubled = self.stride.saturating_add(self.stride).max(1);
    if elapsed == 0 {
      self.stride = doubled;
      return false;
    }
    let remaining = self.deadline.saturating_sub(now);
    let target = u128::from(remaining)
      .checked_div(ADMIT_QUANTUM_HALF_DIVISOR)
      .unwrap_or(0);
    let units = u128::from(crate::to_u64(ran))
      .saturating_mul(target)
      .checked_div(u128::from(elapsed))
      .unwrap_or(1);
    let next = usize::try_from(units).unwrap_or(usize::MAX);
    self.stride = next.clamp(1, doubled);
    false
  }
}

/// A move's admission under way (module docs).
#[derive(Debug)]
pub struct Admitting {
  /// The green moved.
  green: u64,
  /// Its head when the admission began.
  from: Option<u64>,
  /// Where it moves to.
  to: ObjectId,
  /// Whether replay already supplies the move's recorded base so unwalked creates/rewrites skip
  /// `Phase::Base` history walks and let [`Repository::based_with_prior`] install the recorded base.
  skip_base_search: bool,
  /// What comes next.
  phase: Phase,
}

/// An admission's phase.
#[derive(Debug)]
enum Phase {
  /// A move onto a head whose sets are known: what it brings walked against the green's reached set.
  Brought {
    /// The walk.
    walk: Walk,
    /// The commit at the green's head.
    old: ObjectId,
  },
  /// A create's or a rewrite's search back for its base (A-850): from the commit its head peels to, back by generation
  /// number, newest first, to the nearest commit a committed version of another green peels to (the repository's peeled
  /// map), a commit a unit.
  Base {
    /// The search.
    descent: Descent,
    /// The commit the move's head peels to.
    peeled: ObjectId,
  },
  /// Whether the move is a fast-forward, by descent from its head back by generation number.
  Descent {
    /// What the move brings, walked; none where its green's sets were never walked.
    brought: Option<Members>,
    /// The descent.
    descent: Descent,
  },
  /// Admitted.
  Done(Box<Move>),
  /// Taken.
  Taken,
}

/// A walk of the objects reachable from a head that `stop` does not hold (`Repository::walk`), a unit an object.
#[derive(Debug)]
pub(super) struct Walk {
  stop: Positions,
  pending: Vec<ObjectId>,
  seen: BTreeSet<ObjectId>,
  indexed: Vec<u64>,
  new: Vec<ObjectId>,
  /// The positions the push's stage gives the new objects met, and that stage (its base and how many positions it
  /// gives), while every one met had one under the same stage; none once one had none or the stage was made again.
  /// Kept so the commit that adopts that stage takes them rather than looking each up in its step (one word an object).
  staged: Option<StagedRun>,
}

/// The stage a walk's new objects met (its base and how many positions it gives, once known) and their positions in it.
type StagedRun = (Option<(u64, usize)>, Vec<u64>);

/// A walk back from a commit by generation number, newest first, a unit a commit.
#[derive(Debug)]
pub(super) struct Descent {
  heap: BinaryHeap<(u64, ObjectId)>,
  seen: BTreeSet<ObjectId>,
  /// For a fast-forward's descent: the ancestor sought and its generation number.
  ancestor: Option<(ObjectId, u64)>,
}

impl Walk {
  /// A walk from `from` stopping at what `stop` holds.
  pub(super) fn from(from: ObjectId, stop: Positions) -> Walk {
    Walk {
      stop,
      pending: vec![from],
      seen: BTreeSet::new(),
      indexed: Vec::new(),
      new: Vec::new(),
      staged: Some((None, Vec::new())),
    }
  }

  /// Notes the position `push`'s stage gives `id`, a new object met: none kept from now on where it has none, or the
  /// stage is another than the one the walk met before.
  fn note_staged(&mut self, push: &Push, id: &ObjectId) {
    let Some((met, positions)) = self.staged.as_mut() else {
      return;
    };
    let given = push.staged().and_then(|staged| {
      let stage = (staged.base, staged.positions.len());
      let position = staged.positions.get(id).copied()?;
      met
        .is_none_or(|met| met == stage)
        .then_some((stage, position))
    });
    match given {
      Some((stage, position)) => {
        *met = Some(stage);
        positions.push(position);
      }
      None => self.staged = None,
    }
  }

  /// What the walk found, once its pending objects are none.
  pub(super) fn members(self) -> Members {
    let staged = match self.staged {
      Some((Some(stage), positions)) => Some(StagedAt {
        stage,
        positions: Positions::of(positions),
      }),
      _ => None,
    };
    Members {
      indexed: Positions::of(self.indexed),
      new: self.new,
      staged,
    }
  }
}

impl Admitting {
  /// The move admitted, once its admission is done.
  pub fn admitted(&mut self) -> Option<Move> {
    match core::mem::replace(&mut self.phase, Phase::Taken) {
      Phase::Done(admitted) => Some(*admitted),
      other => {
        self.phase = other;
        None
      }
    }
  }

  /// The green the move moves and the head it was admitted from: what an append's move must still be to take it.
  pub fn moves(&self) -> (u64, Option<u64>, ObjectId) {
    (self.green, self.from, self.to)
  }
}

impl Repository {
  /// The admission of `green`'s move to `to` begun (module docs), read from the sealed `push` and the index: a delete
  /// is admitted at once ([`Repository::admit`]).
  pub fn admitting(
    &self,
    store: &ContentStore,
    push: &Push,
    green: u64,
    to: ObjectId,
  ) -> Result<Admitting, StoreRefused> {
    self.admitting_inner(store, push, (green, to), None, false)
  }

  /// [`Repository::admitting`] with intra-batch `staged_peeled` visibility (Wave 12-C) so a create
  /// or rewrite can match an earlier move staged in the same non-atomic batch.
  pub fn admitting_with_staged(
    &self,
    store: &ContentStore,
    push: &Push,
    green: u64,
    to: ObjectId,
    staged_peeled: &StagedPeeled,
  ) -> Result<Admitting, StoreRefused> {
    self.admitting_inner(store, push, (green, to), Some(staged_peeled), false)
  }

  /// [`Repository::admitting`] for warm-restart replay where the durable `Record` already carries
  /// each move's base (Wave 12-C): checks reachability/fast-forward for existing greens and checks
  /// object presence + peels creates/rewrites while skipping redundant `Phase::Base` history walks.
  pub fn admitting_for_replay(
    &self,
    store: &ContentStore,
    push: &Push,
    green: u64,
    to: ObjectId,
  ) -> Result<Admitting, StoreRefused> {
    self.admitting_inner(store, push, (green, to), None, true)
  }

  /// Shared initializer for [`Self::admitting`], [`Self::admitting_with_staged`], and
  /// [`Self::admitting_for_replay`].
  fn admitting_inner(
    &self,
    store: &ContentStore,
    push: &Push,
    (green, to): (u64, ObjectId),
    staged_peeled: Option<&StagedPeeled>,
    skip_base_search: bool,
  ) -> Result<Admitting, StoreRefused> {
    self.same_format(push)?;
    if !push.is_sealed() {
      return Err(StoreRefused::Unsealed);
    }
    let chain = self.chains.get(&green);
    let from = chain.and_then(Chain::head);
    let mut admitting = Admitting {
      green,
      from,
      to,
      skip_base_search,
      phase: Phase::Taken,
    };
    admitting.phase = match (from, chain) {
      (Some(from), Some(_)) => {
        let old = self
          .id_at(store, from)
          .ok_or(StoreRefused::Unreadable { id: to })?;
        match self.current_reached(store, green) {
          Ok(reached) => Phase::Brought {
            walk: Walk::from(to, reached.unwrap_or_default()),
            old,
          },
          // Sets never walked: whether it is a fast-forward is still asked, what it brings is not.
          Err(StoreRefused::Deferred { .. }) => {
            self.descent_begun(store, push, (None, old), &admitting, staged_peeled)?
          }
          Err(refused) => return Err(refused),
        }
      }
      _ => self.unwalked(store, push, &admitting, staged_peeled)?,
    };
    Ok(admitting)
  }

  /// One turn of `admitting` (module docs): a unit at least, then units until the quantum is spent. Whether the move
  /// is admitted ([`Admitting::admitted`] takes it).
  pub fn admit_turn(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &mut Admitting,
    quantum: Quantum<'_>,
  ) -> Result<bool, StoreRefused> {
    self.admit_turn_inner(store, push, admitting, None, quantum)
  }

  /// [`Repository::admit_turn`] with intra-batch `staged_peeled` visibility (Wave 12-C).
  pub fn admit_turn_with_staged(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &mut Admitting,
    staged_peeled: &StagedPeeled,
    quantum: Quantum<'_>,
  ) -> Result<bool, StoreRefused> {
    self.admit_turn_inner(store, push, admitting, Some(staged_peeled), quantum)
  }

  /// Shared paced turn driver for [`Self::admit_turn`] and [`Self::admit_turn_with_staged`].
  fn admit_turn_inner(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &mut Admitting,
    staged_peeled: Option<&StagedPeeled>,
    quantum: Quantum<'_>,
  ) -> Result<bool, StoreRefused> {
    let start = quantum.clock.now_ns();
    let mut pace = AdmitPace::new(start, start.saturating_add(quantum.ns));
    loop {
      let mut ran = 0usize;
      while ran < pace.stride {
        let phase = core::mem::replace(&mut admitting.phase, Phase::Taken);
        admitting.phase = self.admission_unit(store, push, admitting, phase, staged_peeled)?;
        ran = ran.saturating_add(1);
        if matches!(admitting.phase, Phase::Done(_)) {
          return Ok(true);
        }
      }
      if pace.check(quantum.clock, ran) {
        return Ok(false);
      }
    }
  }

  /// One unit of `phase`: the phase after it.
  fn admission_unit(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &Admitting,
    phase: Phase,
    staged_peeled: Option<&StagedPeeled>,
  ) -> Result<Phase, StoreRefused> {
    match phase {
      Phase::Brought { mut walk, old } => {
        if self.walk_unit(store, push, &mut walk)? {
          return Ok(Phase::Brought { walk, old });
        }
        let brought = walk.members();
        self.descent_begun(store, push, (Some(brought), old), admitting, staged_peeled)
      }
      Phase::Descent {
        brought,
        mut descent,
      } => match self.descent_unit(store, push, &mut descent)? {
        None => Ok(Phase::Descent { brought, descent }),
        Some(true) => {
          self.count(|counters| counters.fast_forwards = counters.fast_forwards.saturating_add(1));
          Ok(self.grown(admitting, brought))
        }
        Some(false) => self.unwalked(store, push, admitting, staged_peeled),
      },
      Phase::Base {
        mut descent,
        peeled,
      } => match self.base_search_unit(store, push, &mut descent, staged_peeled)? {
        Some(from) => Ok(self.remade(admitting, from, Some(peeled))),
        None => Ok(Phase::Base { descent, peeled }),
      },
      done @ (Phase::Done(_) | Phase::Taken) => Ok(done),
    }
  }

  /// One commit of a create's or a rewrite's search back for its base (A-850): the base once found, none once the
  /// history is walked to its roots with none found (`Some(None)`), or none to go on. Any committed version is a base,
  /// the moving green's own earlier ones too (a rewrite's base below its old head): each was made before the move;
  /// earlier moves staged in the same non-atomic batch (`staged_peeled`) are checked right after committed tips.
  fn base_search_unit(
    &self,
    store: &ContentStore,
    push: &Push,
    descent: &mut Descent,
    staged_peeled: Option<&StagedPeeled>,
  ) -> Result<Option<Option<StagedBase>>, StoreRefused> {
    if self.peeled_ids.is_empty() && staged_peeled.is_none_or(StagedPeeled::is_empty) {
      return Ok(Some(None));
    }
    let Some(id) = descent.next() else {
      return Ok(Some(None));
    };
    if let Some(&found) = self.peeled_ids.get(&id) {
      return Ok(Some(Some(StagedBase::Committed(found.0, found.1))));
    }
    if let Some(found) = staged_peeled.and_then(|staged| staged.get(&id)) {
      self.count(|counters| {
        counters.intra_batch_bases_hit = counters.intra_batch_bases_hit.saturating_add(1);
      });
      return Ok(Some(Some(found)));
    }
    self.count(|counters| counters.base_searched = counters.base_searched.saturating_add(1));
    for parent in self.parents(store, push, &id)? {
      descent.push(parent, self.generation(store, push, &parent)?);
    }
    Ok(descent.is_empty().then_some(None))
  }

  /// The admitted fast-forward: grown by what it brought where that was walked, else left for its first reader.
  fn grown(&self, admitting: &Admitting, brought: Option<Members>) -> Phase {
    match brought {
      Some(brought) => self.done(admitting, (brought, Some(admitting.to)), Reach::Grown),
      None => {
        self.count(|counters| counters.deferred = counters.deferred.saturating_add(1));
        self.done(
          admitting,
          (Members::default(), Some(admitting.to)),
          Reach::GrownUnwalked,
        )
      }
    }
  }

  /// First committed green other than `moving_green` currently heading `position`, if any.
  fn heading_other_green(&self, position: u64, moving_green: u64) -> Option<StagedBase> {
    let greens = self.heads.get(&position)?;
    let green = greens
      .iter()
      .copied()
      .find(|green| *green != moving_green)?;
    let newest = self.chains.get(&green).and_then(Chain::newest)?;
    Some(StagedBase::Committed(green, newest))
  }

  /// Direct O(1) A-850 base match for `peeled` across committed heads, committed `peeled_ids`, and
  /// earlier moves staged in the same non-atomic batch (`staged_peeled`).
  fn peeled_base(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &Admitting,
    peeled: Option<ObjectId>,
    staged_peeled: Option<&StagedPeeled>,
  ) -> Option<StagedBase> {
    let commit = peeled?;
    if commit != admitting.to
      && let Some(Place::Indexed { row, .. }) = self.locate(store, push, &commit)
      && let Some(base) = self.heading_other_green(row.position, admitting.green)
    {
      return Some(base);
    }
    if let Some(&found) = self.peeled_ids.get(&commit) {
      return Some(StagedBase::Committed(found.0, found.1));
    }
    let found = staged_peeled.and_then(|staged| staged.get(&commit))?;
    self.count(|counters| {
      counters.intra_batch_bases_hit = counters.intra_batch_bases_hit.saturating_add(1);
    });
    Some(found)
  }

  /// A create or a rewrite admitted with no walk (A-614 amended): its sets the closure of its head, derived on first
  /// read, from the green and version whose head is the move's own head where one is (found by its row, with no walk:
  /// a branch made at another's head), from the nearest derived ancestor otherwise.
  fn unwalked(
    &self,
    store: &ContentStore,
    push: &Push,
    admitting: &Admitting,
    staged_peeled: Option<&StagedPeeled>,
  ) -> Result<Phase, StoreRefused> {
    // A head neither pushed nor indexed is refused here, as the walk refused it, before the commit takes the push's
    // stage (a replayed record naming a commit nobody sent, `vcs_store`'s t_a662).
    let direct = match self.locate(store, push, &admitting.to) {
      Some(Place::Indexed { row, .. }) => self.heading_other_green(row.position, admitting.green),
      Some(Place::Pushed { .. }) => None,
      None => return Err(StoreRefused::Missing { id: admitting.to }),
    };
    // A-850: the version the move is made at, its base, which its sets and the fragments they are encoded from are
    // relative to. A tag (or a chain of them) of a commit another green heads takes that green's version, as a branch
    // made at another's head does; otherwise the search back from the commit it peels to, by generation number, to the
    // nearest commit a committed or staged-in-batch version peels to (a unit a commit, `Phase::Base`).
    let peeled = self.peel(store, push, admitting.to)?;
    if admitting.skip_base_search {
      return Ok(self.remade(admitting, None, peeled));
    }
    let from = direct.or_else(|| self.peeled_base(store, push, admitting, peeled, staged_peeled));
    match (from, peeled) {
      (None, Some(commit)) => {
        let generation = self.generation(store, push, &commit)?;
        Ok(Phase::Base {
          descent: Descent::back_from(commit, generation),
          peeled: commit,
        })
      }
      (from, peeled) => Ok(self.remade(admitting, from, peeled)),
    }
  }

  /// The admitted create or rewrite, its sets left for its first reader, made at `from` where its admission found a base.
  fn remade(
    &self,
    admitting: &Admitting,
    from: Option<StagedBase>,
    peeled: Option<ObjectId>,
  ) -> Phase {
    self.count(|counters| {
      counters.remade = counters.remade.saturating_add(1);
      counters.deferred = counters.deferred.saturating_add(1);
      if from.is_some() {
        counters.bases_found = counters.bases_found.saturating_add(1);
      }
    });
    self.done(
      admitting,
      (Members::default(), peeled),
      Reach::Remade { from },
    )
  }

  /// The admitted move, with what it brought and the commit its head peels to.
  fn done(
    &self,
    admitting: &Admitting,
    (brought, peeled): (Members, Option<ObjectId>),
    reach: Reach,
  ) -> Phase {
    Phase::Done(Box::new(Move {
      green: admitting.green,
      from: admitting.from,
      to: Some(admitting.to),
      peeled,
      brought,
      reach,
    }))
  }

  /// One object of `walk` (`Repository::walk`'s loop body): whether more remain.
  ///
  /// Reads the object's references before mutating `walk.seen`, `walk.indexed` or `walk.new`,
  /// pushing `id` back onto `walk.pending` if a read fails (for instance, on a let-go pack
  /// window). That leaves `walk` unchanged so an incremental derivation can resume in place
  /// once the window is brought back instead of restarting from the version's head.
  pub(super) fn walk_unit(
    &self,
    store: &ContentStore,
    push: &Push,
    walk: &mut Walk,
  ) -> Result<bool, StoreRefused> {
    let Some(id) = walk.pending.pop() else {
      return Ok(false);
    };
    if walk.seen.contains(&id) {
      return Ok(true);
    }
    let place = match self.locate(store, push, &id) {
      Some(place) => place,
      None => {
        walk.pending.push(id);
        return Err(StoreRefused::Missing { id });
      }
    };
    if let Place::Indexed { row, .. } = &place
      && walk.stop.contains(row.position)
    {
      walk.seen.insert(id);
      self.met_reached(row.kind);
      return Ok(true);
    }
    let references = match self.references(store, push, &id, &place) {
      Ok(references) => references,
      Err(refused) => {
        walk.pending.push(id);
        return Err(refused);
      }
    };
    walk.seen.insert(id);
    match &place {
      Place::Indexed { row, .. } => walk.indexed.push(row.position),
      Place::Pushed { .. } => {
        walk.new.push(id);
        walk.note_staged(push, &id);
      }
    }
    self.count(|counters| counters.walked = counters.walked.saturating_add(1));
    walk.pending.extend(references);
    Ok(true)
  }

  /// The fast-forward's question begun (`Repository::fast_forward`): decided at once where the ids or the generation
  /// numbers decide it, a descent otherwise.
  fn descent_begun(
    &self,
    store: &ContentStore,
    push: &Push,
    (brought, old): (Option<Members>, ObjectId),
    admitting: &Admitting,
    staged_peeled: Option<&StagedPeeled>,
  ) -> Result<Phase, StoreRefused> {
    let head = admitting.to;
    let commits = (
      self.locate(store, push, &head).map(|place| place.kind()),
      self.locate(store, push, &old).map(|place| place.kind()),
    );
    if commits != (Some(Kind::Commit), Some(Kind::Commit)) {
      return self.unwalked(store, push, admitting, staged_peeled);
    }
    let floor = self.generation(store, push, &old)?;
    let top = self.generation(store, push, &head)?;
    if head == old || top <= floor {
      self.count(|counters| {
        counters.decided_without_walk = counters.decided_without_walk.saturating_add(1);
      });
      if head == old {
        self.count(|counters| counters.fast_forwards = counters.fast_forwards.saturating_add(1));
        return Ok(self.grown(admitting, brought));
      }
      return self.unwalked(store, push, admitting, staged_peeled);
    }
    self.count(|counters| counters.descent_walks = counters.descent_walks.saturating_add(1));
    Ok(Phase::Descent {
      brought,
      descent: Descent {
        heap: BinaryHeap::from([(top, head)]),
        seen: BTreeSet::new(),
        ancestor: Some((old, floor)),
      },
    })
  }

  /// One commit of a fast-forward's descent: whether the ancestor was met, once decided.
  fn descent_unit(
    &self,
    store: &ContentStore,
    push: &Push,
    descent: &mut Descent,
  ) -> Result<Option<bool>, StoreRefused> {
    let Some((ancestor, floor)) = descent.ancestor else {
      return Ok(Some(false));
    };
    let Some((generation, id)) = descent.heap.pop() else {
      return Ok(Some(false));
    };
    if id == ancestor {
      return Ok(Some(true));
    }
    if generation <= floor || !descent.seen.insert(id) {
      return Ok(None);
    }
    for parent in self.parents(store, push, &id)? {
      descent
        .heap
        .push((self.generation(store, push, &parent)?, parent));
    }
    Ok(None)
  }
}

impl Descent {
  /// A walk back from `start`, of generation number `generation`, seeking no ancestor: a derivation's search for its
  /// base (`super::deriving`).
  pub(super) fn back_from(start: ObjectId, generation: u64) -> Descent {
    Descent {
      heap: BinaryHeap::from([(generation, start)]),
      seen: BTreeSet::new(),
      ancestor: None,
    }
  }

  /// The next commit of the walk back, newest first, once each; none when none is left.
  pub(super) fn next(&mut self) -> Option<ObjectId> {
    while let Some((_, id)) = self.heap.pop() {
      if self.seen.insert(id) {
        return Some(id);
      }
    }
    None
  }

  /// Whether no commit is left to walk back to.
  pub(super) fn is_empty(&self) -> bool {
    self.heap.is_empty()
  }

  /// `id`, a parent of generation number `generation`, to walk back to.
  pub(super) fn push(&mut self, id: ObjectId, generation: u64) {
    self.heap.push((generation, id));
  }
}

#[cfg(test)]
mod w12c_tests {
  use core::convert::Infallible;

  use slates_vcs::ContentStore;

  use super::{StagedBase, StagedPeeled};
  use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  use crate::store::{Incoming, Push, Repository, StoreRefused};

  fn content_store() -> ContentStore {
    let window = 64 * 1024;
    let budget = 64 * 1024 * 1024;
    ContentStore::new(window, budget).expect("content store")
  }

  fn build_commit(label: &str, parent: Option<ObjectId>) -> (ObjectId, Vec<(Kind, Vec<u8>)>) {
    let blob = format!("{label}\n").into_bytes();
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).expect("blob");
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 f.txt\0");
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).expect("tree");
    let parent_line = parent.map(|p| format!("parent {p}\n")).unwrap_or_default();
    let commit = format!(
      "tree {tree_id}\n{parent_line}author A <a@example.com> 1700000000 +0000\n\
       committer A <a@example.com> 1700000000 +0000\n\n{label}\n"
    )
    .into_bytes();
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).expect("commit");
    (
      commit_id,
      vec![
        (Kind::Blob, blob),
        (Kind::Tree, tree),
        (Kind::Commit, commit),
      ],
    )
  }

  fn build_tag(name: &str, target: ObjectId) -> (ObjectId, Vec<u8>) {
    let bytes = format!(
      "object {target}\ntype commit\ntag {name}\ntagger A <a@example.com> 1700000000 +0000\n\n{name}\n"
    )
    .into_bytes();
    (
      name_of(ObjectFormat::Sha1, Kind::Tag, &bytes).expect("tag"),
      bytes,
    )
  }

  fn sealed_push(repo: &Repository, store: &mut ContentStore, objects: &[(Kind, Vec<u8>)]) -> Push {
    let mut push = Push::new(ObjectFormat::Sha1);
    let naming = repo.naming();
    for (kind, bytes) in objects {
      push
        .admit::<_, Infallible>(
          store,
          &naming,
          Incoming {
            kind: *kind,
            claimed: None,
            content: bytes,
            depth: 0,
          },
        )
        .expect("admit object");
    }
    repo.seal(store, &mut push).expect("seal");
    push
  }

  fn assert_resolved_commit(
    repo: &mut Repository,
    store: &mut ContentStore,
    push: &mut Push,
    moves: [crate::store::Move; 3],
  ) {
    let versions = repo.commit(store, push, &moves).expect("commit resolved");
    assert_eq!(versions, vec![0, 0, 0]);
    assert_eq!(repo.version_base(10, 0), None);
    assert_eq!(repo.version_base(11, 0), Some((10, 0)));
    assert_eq!(repo.version_base(12, 0), Some((10, 0)));
  }

  /// Wave 12-C: on an empty repository (`peeled_ids.is_empty()`), `unwalked` and `base_search_unit`
  /// must match `staged_peeled` for both same-commit `Place::Pushed` commits/annotated tags and
  /// descendant commits, while `Repository::commit` refuses unresolved `StagedBase::Pending`.
  #[test]
  fn t_empty_repo_staged_peeled_visibility_and_pending_commit_guard() {
    let mut store = content_store();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let (c1, mut objs) = build_commit("c1", None);
    let (c2, objs2) = build_commit("c2", Some(c1));
    objs.extend(objs2);
    let (tag_c1, tag_c1_bytes) = build_tag("t-c1", c1);
    let (tag_c2, tag_c2_bytes) = build_tag("t-c2", c2);
    objs.push((Kind::Tag, tag_c1_bytes));
    objs.push((Kind::Tag, tag_c2_bytes));
    let mut push = sealed_push(&repo, &mut store, &objs);

    let mut staged = StagedPeeled::default();
    let m1 = repo
      .admit_with_staged(&store, &push, 10, Some(c1), &staged)
      .expect("m1");
    assert_eq!(m1.staged_base(), None);
    assert!(staged.insert_if_absent(c1, StagedBase::Pending(0)));

    let m_dup = repo
      .admit_with_staged(&store, &push, 11, Some(tag_c1), &staged)
      .expect("m_dup");
    assert_eq!(m_dup.staged_base(), Some(StagedBase::Pending(0)));
    assert_eq!(m_dup.base(), None);

    let m2 = repo
      .admit_with_staged(&store, &push, 12, Some(tag_c2), &staged)
      .expect("m2");
    assert_eq!(m2.staged_base(), Some(StagedBase::Pending(0)));
    assert_eq!(repo.counters().intra_batch_bases_hit, 2);

    let refused = repo.commit(&mut store, &mut push, &[m1.clone(), m2.clone()]);
    assert_eq!(
      refused,
      Err(StoreRefused::Base {
        green: 12,
        version: 0
      })
    );
    assert_resolved_commit(
      &mut repo,
      &mut store,
      &mut push,
      [
        m1,
        m_dup.resolve_pending_base((10, 0)),
        m2.resolve_pending_base((10, 0)),
      ],
    );
  }

  /// Wave 12-C: `Repository::based_with_prior` accepts valid `j < i` prior moves (same commit or
  /// strictly smaller generation) and refuses self-refs, forward refs, and non-monotonic gens.
  #[test]
  fn t_based_with_prior_validates_intra_record_bases_and_monotonicity() {
    let mut store = content_store();
    let repo = Repository::new(ObjectFormat::Sha1);
    let (c1, mut objs) = build_commit("c1", None);
    let (c2, objs2) = build_commit("c2", Some(c1));
    objs.extend(objs2);
    let (tag_c1, tag_c1_bytes) = build_tag("t-c1", c1);
    objs.push((Kind::Tag, tag_c1_bytes));
    let push = sealed_push(&repo, &mut store, &objs);

    let m1 = repo
      .admit_for_replay(&store, &push, 100, Some(c1))
      .expect("m1");
    let m_dup = repo
      .admit_for_replay(&store, &push, 101, Some(tag_c1))
      .expect("m_dup");
    let m2 = repo
      .admit_for_replay(&store, &push, 102, Some(c2))
      .expect("m2");

    // Self-reference (empty prior) must refuse.
    assert_eq!(
      repo.based_with_prior(&store, &push, m1.clone(), Some((100, 0)), &[]),
      Err(StoreRefused::Base {
        green: 100,
        version: 0
      })
    );
    // Valid same-commit prior move accepted.
    assert_eq!(repo.counters().bases_found, 0);
    let prior = [(100, 0, c1)];
    let ok_dup = repo
      .based_with_prior(&store, &push, m_dup, Some((100, 0)), &prior)
      .expect("dup ok");
    assert_eq!(ok_dup.base(), Some((100, 0)));
    // Valid lower-generation prior move accepted.
    let ok_child = repo
      .based_with_prior(&store, &push, m2, Some((100, 0)), &prior)
      .expect("child ok");
    assert_eq!(ok_child.base(), Some((100, 0)));
    assert_eq!(
      repo.counters().bases_found,
      2,
      "based_with_prior must bump bases_found when installing a base onto an unbased replay move"
    );
    // Re-basing an already-based move must not double-count bases_found.
    let ok_rebased = repo
      .based_with_prior(&store, &push, ok_child, Some((100, 0)), &prior)
      .expect("rebase ok");
    assert_eq!(ok_rebased.base(), Some((100, 0)));
    assert_eq!(repo.counters().bases_found, 2);
    // Higher-generation prior move (`c2` as base for `c1`) must refuse!
    let bad_order = [(102, 0, c2)];
    assert_eq!(
      repo.based_with_prior(&store, &push, m1, Some((102, 0)), &bad_order),
      Err(StoreRefused::Base {
        green: 102,
        version: 0
      })
    );
  }
}
