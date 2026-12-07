//! Cooperatively-sliced want visibility verification for upload-pack (§4.17.2 "Access", A-745,
//! A-958): proves every wanted object exists in the repository and is reachable from at least one
//! ref visible to the reader (`uploadpack.allowReachableSHA1InWant` combined with
//! `transfer.hideRefs`).
//!
//! **One unified path across v2, v0/v1, and single-shot/stepped callers.**
//! 1. **O(1) whole-repo proof (`all_objects_visible`)**: when the repository has at least one
//!    visible ref, `Repository::whole_repo_reachable()` holds (every committed object in
//!    `0..next_position` is proven reachable from live refs), and `Repository::all_live_refs_visible`
//!    holds (zero live refs are hidden by read policy), every existing object in the repository is
//!    visible with zero graph walks; wants only verify existence (`Graph::node`).
//! 2. **O(W log R) visible-tip proof**: when `!all_objects_visible`, any want whose position is
//!    directly a visible ref head is accepted immediately without touching reach sets or trees.
//! 3. **O(N) single shared reachability check (never O(W × N))**: remaining non-tip wants are
//!    checked together against each visible ref's derived reach set (one ref per unit), and only if
//!    any remain against refs whose reach sets are still deferred, by one shared cooperatively
//!    sliced traversal (commits-only with generation pruning when every unresolved want is a
//!    commit; commits, tags, and single-entry-per-unit tree reads otherwise). Every allocation is
//!    charged to the request's [`Admission`] and released once verification finishes, and any
//!    let-go pack window pauses the traversal in place without restarting.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;

use super::{Refusal, Served};
use crate::negotiation::{self, Graph as _};
use crate::object_name::{Kind, ObjectId};
use crate::store::{GraphFault, StoreGraph, StoreRefused};
use crate::{Admission, Hold, to_u64};

/// Format: number of object positions represented by one `u64` bitmap word in [`Visited`].
const WORD_BITS: u64 = u64::BITS as u64;

/// Format: byte size of one `u64` bitmap word in [`Visited`].
const WORD_BYTES: u64 = size_of::<u64>() as u64;

/// Whether every committed object in `served.repository` is guaranteed reachable from at least one
/// ref in `served.refs` (zero unreachable objects and zero hidden live refs).
pub(super) fn all_objects_visible(served: &Served<'_>) -> bool {
  !served.refs.is_empty()
    && served.repository.whole_repo_reachable()
    && served.repository.all_live_refs_visible(served.refs)
}

/// Outcome of initializing want visibility verification for a fetch request.
pub(super) enum BegunVisibility {
  /// Every wanted object is already proven visible (or `wants` is empty).
  Visible,
  /// Non-tip wants require stepped reachability verification against visible refs.
  Checking(Box<WantVisibility>),
}

/// Result of stepping [`WantVisibility`] within one shard quantum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisibilityStep {
  /// More units remain; yield and call [`WantVisibility::step`] again.
  More,
  /// A read stopped on a let-go pack window; bring the window back and resume in place.
  Paused,
  /// Every wanted object has been proven reachable from visible refs.
  Visible,
}

/// Compact visited-node set charged to the request's [`Admission`] via [`Hold`]s so every byte is
/// returned once verification completes: starts sparse (`BTreeSet<u64>`) and switches to a dense
/// bitset over `start..` whenever a bitset costs fewer bytes than the sparse entries.
#[derive(Debug, Default)]
struct Visited {
  form: VisitedForm,
  charged: u64,
}

/// Backing storage for [`Visited`].
#[derive(Debug)]
enum VisitedForm {
  Sparse(BTreeSet<u64>),
  Bits { start: u64, words: Vec<u64> },
}

impl Default for VisitedForm {
  fn default() -> Self {
    Self::Sparse(BTreeSet::new())
  }
}

