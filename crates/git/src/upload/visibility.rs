//! Cooperatively-sliced object visibility verification for upload-pack (§4.17.2 "Access", A-745,
//! A-958): proves whether requested objects exist in the repository and are reachable from at
//! least one ref visible to the reader (`uploadpack.allowReachableSHA1InWant` combined with
//! `transfer.hideRefs`).
//!
//! **One unified path across v2 `fetch`, v0/v1 `fetch`, v2 `object-info`, and single-shot/stepped
//! callers.**
//! 1. **O(1) whole-repo proof (`all_objects_visible`)**: when the repository has at least one
//!    visible ref, `Repository::whole_repo_reachable()` holds (every committed object in
//!    `0..next_position` is proven reachable from live refs), and `Repository::all_live_refs_visible`
//!    holds (zero live refs are hidden by read policy), every existing object in the repository is
//!    visible with zero graph walks; `fetch` wants only verify existence (`Graph::node`), and
//!    `object-info` reads metadata directly.
//! 2. **O(W log R) visible-tip proof**: when `!all_objects_visible`, any requested object whose
//!    position is directly a visible ref head is accepted immediately without touching reach sets
//!    or trees.
//! 3. **O(N) single shared reachability check (never O(W × N))**: remaining non-tip positions are
//!    checked together against each visible ref's derived reach set via zero-allocation
//!    [`crate::store::Repository::reached_has`] (one `(ref, position)` descent per unit, skipping
//!    deferred refs in O(1)), and only if any remain against refs whose reach sets are still
//!    deferred, by one shared cooperatively sliced traversal (commits-only with generation pruning
//!    when every unresolved object is a commit; commits, tags, and single-entry-per-unit tree reads
//!    otherwise). Every verifier allocation is charged to the request's [`Admission`] before
//!    admission room back once verification finishes, per-root-tree position/read-cache breadth
//!    resets via `commit_begun` on first entry to each root tree (commit trees, tag-targeted
//!    trees, and direct-tree refs), and any let-go pack window pauses the traversal in place
//!    without restarting or double-charging `opening_tree`.

use core::ops::Bound;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::mem::size_of;

use super::{Refusal, Served};
use crate::negotiation::{self, Graph as _};
use crate::object_name::{Kind, ObjectId};
use crate::store::{GraphFault, StoreGraph};
use crate::{Admission, Hold, PastAdmission, to_u64};

/// Format: number of object positions represented by one `u64` bitmap word in [`Visited`].
const WORD_BITS: u64 = u64::BITS as u64;

/// Format: byte size of one `u64` bitmap word in [`Visited`].
const WORD_BYTES: u64 = size_of::<u64>() as u64;

/// Format: branching factor `B` of Rust's standard library B-tree (`alloc::collections::btree::node`,
/// tier C): a node holds at most `2B - 1` entries and every non-root node at least `B - 1`.
const BTREE_B: usize = 6;

/// Derived: worst-case amortized heap bytes per entry of `BTreeMap<K, V>` / `BTreeSet<K>`
/// (matching `crates/cluster/src/content.rs`'s `btree_entry_bytes`): a leaf holds `2B - 1` keys
/// and values plus parent/index/len metadata, an internal node adds `2B` child pointers, each
/// rounded up to a power-of-two allocator size class, divided by minimum fill `B - 1`.
fn btree_entry_bytes<K, V>() -> u64 {
  let capacity = BTREE_B.saturating_mul(2).saturating_sub(1);
  let link = size_of::<usize>();
  let leaf = link
    .saturating_add(size_of::<u16>().saturating_mul(2))
    .saturating_add(
      size_of::<K>()
        .saturating_add(size_of::<V>())
        .saturating_mul(capacity),
    );
  let internal = leaf.saturating_add(link.saturating_mul(capacity.saturating_add(1)));
  let rounded = |bytes: usize| to_u64(bytes.checked_next_power_of_two().unwrap_or(bytes));
  rounded(leaf)
    .saturating_add(rounded(internal))
    .div_ceil(to_u64(BTREE_B.saturating_sub(1)).max(1))
}

/// Derived: ring capacity allocated by a `VecDeque<u64>` holding `word_count` bitmap words,
/// rounding up to a power of two so geometric growth never outpaces [`bits_bytes`].
fn bits_capacity(word_count: usize) -> usize {
  word_count.checked_next_power_of_two().unwrap_or(word_count)
}

/// Derived: heap bytes reserved by a `VecDeque<u64>` holding `word_count` bitmap words, matching
/// [`bits_capacity`] so every byte allocated is charged before allocation.
fn bits_bytes(word_count: usize) -> u64 {
  WORD_BYTES.saturating_mul(to_u64(bits_capacity(word_count)))
}

/// Aligns `position` down to the start of its [`WORD_BITS`]-wide bitmap word.
fn align_word(position: u64) -> u64 {
  position.saturating_sub(position.checked_rem(WORD_BITS).unwrap_or(0))
}

/// Whether every committed object in `served.repository` is guaranteed reachable from at least one
/// ref in `served.refs` (zero unreachable objects and zero hidden live refs).
pub(super) fn all_objects_visible(served: &Served<'_>) -> bool {
  !served.refs.is_empty()
    && served.repository.whole_repo_reachable()
    && served.repository.all_live_refs_visible(served.refs)
}

/// Verification policy for [`WantVisibility`]: `fetch` refuses on the earliest non-visible or
/// missing want; `object-info` classifies every requested oid without refusing invisible oids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
  /// Protocol v2 or v0/v1 `fetch`: every want must exist and be reachable from a visible ref.
  RequireAll,
  /// Protocol v2 `object-info`: classify the visible subset and leave invisible positions in
  /// `unresolved` rather than refusing `NotOurs`.
  Classify,
}

/// Outcome of initializing object visibility verification.
pub(super) enum BegunVisibility {
  /// Every requested object is already proven visible (or classified with zero non-tip checks).
  Done,
  /// Non-tip objects require stepped reachability verification against visible refs.
  Checking(Box<WantVisibility>),
}

/// Result of stepping [`WantVisibility`] within one shard quantum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisibilityStep {
  /// More units remain; yield and call [`WantVisibility::step`] again.
  More,
  /// A read stopped on a let-go pack window; bring the window back and resume in place.
  Paused,
  /// Verification finished (`RequireAll`: every want visible; `Classify`: `unresolved` holds the
  /// exact set of invisible existing positions).
  Done,
}