impl Visited {
  /// Whether `node` has already been visited.
  fn contains(&self, node: u64) -> bool {
    match &self.form {
      VisitedForm::Sparse(set) => set.contains(&node),
      VisitedForm::Bits { start, words } => bit_is_set(*start, words, node),
    }
  }

  /// Inserts `node`, charging any net byte growth to `admission` and recording its [`Hold`].
  fn insert(
    &mut self,
    node: u64,
    admission: &mut Admission,
    holds: &mut Vec<Hold>,
  ) -> Result<(), Refusal> {
    let added = match &mut self.form {
      VisitedForm::Sparse(set) => set.insert(node),
      VisitedForm::Bits { start, words } => set_bit_word(start, words, node),
    };
    if !added {
      return Ok(());
    }
    self.maybe_switch_to_bits();
    let needed = self.bytes();
    if needed > self.charged {
      let delta = needed.saturating_sub(self.charged);
      let hold = admission.hold(delta).map_err(Refusal::PastAdmission)?;
      holds.push(hold);
      self.charged = needed;
    }
    Ok(())
  }

  /// Current tracked byte footprint of this visited set.
  fn bytes(&self) -> u64 {
    match &self.form {
      VisitedForm::Sparse(set) => WORD_BYTES.saturating_mul(to_u64(set.len())),
      VisitedForm::Bits { words, .. } => WORD_BYTES.saturating_mul(to_u64(words.len())),
    }
  }

  /// Switches from sparse `BTreeSet` to dense bitset once the dense bitset uses fewer words.
  fn maybe_switch_to_bits(&mut self) {
    let VisitedForm::Sparse(set) = &self.form else {
      return;
    };
    let (Some(&first), Some(&last)) = (set.first(), set.last()) else {
      return;
    };
    let aligned = first.saturating_sub(first.checked_rem(WORD_BITS).unwrap_or(0));
    let span_words = last
      .saturating_sub(aligned)
      .saturating_add(1)
      .div_ceil(WORD_BITS);
    if span_words >= to_u64(set.len()) {
      return;
    }
    let Ok(word_count) = usize::try_from(span_words) else {
      return;
    };
    let mut start = aligned;
    let mut words = vec![0u64; word_count];
    for &pos in set {
      let _ = set_bit_word(&mut start, &mut words, pos);
    }
    self.form = VisitedForm::Bits { start, words };
  }
}

/// Returns whether `position`'s bit is set in `words` starting at `start`.
fn bit_is_set(start: u64, words: &[u64], position: u64) -> bool {
  let Some(offset) = position.checked_sub(start) else {
    return false;
  };
  let Ok(index) = usize::try_from(offset.checked_div(WORD_BITS).unwrap_or(0)) else {
    return false;
  };
  let shift = u32::try_from(offset.checked_rem(WORD_BITS).unwrap_or(0)).unwrap_or(0);
  words
    .get(index)
    .is_some_and(|word| (*word & 1u64.wrapping_shl(shift)) != 0)
}

/// Sets `position`'s bit in `(start, words)`, growing `words` on either side if needed.
fn set_bit_word(start: &mut u64, words: &mut Vec<u64>, position: u64) -> bool {
  let aligned = position.saturating_sub(position.checked_rem(WORD_BITS).unwrap_or(0));
  if words.is_empty() {
    *start = aligned;
  } else if aligned < *start {
    let prepend = usize::try_from(
      start
        .saturating_sub(aligned)
        .checked_div(WORD_BITS)
        .unwrap_or(0),
    )
    .unwrap_or(0);
    words.splice(0..0, core::iter::repeat_n(0u64, prepend));
    *start = aligned;
  }
  let offset = position.saturating_sub(*start);
  let Ok(index) = usize::try_from(offset.checked_div(WORD_BITS).unwrap_or(0)) else {
    return false;
  };
  if index >= words.len() {
    words.resize(index.saturating_add(1), 0);
  }
  let shift = u32::try_from(offset.checked_rem(WORD_BITS).unwrap_or(0)).unwrap_or(0);
  let mask = 1u64.wrapping_shl(shift);
  match words.get_mut(index) {
    Some(word) if (*word & mask) == 0 => {
      *word |= mask;
      true
    }
    _ => false,
  }
}

/// Phase of a [`WantVisibility`] verification.
#[derive(Debug)]
enum Phase {
  /// Checking derived reach sets of visible refs `ref_at..`, collecting deferred heads.
  DerivedRefs { ref_at: usize },
  /// Shared commit-only walk (generation >= `floor`) from deferred visible heads.
  WalkCommits { floor: u64 },
  /// Shared commit/tag/tree walk from deferred visible heads, slicing trees one entry per unit.
  WalkObjects,
}

/// Active tree whose unresolved entry ids are being resolved one entry per unit.
struct TakingTree {
  entries: Vec<ObjectId>,
  hold: Hold,
}

/// Cooperatively-sliced visibility verifier for non-tip wants when `!all_objects_visible`.
pub(super) struct WantVisibility {
  /// Remaining wants not yet proven visible: `position -> (first_request_index, id)`.
  unresolved: BTreeMap<u64, (usize, ObjectId)>,
  /// First nonexistent want encountered in request order (`index >` every entry in `unresolved`).
  first_missing: Option<(usize, ObjectId)>,
  /// Heads of visible refs whose reach sets were still deferred during [`Phase::DerivedRefs`].
  deferred_heads: Vec<u64>,
  /// Traversal stack for [`Phase::WalkCommits`] and [`Phase::WalkObjects`].
  stack: Vec<u64>,
  /// Peak charged `stack` length.
  stack_peak: usize,
  /// Visited nodes during the deferred graph walk.
  seen: Visited,
  /// Open tree whose entries are being taken one unit at a time during [`Phase::WalkObjects`].
  taking: Option<TakingTree>,
  /// Current verification phase.
  phase: Phase,
  /// Temporary admission holds released when verification ends ([`WantVisibility::release`]).
  holds: Vec<Hold>,
}

impl WantVisibility {
  /// Initializes want visibility verification for `wants`.
  ///
  /// Fast-exits immediately with [`BegunVisibility::Visible`] when `wants` is empty, when
  /// [`all_objects_visible`] holds and every want exists, or when every want is a visible ref tip.
  pub(super) fn begin(
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    wants: &[ObjectId],
    admission: &mut Admission,
  ) -> Result<BegunVisibility, Refusal> {
    let Some(&first_want) = wants.first() else {
      return Ok(BegunVisibility::Visible);
    };
    if served.refs.is_empty() {
      return Err(not_ours(first_want));
    }
    if all_objects_visible(served) {
      return check_all_exist(graph, wants);
    }
    begin_filtered(graph, served, wants, admission)
  }

  /// Resolves want visibility synchronously to completion (used by single-shot `upload::serve`).
  pub(super) fn resolve_all(
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    wants: &[ObjectId],
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let BegunVisibility::Checking(vis) = Self::begin(graph, served, wants, admission)? else {
      return Ok(());
    };
    let mut vis = *vis;
    let outcome = loop {
      match vis.step(graph, served, admission, &mut || false) {
        Ok(VisibilityStep::Visible) => break Ok(()),
        Ok(VisibilityStep::More) => {}
        Ok(VisibilityStep::Paused) => {
          let fault = graph.fault().unwrap_or(GraphFault::NoRow { position: 0 });
          break Err(Refusal::Store(fault));
        }
        Err(refusal) => break Err(refusal),
      }
    };
    vis.release(admission);
    outcome
  }

  /// Releases every temporary admission hold owned by this verifier back into `admission`.
  pub(super) fn release(mut self, admission: &mut Admission) {
    if let Some(taking) = self.taking.take() {
      admission.release(taking.hold);
    }
    for hold in self.holds.drain(..) {
      admission.release(hold);
    }
  }