/// Compact visited-node set charged to the request's [`Admission`] before allocation via [`Hold`]s
/// so every byte is returned once verification completes: starts sparse (`BTreeSet<u64>`, charged
/// with full B-tree node overhead) and switches to a `VecDeque<u64>` dense bitset whenever dense
/// storage costs strictly fewer bytes, giving amortized O(1) growth at both ends (ascending and
/// descending arrival orders alike).
#[derive(Debug, Default)]
struct Visited {
  form: VisitedForm,
  charged: u64,
}

/// Backing storage for [`Visited`].
#[derive(Debug)]
enum VisitedForm {
  Sparse(BTreeSet<u64>),
  Bits { start: u64, words: VecDeque<u64> },
}

impl Default for VisitedForm {
  fn default() -> Self {
    Self::Sparse(BTreeSet::new())
  }
}

/// Planned dense-bitset growth computed before charging [`Admission`] and mutating storage.
struct BitPlan {
  new_start: u64,
  prepend: usize,
  new_len: usize,
  index: usize,
}

impl Visited {
  /// Whether `node` has already been visited.
  fn contains(&self, node: u64) -> bool {
    match &self.form {
      VisitedForm::Sparse(set) => set.contains(&node),
      VisitedForm::Bits { start, words } => bit_is_set(*start, words, node),
    }
  }

  /// Inserts `node`, charging any net byte growth to `admission` before allocating and coalescing
  /// it into `traversal_hold`.
  fn insert(
    &mut self,
    node: u64,
    admission: &mut Admission,
    traversal_hold: &mut Option<Hold>,
  ) -> Result<(), Refusal> {
    match &mut self.form {
      VisitedForm::Sparse(set) => {
        if set.contains(&node) {
          return Ok(());
        }
        let needed =
          btree_entry_bytes::<u64, ()>().saturating_mul(to_u64(set.len().saturating_add(1)));
        charge_visited_growth(&mut self.charged, needed, admission, traversal_hold)?;
        set.insert(node);
        self.maybe_switch_to_bits();
        Ok(())
      }
      VisitedForm::Bits { start, words } => {
        if bit_is_set(*start, words, node) {
          return Ok(());
        }
        let plan = plan_bit_growth(*start, words.len(), node, admission)?;
        let needed = bits_bytes(plan.new_len);
        charge_visited_growth(&mut self.charged, needed, admission, traversal_hold)?;
        apply_bit_plan(start, words, plan, node);
        Ok(())
      }
    }
  }

  /// Switches from sparse `BTreeSet` to a `VecDeque<u64>` dense bitset once at least one bitmap
  /// word of nodes ([`WORD_BITS`]) has been visited and dense storage uses strictly fewer bytes
  /// than the sparse B-tree entries (needing zero extra admission charge).
  fn maybe_switch_to_bits(&mut self) {
    let VisitedForm::Sparse(set) = &self.form else {
      return;
    };
    if to_u64(set.len()) < WORD_BITS {
      return;
    }
    let (Some(&first), Some(&last)) = (set.first(), set.last()) else {
      return;
    };
    let aligned = align_word(first);
    let span_words = last
      .saturating_sub(aligned)
      .saturating_add(1)
      .div_ceil(WORD_BITS);
    let Ok(word_count) = usize::try_from(span_words) else {
      return;
    };
    let sparse_bytes = btree_entry_bytes::<u64, ()>().saturating_mul(to_u64(set.len()));
    if bits_bytes(word_count) >= sparse_bytes {
      return;
    }
    let mut words = VecDeque::with_capacity(bits_capacity(word_count));
    words.resize(word_count, 0);
    for &pos in set {
      set_bit_in_bounds(aligned, &mut words, pos);
    }
    self.form = VisitedForm::Bits {
      start: aligned,
      words,
    };
  }
}

/// Charges `delta` temporary traversal bytes to `admission` and coalesces them into the single
/// `traversal_hold`, eliminating any uncharged auxiliary `Vec<Hold>`.
fn hold_traversal(
  traversal_hold: &mut Option<Hold>,
  delta: u64,
  admission: &mut Admission,
) -> Result<(), Refusal> {
  if delta == 0 {
    return Ok(());
  }
  let extra = admission.hold(delta).map_err(Refusal::PastAdmission)?;
  match traversal_hold.take() {
    None => *traversal_hold = Some(extra),
    Some(prev) => {
      let before = admission.left();
      admission.release(prev);
      admission.release(extra);
      let combined = admission.left().saturating_sub(before);
      if let Ok(merged) = admission.hold(combined) {
        *traversal_hold = Some(merged);
      }
    }
  }
  Ok(())
}

/// Adds `additional` to `current`, refusing with [`Refusal::PastAdmission`] on `usize` overflow.
fn checked_add_len(
  current: usize,
  additional: usize,
  admission: &Admission,
) -> Result<usize, Refusal> {
  current.checked_add(additional).ok_or_else(|| {
    Refusal::PastAdmission(PastAdmission {
      asked: u64::MAX,
      left: admission.left(),
    })
  })
}

/// Pre-charges geometric power-of-two capacity growth on `vec` into `traversal_hold` and reserves
/// that exact capacity before pushing, so `vec.capacity() * size_of::<T>()` never exceeds what
/// `admission` authorized.
fn reserve_vec_charged<T>(
  vec: &mut Vec<T>,
  charged_cap: &mut usize,
  needed_len: usize,
  admission: &mut Admission,
  traversal_hold: &mut Option<Hold>,
) -> Result<(), Refusal> {
  if needed_len <= vec.capacity() {
    return Ok(());
  }
  let target = needed_len.checked_next_power_of_two().unwrap_or(needed_len);
  if target > *charged_cap {
    let delta_items = target.saturating_sub(*charged_cap);
    let delta_bytes = to_u64(size_of::<T>())
      .checked_mul(to_u64(delta_items))
      .ok_or_else(|| {
        Refusal::PastAdmission(PastAdmission {
          asked: u64::MAX,
          left: admission.left(),
        })
      })?;
    hold_traversal(traversal_hold, delta_bytes, admission)?;
    *charged_cap = target;
  }
  vec.reserve_exact(target.saturating_sub(vec.len()));
  Ok(())
}

/// Charges `needed - charged` bytes to `admission` before allocating, coalescing into
/// `traversal_hold`.
fn charge_visited_growth(
  charged: &mut u64,
  needed: u64,
  admission: &mut Admission,
  traversal_hold: &mut Option<Hold>,
) -> Result<(), Refusal> {
  if needed <= *charged {
    return Ok(());
  }
  let delta = needed.saturating_sub(*charged);
  hold_traversal(traversal_hold, delta, admission)?;
  *charged = needed;
  Ok(())
}