  /// Advances verification by one or more bounded units until `spent()` reports the shard quantum
  /// exhausted, a let-go pack window is encountered ([`VisibilityStep::Paused`]), all wants are
  /// proven visible ([`VisibilityStep::Visible`]), or a refusal is decided.
  pub(super) fn step(
    &mut self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<VisibilityStep, Refusal> {
    loop {
      let progressed = match self.phase {
        Phase::DerivedRefs { ref_at } => self.step_derived_ref(graph, served, ref_at, admission)?,
        Phase::WalkCommits { floor } => self.step_commit(graph, floor, admission)?,
        Phase::WalkObjects => self.step_object(graph, admission)?,
      };
      if progressed != VisibilityStep::More || spent() {
        return Ok(progressed);
      }
    }
  }

  /// Checks one visible ref's derived reach set, or transitions to the deferred graph walk once
  /// all visible refs have been inspected.
  fn step_derived_ref(
    &mut self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    ref_at: usize,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let Some(named) = served.refs.get(ref_at) else {
      return self.begin_deferred_walk(graph, admission);
    };
    self.phase = Phase::DerivedRefs {
      ref_at: ref_at.saturating_add(1),
    };
    let Some(head) = graph.head(named.green) else {
      return Ok(VisibilityStep::More);
    };
    let versions = served.repository.versions(named.green);
    let Some(newest) = versions.checked_sub(1) else {
      return Ok(VisibilityStep::More);
    };
    match served.repository.reached(served.store, named.green, newest) {
      Ok(positions) => {
        self.unresolved.retain(|pos, _| !positions.contains(*pos));
        if self.unresolved.is_empty() {
          return self.finish_when_unresolved_empty();
        }
      }
      Err(StoreRefused::Deferred { .. }) => {
        let hold = admission.hold(WORD_BYTES).map_err(Refusal::PastAdmission)?;
        self.holds.push(hold);
        self.deferred_heads.push(head);
      }
      Err(refused) => return Err(Refusal::Store(GraphFault::Store(refused))),
    }
    Ok(VisibilityStep::More)
  }

  /// Transitions from derived-ref inspection into either immediate refusal (no deferred heads) or
  /// one shared commit-only / full-object graph walk over deduplicated deferred heads.
  fn begin_deferred_walk(
    &mut self,
    graph: &StoreGraph<'_>,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    if self.deferred_heads.is_empty() {
      return Err(self.earliest_refusal());
    }
    self.deferred_heads.sort_unstable();
    self.deferred_heads.dedup();
    let commits_only = self
      .unresolved
      .keys()
      .all(|&pos| graph.kind(pos) == Kind::Commit);
    if let Some(fault) = graph.fault() {
      return Err(Refusal::Store(fault));
    }
    let heads = core::mem::take(&mut self.deferred_heads);
    self.push_stack_batch(&heads, admission)?;
    self.phase = if commits_only {
      let floor = self.min_unresolved_generation(graph)?;
      Phase::WalkCommits { floor }
    } else {
      Phase::WalkObjects
    };
    Ok(VisibilityStep::More)
  }

  /// Minimum commit generation among `self.unresolved` for pruning [`Phase::WalkCommits`].
  fn min_unresolved_generation(&self, graph: &StoreGraph<'_>) -> Result<u64, Refusal> {
    let mut floor = u64::MAX;
    for &pos in self.unresolved.keys() {
      let generation = graph.commit(pos).map_or(0, |row| row.generation);
      if let Some(fault) = graph.fault() {
        return Err(Refusal::Store(fault));
      }
      floor = floor.min(generation);
    }
    Ok(if floor == u64::MAX { 0 } else { floor })
  }

  /// Advances [`Phase::WalkCommits`] by one node popped from `self.stack`.
  fn step_commit(
    &mut self,
    graph: &StoreGraph<'_>,
    floor: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let Some(node) = self.stack.pop() else {
      return Err(self.earliest_refusal());
    };
    if self.seen.contains(node) {
      return Ok(VisibilityStep::More);
    }
    match graph.kind(node) {
      Kind::Tag => self.visit_tag_for_commits(graph, node, admission),
      Kind::Commit => self.visit_commit_for_commits(graph, node, floor, admission),
      Kind::Tree | Kind::Blob => {
        self.seen.insert(node, admission, &mut self.holds)?;
        Ok(VisibilityStep::More)
      }
    }
  }

  /// Peels one tag node during [`Phase::WalkCommits`], pausing cleanly on a let-go pack window.
  fn visit_tag_for_commits(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let target = graph.target(node);
    if let Some(status) = self.check_read_fault(graph, node)? {
      return Ok(status);
    }
    self.seen.insert(node, admission, &mut self.holds)?;
    if let Some(next) = target
      && !self.seen.contains(next)
    {
      self.push_stack(next, admission)?;
    }
    Ok(VisibilityStep::More)
  }

  /// Visits one commit during [`Phase::WalkCommits`], pruning parents below `floor`.
  fn visit_commit_for_commits(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
    floor: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let row = graph.commit(node);
    if let Some(status) = self.check_read_fault(graph, node)? {
      return Ok(status);
    }
    self.unresolved.remove(&node);
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    let parents: Vec<u64> = if row.is_some_and(|commit| commit.generation >= floor) {
      let parents: Vec<u64> = graph.parents(node).collect();
      if let Some(status) = self.check_read_fault(graph, node)? {
        return Ok(status);
      }
      parents
    } else {
      Vec::new()
    };
    self.seen.insert(node, admission, &mut self.holds)?;
    self.push_unseen(&parents, admission)?;
    Ok(VisibilityStep::More)
  }

  /// Advances [`Phase::WalkObjects`] by one tree entry (if a tree is open) or one node from
  /// `self.stack`.
  fn step_object(
    &mut self,
    graph: &StoreGraph<'_>,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    if let Some(taking) = self.taking.take() {
      return self.step_taking_entry(graph, taking, admission);
    }
    let Some(node) = self.stack.pop() else {
      return Err(self.earliest_refusal());
    };
    self.unresolved.remove(&node);
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    if self.seen.contains(node) {
      return Ok(VisibilityStep::More);
    }
    match graph.kind(node) {
      Kind::Commit => self.visit_commit_for_objects(graph, node, admission),
      Kind::Tree => self.open_tree_for_objects(graph, node, admission),
      Kind::Tag => self.visit_tag_for_objects(graph, node, admission),
      Kind::Blob => {
        self.seen.insert(node, admission, &mut self.holds)?;
        Ok(VisibilityStep::More)
      }
    }
  }

  /// Resolves one entry of an open [`TakingTree`] during [`Phase::WalkObjects`].
  fn step_taking_entry(
    &mut self,
    graph: &StoreGraph<'_>,
    mut taking: TakingTree,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let Some(entry_id) = taking.entries.pop() else {
      admission.release(taking.hold);
      return Ok(VisibilityStep::More);
    };
    let resolved = graph.entry_node(&entry_id);
    if graph.is_waiting() {
      taking.entries.push(entry_id);
      self.taking = Some(taking);
      return Ok(VisibilityStep::Paused);
    }
    if let Some(fault) = graph.fault() {
      admission.release(taking.hold);
      return Err(Refusal::Store(fault));
    }
    if let Some(child) = resolved {
      self.unresolved.remove(&child);
      if self.unresolved.is_empty() {
        admission.release(taking.hold);
        return self.finish_when_unresolved_empty();
      }
      if !self.seen.contains(child)
        && graph.kind(child) != Kind::Blob
        && let Err(err) = self.push_stack(child, admission)
      {
        admission.release(taking.hold);
        return Err(err);
      }
    }
    if taking.entries.is_empty() {
      admission.release(taking.hold);
    } else {
      self.taking = Some(taking);
    }
    Ok(VisibilityStep::More)
  }

  /// Visits one commit during [`Phase::WalkObjects`], queuing its root tree and parents.
  fn visit_commit_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let row = graph.commit(node);
    let parents: Vec<u64> = graph.parents(node).collect();
    if let Some(status) = self.check_read_fault(graph, node)? {
      return Ok(status);
    }
    self.seen.insert(node, admission, &mut self.holds)?;
    if let Some(commit) = row {
      self.unresolved.remove(&commit.tree);
      if self.unresolved.is_empty() {
        return self.finish_when_unresolved_empty();
      }
      if !self.seen.contains(commit.tree) {
        self.push_stack(commit.tree, admission)?;
      }
    }
    self.push_unseen(&parents, admission)?;
    Ok(VisibilityStep::More)
  }

  /// Opens one tree during [`Phase::WalkObjects`] and stores its unresolved entry ids in
  /// `self.taking` so subsequent units resolve them one entry at a time.
  fn open_tree_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    graph.opening_tree(node, admission);
    let entries = graph.entry_ids(node);
    if let Some(status) = self.check_read_fault(graph, node)? {
      return Ok(status);
    }
    self.seen.insert(node, admission, &mut self.holds)?;
    if !entries.is_empty() {
      let bytes = to_u64(size_of::<ObjectId>()).saturating_mul(to_u64(entries.len()));
      let hold = admission.hold(bytes).map_err(Refusal::PastAdmission)?;
      self.taking = Some(TakingTree { entries, hold });
    }
    Ok(VisibilityStep::More)
  }

  /// Visits one tag during [`Phase::WalkObjects`], queuing its non-blob target.
  fn visit_tag_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let target = graph.target(node);
    if let Some(status) = self.check_read_fault(graph, node)? {
      return Ok(status);
    }
    self.seen.insert(node, admission, &mut self.holds)?;
    if let Some(next) = target {
      self.unresolved.remove(&next);
      if self.unresolved.is_empty() {
        return self.finish_when_unresolved_empty();
      }
      if !self.seen.contains(next) && graph.kind(next) != Kind::Blob {
        self.push_stack(next, admission)?;
      }
    }
    Ok(VisibilityStep::More)
  }

  /// Checks whether the most recent read on `node` paused on a let-go pack window (re-queuing
  /// `node` for in-place resume) or recorded a hard graph fault.
  fn check_read_fault(
    &mut self,
    graph: &StoreGraph<'_>,
    node: u64,
  ) -> Result<Option<VisibilityStep>, Refusal> {
    if graph.is_waiting() {
      self.stack.push(node);
      return Ok(Some(VisibilityStep::Paused));
    }
    if let Some(fault) = graph.fault() {
      return Err(Refusal::Store(fault));
    }
    Ok(None)
  }

  /// Pushes `node` onto `self.stack`, charging any new peak depth to `admission`.
  fn push_stack(&mut self, node: u64, admission: &mut Admission) -> Result<(), Refusal> {
    self.stack.push(node);
    self.charge_stack_peak(admission)
  }

  /// Pushes all `nodes` onto `self.stack`, charging any new peak depth to `admission`.
  fn push_stack_batch(&mut self, nodes: &[u64], admission: &mut Admission) -> Result<(), Refusal> {
    self.stack.extend_from_slice(nodes);
    self.charge_stack_peak(admission)
  }

  /// Pushes each node in `nodes` not already in `self.seen` onto `self.stack`.
  fn push_unseen(&mut self, nodes: &[u64], admission: &mut Admission) -> Result<(), Refusal> {
    for &node in nodes {
      if !self.seen.contains(node) {
        self.stack.push(node);
      }
    }
    self.charge_stack_peak(admission)
  }

  /// Charges any `self.stack.len()` growth past `self.stack_peak` as a temporary hold.
  fn charge_stack_peak(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    if self.stack.len() <= self.stack_peak {
      return Ok(());
    }
    let grow = self.stack.len().saturating_sub(self.stack_peak);
    let bytes = WORD_BYTES.saturating_mul(to_u64(grow));
    let hold = admission.hold(bytes).map_err(Refusal::PastAdmission)?;
    self.holds.push(hold);
    self.stack_peak = self.stack.len();
    Ok(())
  }

  /// Completes verification once `self.unresolved` is empty: returns [`VisibilityStep::Visible`]
  /// unless an earlier missing want (`self.first_missing`) must be refused.
  fn finish_when_unresolved_empty(&self) -> Result<VisibilityStep, Refusal> {
    match self.first_missing {
      Some((_, id)) => Err(not_ours(id)),
      None => Ok(VisibilityStep::Visible),
    }
  }

  /// Refusal naming the earliest non-visible or missing want in original request order.
  fn earliest_refusal(&self) -> Refusal {
    let best = self
      .unresolved
      .values()
      .copied()
      .chain(self.first_missing)
      .min_by_key(|(index, _)| *index);
    match best {
      Some((_, id)) => not_ours(id),
      None => Refusal::Store(GraphFault::NoRow { position: 0 }),
    }
  }
}