/// Computes how a dense `VecDeque<u64>` bitset must grow to hold `position` without mutating it.
fn plan_bit_growth(
  start: u64,
  len: usize,
  position: u64,
  admission: &Admission,
) -> Result<BitPlan, Refusal> {
  let overflow = || {
    Refusal::PastAdmission(PastAdmission {
      asked: u64::MAX,
      left: admission.left(),
    })
  };
  let aligned = align_word(position);
  if len == 0 {
    return Ok(BitPlan {
      new_start: aligned,
      prepend: 0,
      new_len: 1,
      index: 0,
    });
  }
  if aligned < start {
    let prepend_u64 = start
      .saturating_sub(aligned)
      .checked_div(WORD_BITS)
      .unwrap_or(0);
    let prepend = usize::try_from(prepend_u64).map_err(|_| overflow())?;
    let new_len = len.checked_add(prepend).ok_or_else(overflow)?;
    return Ok(BitPlan {
      new_start: aligned,
      prepend,
      new_len,
      index: 0,
    });
  }
  let offset = position.saturating_sub(start);
  let index =
    usize::try_from(offset.checked_div(WORD_BITS).unwrap_or(0)).map_err(|_| overflow())?;
  let needed_len = index.checked_add(1).ok_or_else(overflow)?;
  Ok(BitPlan {
    new_start: start,
    prepend: 0,
    new_len: len.max(needed_len),
    index,
  })
}

/// Applies a pre-charged [`BitPlan`] to `(start, words)` and sets `position`'s bit.
fn apply_bit_plan(start: &mut u64, words: &mut VecDeque<u64>, plan: BitPlan, position: u64) {
  if plan.new_len > words.capacity() {
    let target = bits_capacity(plan.new_len);
    words.reserve_exact(target.saturating_sub(words.len()));
  }
  if plan.prepend > 0 {
    for _ in 0..plan.prepend {
      words.push_front(0);
    }
    *start = plan.new_start;
  } else if words.is_empty() {
    *start = plan.new_start;
    words.push_back(0);
  } else if plan.new_len > words.len() {
    words.resize(plan.new_len, 0);
  }
  let shift = u32::try_from(
    position
      .saturating_sub(*start)
      .checked_rem(WORD_BITS)
      .unwrap_or(0),
  )
  .unwrap_or(0);
  if let Some(word) = words.get_mut(plan.index) {
    *word |= 1u64.wrapping_shl(shift);
  }
}

/// Sets `position`'s bit inside a pre-sized `VecDeque<u64>` starting at `start`.
fn set_bit_in_bounds(start: u64, words: &mut VecDeque<u64>, position: u64) {
  let offset = position.saturating_sub(start);
  let Ok(index) = usize::try_from(offset.checked_div(WORD_BITS).unwrap_or(0)) else {
    return;
  };
  let shift = u32::try_from(offset.checked_rem(WORD_BITS).unwrap_or(0)).unwrap_or(0);
  if let Some(word) = words.get_mut(index) {
    *word |= 1u64.wrapping_shl(shift);
  }
}

/// Returns whether `position`'s bit is set in `words` starting at `start`.
fn bit_is_set(start: u64, words: &VecDeque<u64>, position: u64) -> bool {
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

/// Phase of a [`WantVisibility`] verification.
#[derive(Debug)]
enum Phase {
  /// Checking derived reach sets of visible refs `ref_at..` one `(ref, position)` zero-alloc tree
  /// descent per unit (`after_pos` is the last position checked on `ref_at`), collecting deferred
  /// heads.
  DerivedRefs {
    ref_at: usize,
    after_pos: Option<u64>,
  },
  /// Shared commit-only walk (generation >= `floor`) from deferred visible heads.
  WalkCommits { floor: u64 },
  /// Shared commit/tag/tree walk from deferred visible heads, slicing trees one entry per unit.
  WalkObjects,
}

/// Node queued on [`WantVisibility::stack`], distinguishing root-tree boundaries (commit trees,
/// annotated-tag target trees, and direct-tree visible ref heads) from subtrees and history nodes
/// so `graph.commit_begun` fires uniformly once per root tree and never inside subtree descent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StackItem {
  /// Regular traversal node (commit, parent, tag, blob, or subtree beneath an already-begun root).
  Node(u64),
  /// Root-tree entry point: resets per-root-tree position/read-cache breadth via `commit_begun`
  /// once when first opened.
  RootTree(u64),
}

impl StackItem {
  /// Object position carried by this stack entry.
  fn node(self) -> u64 {
    match self {
      Self::Node(node) | Self::RootTree(node) => node,
    }
  }

  /// Whether opening this tree begins a new root-tree working set (`graph.commit_begun`).
  fn is_root_tree(self) -> bool {
    matches!(self, Self::RootTree(_))
  }
}

/// Active tree whose unresolved entry ids are being resolved one entry per unit.
struct TakingTree {
  entries: Vec<ObjectId>,
  hold: Hold,
}

/// Cooperatively-sliced visibility verifier for non-tip objects when `!all_objects_visible`.
pub(super) struct WantVisibility {
  /// Whether unresolved objects refuse (`RequireAll`) or remain classified invisible (`Classify`).
  mode: Mode,
  /// Remaining objects not yet proven visible: `position -> (first_request_index, id)`.
  unresolved: BTreeMap<u64, (usize, ObjectId)>,
  /// Admission hold for `self.unresolved`, kept until final emission in [`Mode::Classify`].
  unresolved_hold: Option<Hold>,
  /// First nonexistent want encountered in request order (`RequireAll` only; always `None` in
  /// `Classify`).
  first_missing: Option<(usize, ObjectId)>,
  /// Heads of visible refs whose reach sets were still deferred during [`Phase::DerivedRefs`].
  deferred_heads: Vec<u64>,
  /// Charged capacity (in items) of `self.deferred_heads`.
  deferred_charged: usize,
  /// Traversal stack for [`Phase::WalkCommits`] and [`Phase::WalkObjects`].
  stack: Vec<StackItem>,
  /// Charged capacity (in items) of `self.stack`.
  stack_charged: usize,
  /// Visited nodes during the deferred graph walk.
  seen: Visited,
  /// Open tree whose entries are being taken one unit at a time during [`Phase::WalkObjects`].
  taking: Option<TakingTree>,
  /// Tree whose `commit_begun` / `opening_tree` breadth was already charged before pausing on a
  /// let-go pack window, so `resume_away` retries do not double-charge `trees_met` or inflate
  /// the read cache.
  paused_tree: Option<u64>,
  /// Current verification phase.
  phase: Phase,
  /// Single coalesced admission hold covering temporary traversal state (`seen`, `stack`, and
  /// `deferred_heads`), released by [`WantVisibility::release_traversal`].
  traversal_hold: Option<Hold>,
}