/// Checks every want in `wants` exists when [`all_objects_visible`] already guarantees reachability.
fn check_all_exist(graph: &StoreGraph<'_>, wants: &[ObjectId]) -> Result<BegunVisibility, Refusal> {
  if let Some(&id) = wants.iter().find(|id| graph.node(id).is_none()) {
    if let Some(fault) = graph.fault() {
      return Err(Refusal::Store(fault));
    }
    return Err(not_ours(id));
  }
  Ok(BegunVisibility::Visible)
}

/// Initializes a [`WantVisibility`] when `!all_objects_visible`: accepts visible ref tips in
/// O(W log R) and collects only non-tip existing wants (before the first missing want, if any).
fn begin_filtered(
  graph: &StoreGraph<'_>,
  served: &Served<'_>,
  wants: &[ObjectId],
  admission: &mut Admission,
) -> Result<BegunVisibility, Refusal> {
  let tips = sorted_visible_tips(graph, served);
  let mut unresolved: BTreeMap<u64, (usize, ObjectId)> = BTreeMap::new();
  let mut first_missing: Option<(usize, ObjectId)> = None;
  let before = admission.left();
  for (index, &id) in wants.iter().enumerate() {
    let Some(node) = graph.node(&id) else {
      first_missing = Some((index, id));
      break;
    };
    if tips.binary_search(&node).is_ok() {
      continue;
    }
    if let std::collections::btree_map::Entry::Vacant(slot) = unresolved.entry(node) {
      if let Err(past) = admission.charge_items::<(u64, usize, ObjectId)>(1) {
        let held = admission.held_since(before);
        admission.release(held);
        return Err(Refusal::PastAdmission(past));
      }
      slot.insert((index, id));
    }
  }
  let initial_hold = admission.held_since(before);
  if unresolved.is_empty() {
    admission.release(initial_hold);
    return match first_missing {
      Some((_, id)) => Err(not_ours(id)),
      None => Ok(BegunVisibility::Visible),
    };
  }
  Ok(BegunVisibility::Checking(Box::new(WantVisibility {
    unresolved,
    first_missing,
    deferred_heads: Vec::new(),
    stack: Vec::new(),
    stack_peak: 0,
    seen: Visited::default(),
    taking: None,
    phase: Phase::DerivedRefs { ref_at: 0 },
    holds: vec![initial_hold],
  })))
}

/// Sorted deduplicated positions of every visible ref's current head.
fn sorted_visible_tips(graph: &StoreGraph<'_>, served: &Served<'_>) -> Vec<u64> {
  let mut tips: Vec<u64> = served
    .refs
    .iter()
    .filter_map(|named| graph.head(named.green))
    .collect();
  tips.sort_unstable();
  tips.dedup();
  tips
}

/// Constructs a `Refusal::Negotiation(NotOurs { id })`.
fn not_ours(id: ObjectId) -> Refusal {
  Refusal::Negotiation(negotiation::Refusal::NotOurs { id })
}