impl WantVisibility {
  /// Initializes want visibility verification for a `fetch` (`wants`).
  ///
  /// Fast-exits immediately with [`BegunVisibility::Done`] when `wants` is empty, when
  /// [`all_objects_visible`] holds and every want exists, or when every want is a visible ref tip.
  pub(super) fn begin(
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    wants: &[ObjectId],
    admission: &mut Admission,
  ) -> Result<BegunVisibility, Refusal> {
    let Some(&first_want) = wants.first() else {
      return Ok(BegunVisibility::Done);
    };
    if served.refs.is_empty() {
      return Err(not_ours(first_want));
    }
    if all_objects_visible(served) {
      return check_all_exist(graph, wants);
    }
    begin_filtered(
      graph,
      served,
      wants.iter().copied(),
      Mode::RequireAll,
      admission,
    )
  }

  /// Initializes object visibility classification for `object-info` (`oids`) when
  /// `!all_objects_visible` and `!served.refs.is_empty()`.
  ///
  /// Fast-exits immediately with [`BegunVisibility::Done`] when every existing requested oid is
  /// already a visible ref tip (or none exist in the repository).
  pub(super) fn begin_classify(
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    oids: impl Iterator<Item = ObjectId>,
    admission: &mut Admission,
  ) -> Result<BegunVisibility, Refusal> {
    begin_filtered(graph, served, oids, Mode::Classify, admission)
  }

  /// Resolves `fetch` want visibility synchronously to completion (used by single-shot
  /// `upload::serve`).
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
    let outcome = vis.finish_all(graph, served, admission);
    vis.release(admission);
    outcome
  }

  /// Runs an already-initialized [`WantVisibility`] synchronously to completion (single-shot
  /// `upload::serve` for both `fetch` and `object-info`).
  pub(super) fn finish_all(
    &mut self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    loop {
      match self.step(graph, served, admission, &mut || false) {
        Ok(VisibilityStep::Done) => {
          return match graph.fault() {
            Some(fault) => Err(Refusal::Store(fault)),
            None => Ok(()),
          };
        }
        Ok(VisibilityStep::More) => {
          if let Some(fault) = graph.fault() {
            return Err(Refusal::Store(fault));
          }
        }
        Ok(VisibilityStep::Paused) => {
          let refusal = graph.fault().map_or_else(
            || Refusal::WindowAway(served.repository.peek_waiting()),
            Refusal::Store,
          );
          return Err(refusal);
        }
        Err(refusal) => return Err(refusal),
      }
    }
  }

  /// Whether `position` remained unresolved (invisible) after verification finished.
  pub(super) fn is_unresolved(&self, position: u64) -> bool {
    self.unresolved.contains_key(&position)
  }

  /// Releases traversal state and holds (`seen`, `stack`, `deferred_heads`, `taking`), plus
  /// `unresolved_hold` if no unresolved positions remain, so final answer encoding gets that
  /// admission room back immediately.
  pub(super) fn release_traversal(&mut self, admission: &mut Admission) {
    if let Some(taking) = self.taking.take() {
      admission.release(taking.hold);
    }
    if let Some(hold) = self.traversal_hold.take() {
      admission.release(hold);
    }
    self.seen = Visited::default();
    self.stack.clear();
    self.stack.shrink_to_fit();
    self.stack_charged = 0;
    self.deferred_heads.clear();
    self.deferred_heads.shrink_to_fit();
    self.deferred_charged = 0;
    self.paused_tree = None;
    if self.unresolved.is_empty()
      && let Some(hold) = self.unresolved_hold.take()
    {
      admission.release(hold);
    }
  }

  /// Releases every temporary admission hold owned by this verifier back into `admission`.
  pub(super) fn release(mut self, admission: &mut Admission) {
    self.release_traversal(admission);
    if let Some(hold) = self.unresolved_hold.take() {
      admission.release(hold);
    }
  }

  /// Advances verification by one or more bounded units until `spent()` reports the shard quantum
  /// exhausted, a let-go pack window is encountered ([`VisibilityStep::Paused`]), verification
  /// completes ([`VisibilityStep::Done`]), or a refusal is decided.
  pub(super) fn step(
    &mut self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    admission: &mut Admission,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<VisibilityStep, Refusal> {
    loop {
      let progressed = match self.phase {
        Phase::DerivedRefs { ref_at, after_pos } => {
          self.step_derived_ref(graph, served, (ref_at, after_pos), admission)?
        }
        Phase::WalkCommits { floor } => self.step_commit(graph, floor, admission)?,
        Phase::WalkObjects => self.step_object(graph, admission)?,
      };
      if progressed != VisibilityStep::More || spent() {
        return Ok(progressed);
      }
    }
  }

  /// Checks one `(ref_at, pos)` pair against that visible ref's persistent reached tree with zero
  /// heap allocations, skipping deferred refs in O(1) and transitioning to the deferred walk once
  /// all visible refs have been inspected.
  fn step_derived_ref(
    &mut self,
    graph: &StoreGraph<'_>,
    served: &Served<'_>,
    (ref_at, after_pos): (usize, Option<u64>),
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let Some(named) = served.refs.get(ref_at) else {
      return self.begin_deferred_walk(graph, admission);
    };
    let Some(head) = graph.head(named.green) else {
      self.advance_derived_ref(ref_at);
      return Ok(VisibilityStep::More);
    };
    let Some(newest) = served.repository.versions(named.green).checked_sub(1) else {
      self.advance_derived_ref(ref_at);
      return Ok(VisibilityStep::More);
    };
    let Some(pos) = self.next_unresolved_after(after_pos) else {
      self.advance_derived_ref(ref_at);
      return Ok(VisibilityStep::More);
    };
    match served
      .repository
      .reached_has(served.store, named.green, newest, pos)
    {
      Ok(Some(true)) => {
        self.unresolved.remove(&pos);
        if self.unresolved.is_empty() {
          return self.finish_when_unresolved_empty();
        }
        self.advance_derived_cursor(ref_at, pos);
      }
      Ok(Some(false)) => self.advance_derived_cursor(ref_at, pos),
      Ok(None) => {
        let needed = checked_add_len(self.deferred_heads.len(), 1, admission)?;
        reserve_vec_charged(
          &mut self.deferred_heads,
          &mut self.deferred_charged,
          needed,
          admission,
          &mut self.traversal_hold,
        )?;
        self.deferred_heads.push(head);
        self.advance_derived_ref(ref_at);
      }
      Err(refused) => return Err(Refusal::Store(GraphFault::Store(refused))),
    }
    Ok(VisibilityStep::More)
  }

  /// Returns the lowest key in `self.unresolved` strictly greater than `after_pos` (or the lowest
  /// key when `after_pos` is `None`).
  fn next_unresolved_after(&self, after_pos: Option<u64>) -> Option<u64> {
    match after_pos {
      None => self.unresolved.keys().next().copied(),
      Some(prev) => self
        .unresolved
        .range((Bound::Excluded(prev), Bound::Unbounded))
        .next()
        .map(|(&pos, _)| pos),
    }
  }

  /// Advances [`Phase::DerivedRefs`] to the next visible ref.
  fn advance_derived_ref(&mut self, ref_at: usize) {
    self.phase = Phase::DerivedRefs {
      ref_at: ref_at.saturating_add(1),
      after_pos: None,
    };
  }

  /// Advances [`Phase::DerivedRefs`] past `checked_pos` on `ref_at`, or directly to `ref_at + 1`
  /// if no higher unresolved key remains.
  fn advance_derived_cursor(&mut self, ref_at: usize, checked_pos: u64) {
    if self
      .unresolved
      .keys()
      .next_back()
      .is_none_or(|&last| checked_pos >= last)
    {
      self.advance_derived_ref(ref_at);
    } else {
      self.phase = Phase::DerivedRefs {
        ref_at,
        after_pos: Some(checked_pos),
      };
    }
  }

  /// Transitions from derived-ref inspection into completion/refusal (no deferred heads) or one
  /// shared commit-only / full-object graph walk over deduplicated deferred heads.
  fn begin_deferred_walk(
    &mut self,
    graph: &StoreGraph<'_>,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    if self.deferred_heads.is_empty() {
      return self.finish_exhausted();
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
    self.paused_tree = None;
    self.push_deferred_heads(graph, &heads, commits_only, admission)?;
    self.phase = if commits_only {
      let floor = self.min_unresolved_generation(graph)?;
      Phase::WalkCommits { floor }
    } else {
      Phase::WalkObjects
    };
    Ok(VisibilityStep::More)
  }

  /// Pushes deduplicated deferred visible ref heads onto `self.stack`, charging capacity growth
  /// first and marking direct `Kind::Tree` heads as [`StackItem::RootTree`] during object walks.
  fn push_deferred_heads(
    &mut self,
    graph: &StoreGraph<'_>,
    heads: &[u64],
    commits_only: bool,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let needed = checked_add_len(self.stack.len(), heads.len(), admission)?;
    reserve_vec_charged(
      &mut self.stack,
      &mut self.stack_charged,
      needed,
      admission,
      &mut self.traversal_hold,
    )?;
    for &head in heads {
      let item = if !commits_only && node_kind(graph, head)? == Kind::Tree {
        StackItem::RootTree(head)
      } else {
        StackItem::Node(head)
      };
      self.stack.push(item);
    }
    Ok(())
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
    let Some(item) = self.stack.pop() else {
      return self.finish_exhausted();
    };
    let node = item.node();
    if self.seen.contains(node) {
      return Ok(VisibilityStep::More);
    }
    match node_kind(graph, node)? {
      Kind::Tag => self.visit_tag_for_commits(graph, item, admission),
      Kind::Commit => self.visit_commit_for_commits(graph, item, floor, admission),
      Kind::Tree | Kind::Blob => {
        self
          .seen
          .insert(node, admission, &mut self.traversal_hold)?;
        Ok(VisibilityStep::More)
      }
    }
  }

  /// Peels one tag node during [`Phase::WalkCommits`], pausing cleanly on a let-go pack window.
  fn visit_tag_for_commits(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let node = item.node();
    let target = graph.target(node);
    if let Some(status) = self.check_read_fault(graph, item)? {
      return Ok(status);
    }
    self
      .seen
      .insert(node, admission, &mut self.traversal_hold)?;
    if let Some(next) = target
      && !self.seen.contains(next)
    {
      self.push_stack(StackItem::Node(next), admission)?;
    }
    Ok(VisibilityStep::More)
  }

  /// Visits one commit during [`Phase::WalkCommits`], pruning parents below `floor`.
  fn visit_commit_for_commits(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
    floor: u64,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let node = item.node();
    let row = graph.commit(node);
    if let Some(status) = self.check_read_fault(graph, item)? {
      return Ok(status);
    }
    self.unresolved.remove(&node);
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    let parents: Vec<u64> = if row.is_some_and(|commit| commit.generation >= floor) {
      let parents: Vec<u64> = graph.parents(node).collect();
      if let Some(status) = self.check_read_fault(graph, item)? {
        return Ok(status);
      }
      parents
    } else {
      Vec::new()
    };
    self
      .seen
      .insert(node, admission, &mut self.traversal_hold)?;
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
    let Some(item) = self.stack.pop() else {
      return self.finish_exhausted();
    };
    let node = item.node();
    self.unresolved.remove(&node);
    if self.unresolved.is_empty() {
      return self.finish_when_unresolved_empty();
    }
    if self.seen.contains(node) {
      return Ok(VisibilityStep::More);
    }
    match node_kind(graph, node)? {
      Kind::Commit => self.visit_commit_for_objects(graph, item, admission),
      Kind::Tree => self.open_tree_for_objects(graph, item, admission),
      Kind::Tag => self.visit_tag_for_objects(graph, item, admission),
      Kind::Blob => {
        self
          .seen
          .insert(node, admission, &mut self.traversal_hold)?;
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
        && let Err(err) = self.queue_tree_child(graph, child, admission)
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

  /// Pushes a non-blob tree child onto `self.stack`, turning any `NoRow` fault from `graph.kind`
  /// into `Refusal::Store`.
  fn queue_tree_child(
    &mut self,
    graph: &StoreGraph<'_>,
    child: u64,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if node_kind(graph, child)? != Kind::Blob {
      self.push_stack(StackItem::Node(child), admission)?;
    }
    Ok(())
  }

  /// Visits one commit during [`Phase::WalkObjects`], queuing its parents before its root tree so
  /// each commit's trees finish before descending to its parents and `open_tree_for_objects`
  /// resets per-root-tree position/read-cache breadth once on first open.
  fn visit_commit_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let node = item.node();
    let row = graph.commit(node);
    let parents: Vec<u64> = graph.parents(node).collect();
    if let Some(status) = self.check_read_fault(graph, item)? {
      return Ok(status);
    }
    self
      .seen
      .insert(node, admission, &mut self.traversal_hold)?;
    let tree = if let Some(commit) = row {
      self.unresolved.remove(&commit.tree);
      if self.unresolved.is_empty() {
        return self.finish_when_unresolved_empty();
      }
      (!self.seen.contains(commit.tree)).then_some(commit.tree)
    } else {
      None
    };
    self.push_unseen(&parents, admission)?;
    if let Some(tree) = tree {
      self.push_stack(StackItem::RootTree(tree), admission)?;
    }
    Ok(VisibilityStep::More)
  }

  /// Opens one tree during [`Phase::WalkObjects`] and stores its unresolved entry ids in
  /// `self.taking` so subsequent units resolve them one entry at a time. Deduplicates both
  /// `commit_begun` (for [`StackItem::RootTree`]) and `opening_tree` across pause/resume retries.
  fn open_tree_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let node = item.node();
    if self.paused_tree != Some(node) {
      if item.is_root_tree() {
        graph.commit_begun(admission);
      }
      graph.opening_tree(node, admission);
    }
    let entries = graph.entry_ids(node);
    match self.check_read_fault(graph, item) {
      Ok(Some(status)) => {
        self.paused_tree = Some(node);
        return Ok(status);
      }
      Ok(None) => self.paused_tree = None,
      Err(err) => {
        self.paused_tree = None;
        return Err(err);
      }
    }
    self
      .seen
      .insert(node, admission, &mut self.traversal_hold)?;
    if !entries.is_empty() {
      let bytes = to_u64(size_of::<ObjectId>()).saturating_mul(to_u64(entries.len()));
      let hold = admission.hold(bytes).map_err(Refusal::PastAdmission)?;
      self.taking = Some(TakingTree { entries, hold });
    }
    Ok(VisibilityStep::More)
  }

  /// Visits one tag during [`Phase::WalkObjects`], queuing its non-blob target (marking direct
  /// tree targets as [`StackItem::RootTree`]).
  fn visit_tag_for_objects(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
    admission: &mut Admission,
  ) -> Result<VisibilityStep, Refusal> {
    let node = item.node();
    let target = graph.target(node);
    if let Some(status) = self.check_read_fault(graph, item)? {
      return Ok(status);
    }
    self
      .seen
      .insert(node, admission, &mut self.traversal_hold)?;
    if let Some(next) = target {
      self.unresolved.remove(&next);
      if self.unresolved.is_empty() {
        return self.finish_when_unresolved_empty();
      }
      if !self.seen.contains(next) {
        let kind = node_kind(graph, next)?;
        if kind != Kind::Blob {
          let next_item = if kind == Kind::Tree {
            StackItem::RootTree(next)
          } else {
            StackItem::Node(next)
          };
          self.push_stack(next_item, admission)?;
        }
      }
    }
    Ok(VisibilityStep::More)
  }

  /// Checks whether the most recent read on `item` paused on a let-go pack window (re-queuing
  /// `item` for in-place resume) or recorded a hard graph fault.
  fn check_read_fault(
    &mut self,
    graph: &StoreGraph<'_>,
    item: StackItem,
  ) -> Result<Option<VisibilityStep>, Refusal> {
    if graph.is_waiting() {
      self.stack.push(item);
      return Ok(Some(VisibilityStep::Paused));
    }
    if let Some(fault) = graph.fault() {
      return Err(Refusal::Store(fault));
    }
    Ok(None)
  }

  /// Pushes `item` onto `self.stack`, charging any capacity growth to `admission` before pushing.
  fn push_stack(&mut self, item: StackItem, admission: &mut Admission) -> Result<(), Refusal> {
    let needed = checked_add_len(self.stack.len(), 1, admission)?;
    reserve_vec_charged(
      &mut self.stack,
      &mut self.stack_charged,
      needed,
      admission,
      &mut self.traversal_hold,
    )?;
    self.stack.push(item);
    Ok(())
  }

  /// Pushes each node in `nodes` not already in `self.seen` onto `self.stack`, charging capacity
  /// growth before pushing.
  fn push_unseen(&mut self, nodes: &[u64], admission: &mut Admission) -> Result<(), Refusal> {
    let add = nodes
      .iter()
      .filter(|&&node| !self.seen.contains(node))
      .count();
    if add == 0 {
      return Ok(());
    }
    let needed = checked_add_len(self.stack.len(), add, admission)?;
    reserve_vec_charged(
      &mut self.stack,
      &mut self.stack_charged,
      needed,
      admission,
      &mut self.traversal_hold,
    )?;
    for &node in nodes {
      if !self.seen.contains(node) {
        self.stack.push(StackItem::Node(node));
      }
    }
    Ok(())
  }

  /// Completes verification once `self.unresolved` is empty: returns [`VisibilityStep::Done`]
  /// unless an earlier missing want (`self.first_missing` in `RequireAll`) must be refused.
  fn finish_when_unresolved_empty(&self) -> Result<VisibilityStep, Refusal> {
    match self.first_missing {
      Some((_, id)) => Err(not_ours(id)),
      None => Ok(VisibilityStep::Done),
    }
  }

  /// Concludes verification once no visible refs or deferred heads remain to search: succeeds in
  /// [`Mode::Classify`] (leaving invisible positions in `self.unresolved`), or refuses the
  /// earliest non-visible or missing want in [`Mode::RequireAll`].
  fn finish_exhausted(&self) -> Result<VisibilityStep, Refusal> {
    if self.mode == Mode::Classify {
      return Ok(VisibilityStep::Done);
    }
    match self
      .unresolved
      .values()
      .copied()
      .chain(self.first_missing)
      .min_by_key(|(index, _)| *index)
    {
      Some((_, id)) => Err(not_ours(id)),
      None => Ok(VisibilityStep::Done),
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
  Ok(BegunVisibility::Done)
}

/// Initializes a [`WantVisibility`] when `!all_objects_visible`: accepts visible ref tips in
/// O(W log R), propagates any store fault from `graph.node`, and collects non-tip existing
/// positions charged with B-tree entry overhead.
fn begin_filtered(
  graph: &StoreGraph<'_>,
  served: &Served<'_>,
  oids: impl Iterator<Item = ObjectId>,
  mode: Mode,
  admission: &mut Admission,
) -> Result<BegunVisibility, Refusal> {
  let tips = sorted_visible_tips(graph, served);
  let mut unresolved: BTreeMap<u64, (usize, ObjectId)> = BTreeMap::new();
  let mut first_missing: Option<(usize, ObjectId)> = None;
  let before = admission.left();
  for (index, id) in oids.enumerate() {
    let Some(node) = graph.node(&id) else {
      if let Some(fault) = graph.fault() {
        release_since(admission, before);
        return Err(Refusal::Store(fault));
      }
      if mode == Mode::RequireAll {
        first_missing = Some((index, id));
        break;
      }
      continue;
    };
    if tips.binary_search(&node).is_ok() {
      continue;
    }
    if let Err(refusal) = insert_unresolved(&mut unresolved, (node, index, id), admission) {
      release_since(admission, before);
      return Err(refusal);
    }
  }
  let initial_hold = admission.held_since(before);
  if unresolved.is_empty() {
    admission.release(initial_hold);
    return match first_missing {
      Some((_, id)) => Err(not_ours(id)),
      None => Ok(BegunVisibility::Done),
    };
  }
  Ok(BegunVisibility::Checking(Box::new(WantVisibility {
    mode,
    unresolved,
    unresolved_hold: Some(initial_hold),
    first_missing,
    deferred_heads: Vec::new(),
    deferred_charged: 0,
    stack: Vec::new(),
    stack_charged: 0,
    seen: Visited::default(),
    taking: None,
    paused_tree: None,
    phase: Phase::DerivedRefs {
      ref_at: 0,
      after_pos: None,
    },
    traversal_hold: None,
  })))
}

/// Inserts a non-tip existing position into `unresolved`, charging B-tree entry overhead first.
fn insert_unresolved(
  unresolved: &mut BTreeMap<u64, (usize, ObjectId)>,
  (node, index, id): (u64, usize, ObjectId),
  admission: &mut Admission,
) -> Result<(), Refusal> {
  if let std::collections::btree_map::Entry::Vacant(slot) = unresolved.entry(node) {
    let entry_bytes = btree_entry_bytes::<u64, (usize, ObjectId)>();
    admission
      .charge(entry_bytes)
      .map_err(Refusal::PastAdmission)?;
    slot.insert((index, id));
  }
  Ok(())
}

/// Releases every byte charged to `admission` since `before`.
fn release_since(admission: &mut Admission, before: u64) {
  let held = admission.held_since(before);
  admission.release(held);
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

/// Returns `node`'s kind, turning any recorded graph fault (`NoRow`) into `Refusal::Store`.
fn node_kind(graph: &StoreGraph<'_>, node: u64) -> Result<Kind, Refusal> {
  let kind = graph.kind(node);
  match graph.fault() {
    Some(fault) => Err(Refusal::Store(fault)),
    None => Ok(kind),
  }
}

/// Constructs a `Refusal::Negotiation(NotOurs { id })`.
fn not_ours(id: ObjectId) -> Refusal {
  Refusal::Negotiation(negotiation::Refusal::NotOurs { id })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Observed structural invariants from inserting a sequence of positions into [`Visited`].
  struct VisitedRun {
    charged: u64,
    words_len: usize,
    words_cap: usize,
    reallocs: usize,
    wrapped_ring: bool,
  }

  /// Asserts that when `visited` is backed by a dense bitset, its `VecDeque` capacity never
  /// exceeds `visited.charged` bytes and `admission` reflects the exact charge.
  fn assert_bits_capacity_within_charge(visited: &Visited, admission: &Admission) {
    assert_eq!(admission.left(), u64::MAX.saturating_sub(visited.charged));
    if let VisitedForm::Bits { words, .. } = &visited.form {
      let actual_bytes = to_u64(words.capacity()).saturating_mul(WORD_BYTES);
      assert!(
        actual_bytes <= visited.charged,
        "VecDeque capacity {} words ({actual_bytes} B) exceeded charged {} B (len={})",
        words.capacity(),
        visited.charged,
        words.len(),
      );
    }
  }

  /// Inserts every position yielded by `positions` into a fresh [`Visited`], checking
  /// capacity-within-charge on every step, dense-bitset promotion, membership at `probes`, full
  /// coalesced hold release, and returning deterministic work/capacity statistics.
  fn run_visited_order(
    positions: impl Iterator<Item = u64>,
    probes: &[u64],
    absent: u64,
  ) -> VisitedRun {
    let mut admission = Admission::new(u64::MAX);
    let mut hold = None;
    let mut visited = Visited::default();
    let mut last_cap = 0usize;
    let mut reallocs = 0usize;
    for pos in positions {
      visited.insert(pos, &mut admission, &mut hold).unwrap();
      assert_bits_capacity_within_charge(&visited, &admission);
      if let VisitedForm::Bits { words, .. } = &visited.form
        && words.capacity() != last_cap
      {
        last_cap = words.capacity();
        reallocs += 1;
      }
    }
    let (words_len, words_cap, wrapped_ring) = match &visited.form {
      VisitedForm::Bits { words, .. } => {
        let (front, back) = words.as_slices();
        (
          words.len(),
          words.capacity(),
          !front.is_empty() && !back.is_empty(),
        )
      }
      VisitedForm::Sparse(_) => panic!("non-vacuity: dense span must switch to Bits"),
    };
    for &probe in probes {
      assert!(visited.contains(probe));
    }
    assert!(!visited.contains(absent));
    let charged = visited.charged;
    let merged = hold.expect("non-vacuity: coalesced hold present");
    assert_eq!(merged.bytes(), charged);
    admission.release(merged);
    assert_eq!(admission.left(), u64::MAX);
    VisitedRun {
      charged,
      words_len,
      words_cap,
      reallocs,
      wrapped_ring,
    }
  }

  /// Verifies sparse B-tree entry accounting and charge-before-allocate refusal under tight
  /// admission.
  fn assert_tight_admission_refuses_before_allocating() {
    let entry_bytes = btree_entry_bytes::<u64, ()>();
    assert!(
      entry_bytes > WORD_BYTES,
      "sparse BTreeSet entry charge ({entry_bytes} B) must exceed bare word size"
    );
    let mut tight = Admission::new(entry_bytes.saturating_sub(1));
    let mut tight_hold = None;
    let mut small = Visited::default();
    assert!(matches!(
      small.insert(42, &mut tight, &mut tight_hold),
      Err(Refusal::PastAdmission(_))
    ));
    assert!(!small.contains(42), "must not mutate set on PastAdmission");
    assert!(tight_hold.is_none());
  }

  /// Verifies that small widely-separated sets stay sparse instead of allocating a span bitmap.
  fn assert_widely_separated_positions_stay_sparse() {
    let entry_bytes = btree_entry_bytes::<u64, ()>();
    let mut sparse_adm = Admission::new(u64::MAX);
    let mut sparse_hold = None;
    let mut sparse = Visited::default();
    sparse
      .insert(10_000_000, &mut sparse_adm, &mut sparse_hold)
      .unwrap();
    sparse.insert(0, &mut sparse_adm, &mut sparse_hold).unwrap();
    assert!(matches!(sparse.form, VisitedForm::Sparse(_)));
    assert_eq!(sparse.charged, entry_bytes.saturating_mul(2));
    let merged = sparse_hold.expect("coalesced sparse hold");
    assert_eq!(merged.bytes(), sparse.charged);
    sparse_adm.release(merged);
    assert_eq!(sparse_adm.left(), u64::MAX);
  }

  /// Triggers a sparse-to-dense promotion at exact non-power-of-two `word_count`, then exercises
  /// single-word prepends/appends and multi-word jumps while asserting `capacity * WORD_BYTES <=
  /// charged` on every step.
  fn assert_non_power_of_two_switch_never_undercharges(word_count: usize, seed_count: usize) {
    let base_word = 2_000u64;
    let first = base_word * WORD_BITS;
    let last = (base_word + to_u64(word_count) - 1) * WORD_BITS;
    let mut admission = Admission::new(u64::MAX);
    let mut hold = None;
    let mut visited = Visited::default();
    visited.insert(first, &mut admission, &mut hold).unwrap();
    visited.insert(last, &mut admission, &mut hold).unwrap();
    for offset in 1..to_u64(seed_count).saturating_sub(1) {
      visited
        .insert(first + offset, &mut admission, &mut hold)
        .unwrap();
      assert_bits_capacity_within_charge(&visited, &admission);
    }
    assert!(
      matches!(visited.form, VisitedForm::Bits { .. }),
      "non-vacuity: word_count={word_count} must switch to Bits"
    );
    let growth_probes = [
      first - WORD_BITS,
      last + WORD_BITS,
      first - 300 * WORD_BITS,
      first - 301 * WORD_BITS,
      last + 300 * WORD_BITS,
      last + 301 * WORD_BITS,
    ];
    for pos in growth_probes {
      visited.insert(pos, &mut admission, &mut hold).unwrap();
      assert_bits_capacity_within_charge(&visited, &admission);
      assert!(visited.contains(pos));
    }
    assert!(visited.contains(first));
    assert!(visited.contains(last));
    if let Some(merged) = hold.take() {
      admission.release(merged);
    }
    assert_eq!(admission.left(), u64::MAX);
  }

  /// A-958 (`Visited` dense bitset ascending/descending parity, geometric O(log N) reallocation,
  /// ring-buffer prepend non-vacuity, B-tree charge, and charge-before-allocate): do insert
  /// descending and ascending position ranges into [`Visited`] and test a tight [`Admission`].
  /// Expect: identical membership, identical charged bytes/len/cap, O(log N) geometric
  /// reallocations (`<= 16`), wrapped `VecDeque` ring buffer on descending prepends, capacity
  /// always within charged bytes, sparse B-tree overhead charged, and tight admission refusing
  /// before allocating.
  #[test]
  fn visited_handles_descending_positions_linearly_and_charges_before_allocating() {
    assert_tight_admission_refuses_before_allocating();
    assert_widely_separated_positions_stay_sparse();
    let count = 200_000u64;
    let probes = [0, 1, 63, 64, count / 2, count - 1];
    let asc = run_visited_order(0..count, &probes, count);
    let desc = run_visited_order((0..count).rev(), &probes, count);
    assert_eq!(
      asc.charged, desc.charged,
      "ascending and descending identical spans must charge identical bytes"
    );
    assert_eq!(asc.words_len, desc.words_len);
    assert_eq!(asc.words_cap, desc.words_cap);
    assert!(
      asc.reallocs <= 16 && desc.reallocs <= 16,
      "geometric bitset growth must reallocate O(log N) times (asc={}, desc={})",
      asc.reallocs,
      desc.reallocs,
    );
    assert!(
      desc.wrapped_ring,
      "non-vacuity: descending inserts must wrap VecDeque ring head in O(1) without shifting"
    );
  }

  /// A-958 (`Visited` non-power-of-two promotion and multi-word jump capacity accounting): do
  /// promote `Visited` from sparse to dense at non-power-of-two word counts (`65`, `127`, `255`,
  /// `1025`) and grow both ends by single words and multi-word jumps. Expect: actual
  /// `VecDeque::capacity() * WORD_BYTES` never exceeds `visited.charged` at any step.
  #[test]
  fn visited_dense_bitset_never_undercharges_admission_on_non_power_of_two_and_jumps() {
    for (word_count, seed_count) in [(65usize, 64usize), (127, 64), (255, 64), (1025, 300)] {
      assert_non_power_of_two_switch_never_undercharges(word_count, seed_count);
    }
  }

  /// A-958 (`reserve_vec_charged` pre-charge & single coalesced [`Hold`]): do push `1..=2050`
  /// [`StackItem`]s through `reserve_vec_charged` and also test refusal one byte short of the next
  /// capacity tier. Expect: `stack.capacity() * size_of::<StackItem>()` never exceeds the single
  /// coalesced hold, refusal leaves capacity and admission unchanged before allocating, and
  /// releasing the single hold restores `Admission` completely.
  #[test]
  fn traversal_stack_precharges_exact_capacity_into_single_coalesced_hold() {
    let item_bytes = to_u64(size_of::<StackItem>());
    let mut tight = Admission::new(item_bytes.saturating_sub(1));
    let mut tight_hold = None;
    let mut tight_stack: Vec<StackItem> = Vec::new();
    let mut tight_cap = 0usize;
    assert!(matches!(
      reserve_vec_charged(
        &mut tight_stack,
        &mut tight_cap,
        1,
        &mut tight,
        &mut tight_hold
      ),
      Err(Refusal::PastAdmission(_))
    ));
    assert_eq!((tight_stack.capacity(), tight_cap), (0, 0));
    assert!(tight_hold.is_none());

    let mut admission = Admission::new(u64::MAX);
    let mut hold = None;
    let mut stack: Vec<StackItem> = Vec::new();
    let mut charged_cap = 0usize;
    for idx in 1..=2_050usize {
      reserve_vec_charged(&mut stack, &mut charged_cap, idx, &mut admission, &mut hold).unwrap();
      stack.push(StackItem::RootTree(to_u64(idx)));
      let actual_bytes = to_u64(stack.capacity()).saturating_mul(item_bytes);
      let held_bytes = hold.as_ref().map_or(0, Hold::bytes);
      assert!(
        actual_bytes <= held_bytes,
        "stack cap {} ({actual_bytes} B) exceeded coalesced hold {held_bytes} B at len={idx}",
        stack.capacity()
      );
      assert_eq!(admission.left(), u64::MAX.saturating_sub(held_bytes));
    }
    admission.release(hold.expect("single coalesced hold"));
    assert_eq!(admission.left(), u64::MAX);
  }
}
