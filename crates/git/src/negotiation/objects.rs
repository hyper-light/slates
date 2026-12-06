//! The objects a pack carries one by one (A-615 part 2; git's `list-objects.c` `traverse_commit_list_filtered` and
//! `mark_edges_uninteresting`, `list-objects-filter.c`, and `builtin/pack-objects.c` `add_tag_chain`, without bitmaps;
//! git v2.50.1).
//!
//! 1. **Commits.** The walk paints the wants answered by no run (and the parents of commits a cut made whole) as wanted,
//!    and the common haves, peeled to commits (and the commits a cut made whole, and the wants a run answers, whose
//!    histories the runs carry) as had. The commits to send are those wanted and not had.
//! 2. **Left out.** The trees of the edge commits, each had parent of a commit sent, and the trees and blobs a have
//!    names that is no commit: nothing in them is sent. For a thin pack in a shallow exchange (the client is shallow,
//!    or the cut is new), git's server runs `pack-objects --objects-edge-aggressive`, which leaves out the tree of
//!    every had commit on its command line (`mark_edges_uninteresting`): each have `do_got_oid` lists (`have_obj`: a
//!    commit only when no have before it named it or named it as a parent) and each commit a cut made whole
//!    (`send_unshallow`'s `extra_edge_obj`); so does this. Without a thin pack only the edges are left out. (A-640
//!    part 3 found the aggressive rule missing: git's own `--deepen` fetch, served, sent the shallow tip's blobs again;
//!    git's stateless `deepen 2` without `thin-pack` sent them, which held the rule to thin packs alone.)
//! 3. **Trees and blobs.** Each sent commit's root tree is opened at depth 0, its entries at depth 1, and so on; a tree
//!    or blob is sent when nothing left out holds it and the filter admits it at the least depth it is met at. A tree met
//!    again shallower is opened again, as git's `tree:` filter reopens it; under any other filter each tree opens once.
//!    Under a `sparse:oid` filter, served alone (A-640 part 4), the walk is git's `filter_sparse` [C:
//!    `list-objects-filter.c`, `list-objects.c` `process_tree` and `process_blob`]: each tree it reaches is sent, and a
//!    blob when the path it is met at is matched, a path the patterns leave undecided taking the verdict of the tree it
//!    is in, and the root's base being not matched. A tree no blob below which was left out is done and never walked
//!    again; any other is walked again wherever it is met, so a blob left out at one path is sent when another path to
//!    it is matched. What is sent is what some path decides, whatever order the trees are met in.
//! 4. **The wants themselves**, and every tag a want's chain of tags passes through, are sent whatever the filter; a
//!    wanted tree's entries are met at depth 0, as git meets the entries of a tree a client named.
//! 5. **`include-tag`**: each annotated tag under `refs/tags/` whose chain ends at an object the pack carries is sent,
//!    with every tag of its chain, whatever the filter.

use std::collections::{BTreeMap, BTreeSet};

use super::paint::{HAVE, Paint, WANT};
use super::ready::peel;
use super::shallow::Cut;
use super::sparse::Verdict;
use super::{Counters, Filter, Graph, Held, Patterns, Peak, Refusal, Request, Run, charge};
use crate::object_name::{Kind, ObjectId};
use crate::positions::{KeepStep, NextStep, Positions, Sieve, SieveReserve};
use crate::{Admission, Hold, PastAdmission};

/// Format: the byte between a path's segments.
const SLASH: u8 = b'/';

/// The sides of a pack: what the request wants and has, and the cut its shallow lines make, owned by the selection so it
/// outlives every lending of the graph (A-745).
pub(super) struct Sides<N> {
  /// The wants.
  pub(super) wants: Vec<N>,
  /// The wants a run answers.
  pub(super) one_round: Vec<N>,
  /// The common haves.
  pub(super) common: Vec<N>,
  /// The cut.
  pub(super) cut: Cut<N>,
}

/// What the selection reads of the request, owned (A-745): the filter, a `sparse:oid` filter's patterns, `thin-pack`,
/// `include-tag`, and the haves as sent, which a thin pack in a shallow exchange lists.
pub(super) struct Asked {
  /// The filter.
  filter: Option<Filter>,
  /// The patterns of a `sparse:oid` filter, alone (a combination holding one, or one without its patterns, was refused
  /// before the walk).
  sparse: Option<Patterns>,
  /// `thin-pack`.
  thin: bool,
  /// `include-tag`.
  include_tag: bool,
  /// The haves, as sent.
  haves: Vec<ObjectId>,
}

impl Asked {
  /// What `request` asks of the selection, its haves charged as they are copied.
  pub(super) fn of(request: &Request<'_>, admission: &mut Admission) -> Result<Asked, Refusal> {
    admission
      .charge_items::<ObjectId>(request.haves.len())
      .map_err(Refusal::PastAdmission)?;
    let sparse = match request.filter {
      Some(Filter::SparseOid(_)) => request.sparse.cloned(),
      _ => None,
    };
    Ok(Asked {
      filter: request.filter.cloned(),
      sparse,
      thin: request.thin,
      include_tag: request.include_tag,
      haves: request.haves.to_vec(),
    })
  }
}

/// A want paired with the `(green, version)` whose precomputed reachability set answers it.
struct ReachedTarget<N, G> {
  /// The wanted object's node.
  want: N,
  /// The green whose current head is `want`.
  green: G,
  /// The green's current version with a precomputed reachability set.
  version: u64,
}

/// The objects a pack carries one by one, chosen a unit at a time (A-745, §4.17.1 "A fetch's answer" rule 3: every slice a
/// turn at a time, the graph lent for that turn alone): each [`Selecting::step`] does units until its owner's quantum is
/// spent, at least one, a commit taken from the walk's queue or an entry taken from a stack, and keeps its place across
/// steps. The module doc's rules, in order: the commits (the walk), what the client holds (the edges' trees, then the
/// trees and blobs a have names), the sent commits' trees, the wants, and `include-tag`.
pub(super) struct Selecting<N, G> {
  /// What the request asks.
  asked: Asked,
  /// What the request wants and has.
  sides: Sides<N>,
  /// The runs the pack carries whole.
  runs: Vec<Run<G>>,
  /// Where the selection is.
  stage: Stage,
  /// The commit walk.
  paint: Paint<N>,
  /// The commits sent, once the walk is done.
  sent: Held,
  /// What the client holds of trees and blobs.
  held: Held,
  /// The trees being marked held, not yet taken, each optionally paired with an already-held
  /// counterpart tree for structural diffing.
  mark: Vec<(N, Option<N>)>,
  /// That stack's cost: its deepest.
  mark_peak: Peak,
  /// Most recently visited root tree already present in `held` or `chosen.opened`, used as the
  /// structural diff base for subsequent trees so unchanged entries skip index lookups.
  last_root: Option<N>,
  /// Ancestor root trees queued in parent-first order so each commit's tree diffs against its own
  /// first parent's tree rather than an unrelated SHA-1-adjacent commit.
  choose_stack: Vec<(N, Option<N>)>,
  /// That stack's cost: its deepest.
  choose_peak: Peak,
  /// The objects chosen, and the tree walks choosing them.
  chosen: Sets<N>,
  /// What the runs carry, for `include-tag`.
  carried: RunsCarried,
  /// Wants answered directly from precomputed reachability sets ([`Stage::Reached`]).
  reached_targets: Vec<ReachedTarget<N, G>>,
  /// Union of precomputed reachability sets built during [`Stage::Reached`].
  gathered: Positions,
  /// Bytes of `gathered` charged to the admission so far.
  gathered_charged: u64,
  /// `gathered` being filtered a window at a time ([`Stage::FilterReached`]), and what the filter kept of it.
  sieve: Sieve,
  /// Bytes of what `sieve` kept charged permanently to the admission so far.
  kept_charged: u64,
  /// Temporary admission hold covering overlap while `sieve` converts between representations.
  sieve_temp: Option<Hold>,
}

/// Where a selection is (the stages of [`Selecting`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
  /// Checking one want per unit whether every unrun want has a precomputed reachability set.
  CheckReached {
    /// The index of the next want in `sides.wants`.
    at: usize,
  },
  /// Precomputed reachability sets unioned for a fresh clone with no haves or depth cuts.
  Reached {
    /// The next entry in `reached_targets`.
    at: usize,
  },
  /// Filtering the gathered reachability set by a per-object filter, a run of one type's window a unit.
  FilterReached {
    /// The next position in the sieve to examine.
    next: u64,
    /// Exclusive end of the active `Kind::Blob` run under a size-reading filter, reused across
    /// successive blobs in the same run so `kind_run` is not repeated per blob.
    blob_run: Option<u64>,
  },
  /// Finishing bounded post-filter settlement conversion before handing off to [`Stage::WantsReached`].
  SettleReached,
  /// Ensuring wanted tags, trees and blobs themselves are included regardless of the filter.
  WantsReached {
    /// The next entry in `reached_targets`.
    at: usize,
  },
  /// The walk's tips painted, a tip a unit ([`Selecting::tip`]): this one next.
  Tips {
    /// The index of the next tip.
    at: usize,
  },
  /// The commit walk.
  Commits,
  /// The edges' trees marked held: the sent commit at or after this position next.
  Edges {
    /// The next position looked at.
    next: u64,
  },
  /// The trees a thin pack in a shallow exchange leaves out, and the trees and blobs the haves name, marked held.
  Haves,
  /// The sent commits and their trees chosen: the sent commit at or after this position next.
  Choose {
    /// The next position looked at.
    next: u64,
  },
  /// The wants not answered by a run: this one next.
  Wants {
    /// The index of the next want.
    at: usize,
  },
  /// `include-tag`'s runs: the objects version `version` of run `run` brought, joined to those the runs carry, next.
  Carried {
    /// The run, by its index.
    run: usize,
    /// The version.
    version: u64,
  },
  /// `include-tag`'s scan of the tags: the ref at or after this index next.
  Tags {
    /// The ref's index.
    next: usize,
  },
  /// Done: every object chosen.
  Done,
}

/// The objects chosen so far, and the walks of trees not yet done.
struct Sets<N> {
  /// The objects chosen.
  objects: Held,
  /// Each tree opened.
  opened: Opened<N>,
  /// Under a `sparse:oid` filter, each tree no blob below which was left out: never walked again.
  done: Held,
  /// Trees to open, each with the depth its entries are met at and an optional already-visited
  /// counterpart tree whose identical entries can be skipped without index lookups.
  open: Vec<(N, u64, Option<N>)>,
  /// That stack's cost: its deepest.
  open_peak: Peak,
  /// The `sparse:oid` walk's frames, the tree being walked last: none outside one.
  frames: Vec<Frame<N>>,
  /// The `sparse:oid` walk's path: the walked tree's, its segments joined by `/` and a `/` after it once it is not empty
  /// (git's `base`).
  path: Vec<u8>,
  /// The path's cost: its longest.
  path_peak: Peak,
  /// The tree opened and not yet taken: its entries' ids, the next first, and the depth they are met at, each taken in
  /// a unit of its own (main 01a20182's order of 2026-11-25: a unit past the step quantum is the bounded-work rule's bug
  /// signal, and a tree's entries are its user's to number). One tree at a time, its ids held from the admission while
  /// it is taken and given back once its last is (a tree's ids are the walk's for a while, never its answer's).
  taking: Option<Taking>,
}

/// A tree's entries being taken one a unit ([`Sets::taking`]).
struct Taking {
  /// The entries not yet taken, the next last.
  entries: TakingEntries,
  /// The depth they are met at.
  depth: u64,
  /// The admission the entries hold, given back once the last is taken.
  held: Hold,
}

/// Entries queued inside [`Taking`]: plain ids when opening a whole tree (preserving the exact `ObjectId` admission
/// charge), or `(id, counterpart_id)` pairs when opening a structural diff against an already-visited base tree.
enum TakingEntries {
  /// Whole tree entries, reversed so the next is last.
  Plain(Vec<ObjectId>),
  /// Diffed entries paired with optional counterpart subtree ids, reversed so the next is last.
  Diff(Vec<(ObjectId, Option<ObjectId>)>),
}

impl TakingEntries {
  /// Whether no entries remain.
  fn is_empty(&self) -> bool {
    match self {
      TakingEntries::Plain(ids) => ids.is_empty(),
      TakingEntries::Diff(pairs) => pairs.is_empty(),
    }
  }

  /// Reverses the entries so [`Self::pop`] visits them in tree order.
  fn reverse(&mut self) {
    match self {
      TakingEntries::Plain(ids) => ids.reverse(),
      TakingEntries::Diff(pairs) => pairs.reverse(),
    }
  }

  /// Bytes charged to the admission while these entries are held.
  fn charge_bytes(&self) -> u64 {
    match self {
      TakingEntries::Plain(ids) => {
        crate::to_u64(ids.len()).saturating_mul(crate::to_u64(core::mem::size_of::<ObjectId>()))
      }
      TakingEntries::Diff(pairs) => crate::to_u64(pairs.len()).saturating_mul(crate::to_u64(
        core::mem::size_of::<(ObjectId, Option<ObjectId>)>(),
      )),
    }
  }

  /// Takes the next entry and its optional counterpart subtree id.
  fn pop(&mut self) -> Option<(ObjectId, Option<ObjectId>)> {
    match self {
      TakingEntries::Plain(ids) => ids.pop().map(|id| (id, None)),
      TakingEntries::Diff(pairs) => pairs.pop(),
    }
  }
}

/// The trees a walk opened: as runs where each opens once (every filter but `tree:`), with the depth each was last met
/// at where that depth decides what is sent below it (a `tree:` filter, which reopens a tree met again shallower).
enum Opened<N> {
  /// Each opened once.
  Once(Held),
  /// Each with the least depth its entries were met at.
  AtDepth(BTreeMap<N, u64>),
}

/// A tree being walked under a `sparse:oid` filter (git's `struct frame`).
struct Frame<N> {
  /// The tree.
  tree: N,
  /// The path's length before the tree's name.
  base: usize,
  /// Whether a path below it that the patterns leave undecided is matched (`default_match`).
  matched: bool,
  /// Whether a blob below it was left out in this walk (`child_prov_omit`).
  left_out_below: bool,
  /// Its entries not yet met, with their names, the next last.
  entries: Vec<(N, Vec<u8>)>,
  /// The bytes its entries hold, given back as it is left.
  held: Hold,
}

/// What the choosing reads besides its own sets: the filter, the patterns, and what the client holds.
struct View<'v> {
  /// The filter.
  filter: Option<&'v Filter>,
  /// A `sparse:oid` filter's patterns.
  patterns: Option<&'v Patterns>,
  /// What the client holds.
  held: &'v Held,
}

/// Builds a read-only [`View`] from disjoint `asked` and `held` borrows so callers can mutably
/// borrow `chosen` alongside it.
fn view_of<'v>(asked: &'v Asked, held: &'v Held) -> View<'v> {
  View {
    filter: asked.filter.as_ref(),
    patterns: asked.sparse.as_ref(),
    held,
  }
}

impl View<'_> {
  /// Whether the filter admits an object of `kind` and `size` met at `depth`.
  fn admits(&self, kind: Kind, size: u64, depth: u64) -> bool {
    self
      .filter
      .is_none_or(|filter| filter.admits(kind, size, depth))
  }

  /// The size the filter decides `node`, of `kind`, by: a blob's, read from `graph` only where the filter reads sizes
  /// ([`Filter::reads_size`]); none otherwise.
  fn size_of<S: Graph>(&self, graph: &S, node: S::Node, kind: Kind) -> u64 {
    size_for(self.filter, graph, node, kind)
  }
}

/// The size `filter` decides `node`, of `kind`, by ([`View::size_of`]).
fn size_for<S: Graph>(filter: Option<&Filter>, graph: &S, node: S::Node, kind: Kind) -> u64 {
  if kind == Kind::Blob && filter.is_some_and(Filter::reads_size) {
    graph.size(node)
  } else {
    0
  }
}

/// Admission bridge for [`Sieve`]: charges permanent capacity growth and holds temporary
/// conversion overlap before any backing `Vec` allocates or reallocates.
struct FilterReserve<'a> {
  admission: &'a mut Admission,
  kept_charged: &'a mut u64,
  temp: &'a mut Option<Hold>,
}

impl<'a> FilterReserve<'a> {
  /// Constructs a reservation adapter over `admission`, `kept_charged`, and `temp`.
  fn new(
    admission: &'a mut Admission,
    kept_charged: &'a mut u64,
    temp: &'a mut Option<Hold>,
  ) -> FilterReserve<'a> {
    FilterReserve {
      admission,
      kept_charged,
      temp,
    }
  }
}

impl SieveReserve for FilterReserve<'_> {
  type Error = Refusal;

  fn reserve_kept(&mut self, capacity_bytes: u64) -> Result<(), Refusal> {
    if capacity_bytes <= *self.kept_charged {
      return Ok(());
    }
    let delta = capacity_bytes.saturating_sub(*self.kept_charged);
    self
      .admission
      .charge(delta)
      .map_err(Refusal::PastAdmission)?;
    *self.kept_charged = capacity_bytes;
    Ok(())
  }

  fn begin_convert(&mut self, old_bytes: u64, new_bytes: u64) -> Result<(), Refusal> {
    let perm_delta = new_bytes.saturating_sub(*self.kept_charged);
    let after_perm = (*self.kept_charged).saturating_add(perm_delta);
    let temp_overlap = old_bytes
      .saturating_add(new_bytes)
      .saturating_sub(after_perm);
    let total = perm_delta.saturating_add(temp_overlap);
    let left = self.admission.left();
    if left < total {
      return Err(Refusal::PastAdmission(PastAdmission { asked: total, left }));
    }
    let hold = if temp_overlap > 0 {
      Some(
        self
          .admission
          .hold(temp_overlap)
          .map_err(Refusal::PastAdmission)?,
      )
    } else {
      None
    };
    if let Err(past) = self.admission.charge(perm_delta) {
      if let Some(held) = hold {
        self.admission.release(held);
      }
      return Err(Refusal::PastAdmission(past));
    }
    *self.kept_charged = after_perm;
    *self.temp = hold;
    Ok(())
  }

  fn finish_convert(&mut self) {
    if let Some(hold) = self.temp.take() {
      self.admission.release(hold);
    }
  }
}

impl<N: Copy + Ord + Into<u64> + TryFrom<u64>, G: Copy> Selecting<N, G> {
  /// Begins the selection of what `request` asks over `sides`: when there are no common haves, shallow cuts or
  /// depth-dependent filters, checks one want per unit ([`Stage::CheckReached`]) whether every unrun want has a
  /// precomputed reachability set to answer directly without walking commits or trees; otherwise paints the walk's
  /// tips a unit each ([`Stage::Tips`]).
  pub(super) fn begin(asked: Asked, sides: Sides<N>, runs: Vec<Run<G>>) -> Selecting<N, G> {
    let may_use_reached = sides.common.is_empty()
      && sides.cut.wants.is_empty()
      && sides.cut.haves.is_empty()
      && sides.cut.grafts.is_empty()
      && asked.filter.as_ref().is_none_or(Filter::is_per_object)
      && sides
        .wants
        .iter()
        .any(|want| !sides.one_round.contains(want));
    let stage = if may_use_reached {
      Stage::CheckReached { at: 0 }
    } else {
      Stage::Tips { at: 0 }
    };
    let depth_decides = asked
      .filter
      .as_ref()
      .is_some_and(|filter| !filter.is_per_object());
    Selecting {
      asked,
      sides,
      runs,
      stage,
      paint: Paint::new(),
      sent: Held::default(),
      held: Held::default(),
      mark: Vec::new(),
      mark_peak: Peak::default(),
      last_root: None,
      choose_stack: Vec::new(),
      choose_peak: Peak::default(),
      carried: RunsCarried::default(),
      reached_targets: Vec::new(),
      gathered: Positions::new(),
      gathered_charged: 0,
      sieve: Sieve::default(),
      kept_charged: 0,
      sieve_temp: None,
      chosen: Sets {
        objects: Held::default(),
        opened: if depth_decides {
          Opened::AtDepth(BTreeMap::new())
        } else {
          Opened::Once(Held::default())
        },
        done: Held::default(),
        open: Vec::new(),
        open_peak: Peak::default(),
        frames: Vec::new(),
        path: Vec::new(),
        path_peak: Peak::default(),
        taking: None,
      },
    }
  }

  /// Does units of the selection until `spent` says the owner's quantum is spent, at least one: the objects chosen and
  /// (for an unfiltered thin pack) the objects the client already holds, as runs, once the last is done; `None` while
  /// more are left or a read paused on a let-go pack window.
  pub(super) fn step<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    admission: &mut Admission,
    counters: &mut Counters,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<(Positions, Positions)>, Refusal> {
    loop {
      if self.unit(graph, admission, counters)? {
        let objects = core::mem::take(&mut self.chosen.objects).into_positions();
        let held =
          if self.asked.thin && self.asked.filter.is_none() && !self.sides.common.is_empty() {
            core::mem::take(&mut self.held).into_positions()
          } else {
            Positions::new()
          };
        return Ok(Some((objects, held)));
      }
      if graph.is_waiting() {
        return Ok(None);
      }
      super::ask_next(self.unit_kind());
      if spent() {
        return Ok(None);
      }
    }
  }

  /// The kind of the unit [`Selecting::unit`] does next.
  pub(super) fn unit_kind(&self) -> super::UnitKind {
    use super::UnitKind;
    if !self.mark.is_empty() {
      return UnitKind::Mark;
    }
    if self.chosen.walking() {
      return self.chosen.walk_kind();
    }
    if !self.choose_stack.is_empty() {
      return UnitKind::Choose;
    }
    match self.stage {
      Stage::CheckReached { .. } | Stage::Tips { .. } => UnitKind::Tips,
      Stage::Reached { .. } | Stage::FilterReached { .. } | Stage::SettleReached => {
        UnitKind::Choose
      }
      Stage::WantsReached { .. } => UnitKind::Wants,
      Stage::Commits => UnitKind::Commits,
      Stage::Edges { .. } => UnitKind::Edges,
      Stage::Haves => UnitKind::Haves,
      Stage::Choose { .. } => UnitKind::Choose,
      Stage::Wants { .. } => UnitKind::Wants,
      Stage::Carried { .. } => UnitKind::Carried,
      Stage::Tags { .. } => UnitKind::Tags,
      Stage::Done => UnitKind::Done,
    }
  }

  /// One unit: a stack's next entry where a walk is under way, else the stage's next; whether the selection is done.
  fn unit<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<bool, Refusal> {
    super::begin_unit(self.unit_kind());
    if let Some((node, against)) = self.mark.pop() {
      self.mark_one(graph, node, against, admission)?;
      return Ok(false);
    }
    if self.chosen.walking() {
      let view = view_of(&self.asked, &self.held);
      self.chosen.walk_one(graph, &view, admission, counters)?;
      return Ok(false);
    }
    if let Some((tree, against)) = self.choose_stack.pop() {
      let base = against.or(self.last_root);
      self.open_root_tree(graph, tree, base, admission, counters)?;
      if graph.is_waiting() {
        self.choose_stack.push((tree, against));
      }
      return Ok(false);
    }
    self.step_stage(graph, admission, counters)
  }

  /// Advances the active stage by one unit; returns `true` once selection is done.
  fn step_stage<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<bool, Refusal> {
    match self.stage {
      Stage::CheckReached { at } => self.step_check_reached(graph, at, admission)?,
      Stage::Reached { at } => self.step_reached(graph, at, admission, counters)?,
      Stage::FilterReached { next, blob_run } => {
        self.step_filter_reached(graph, next, blob_run, admission, counters)?;
      }
      Stage::SettleReached => self.step_settle_reached(admission)?,
      Stage::WantsReached { at } => self.step_wants_reached(graph, at, admission)?,
      Stage::Tips { at } => self.paint_tip(graph, at, admission)?,
      Stage::Commits => {
        if !self.paint.step(
          graph,
          &self.sides.cut.grafts,
          &|_| false,
          admission,
          counters,
        )? {
          self.sent = self.paint.chosen(admission)?;
          self.stage = Stage::Edges { next: 0 };
        }
      }
      Stage::Edges { next } => match self.sent.next_from(next) {
        Some(position) => {
          self.stage = Stage::Edges {
            next: position.saturating_add(1),
          };
          self.edges_of(graph, position, admission)?;
        }
        None => self.stage = Stage::Haves,
      },
      Stage::Haves => {
        self.haves(graph, admission)?;
        self.stage = Stage::Choose { next: 0 };
      }
      Stage::Choose { next } => match self.sent.next_from(next) {
        Some(position) => self.choose_one(graph, position, admission, counters)?,
        None => self.stage = Stage::Wants { at: 0 },
      },
      Stage::Wants { at } => self.step_want(graph, at, admission, counters)?,
      Stage::Carried { .. } | Stage::Tags { .. } => self.include_tag(graph, admission)?,
      Stage::Done => return Ok(true),
    }
    Ok(false)
  }

  /// One unit of [`Stage::Wants`]: includes the next want not answered by a run, pausing cleanly on a let-go window.
  fn step_want<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    at: usize,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    let want = self
      .sides
      .wants
      .iter()
      .skip(at)
      .enumerate()
      .find(|(_, want)| !self.sides.one_round.contains(want))
      .map(|(past, want)| (past, *want));
    match want {
      Some((past, want)) => {
        let view = view_of(&self.asked, &self.held);
        self.chosen.want(graph, &view, want, admission, counters)?;
        if graph.is_waiting() {
          return Ok(());
        }
        self.stage = Stage::Wants {
          at: at.saturating_add(past).saturating_add(1),
        };
      }
      None => {
        self.stage = if self.asked.include_tag {
          Stage::Carried { run: 0, version: 0 }
        } else {
          Stage::Done
        };
      }
    }
    Ok(())
  }

  /// One unit of [`Stage::CheckReached`]: checks whether the next want not answered by a run has a precomputed
  /// reachability set; falls back cleanly to [`Stage::Tips`] at the first want that does not.
  fn step_check_reached<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    at: usize,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let Some(&want) = self.sides.wants.get(at) else {
      self.stage = if self.reached_targets.is_empty() {
        Stage::Tips { at: 0 }
      } else {
        Stage::Reached { at: 0 }
      };
      return Ok(());
    };
    if self.sides.one_round.contains(&want) {
      self.stage = Stage::CheckReached {
        at: at.saturating_add(1),
      };
      return Ok(());
    }
    let Some((green, version)) = graph.reached_head(want) else {
      self.reached_targets.clear();
      self.stage = Stage::Tips { at: 0 };
      return Ok(());
    };
    charge::<ReachedTarget<N, G>>(admission)?;
    self.reached_targets.push(ReachedTarget {
      want,
      green,
      version,
    });
    self.stage = Stage::CheckReached {
      at: at.saturating_add(1),
    };
    Ok(())
  }

  /// One unit of [`Stage::Reached`]: unions the next want's precomputed reachability set into
  /// `self.gathered`, charging any growth to `admission`.
  fn step_reached<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    at: usize,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    let Some(target) = self.reached_targets.get(at) else {
      if self.asked.filter.is_none() {
        let gathered = core::mem::take(&mut self.gathered);
        self.chosen.objects = Held::from_positions(gathered, admission)?;
        self.stage = if self.asked.include_tag {
          Stage::Carried { run: 0, version: 0 }
        } else {
          Stage::Done
        };
      } else {
        self.sieve = Sieve::of(core::mem::take(&mut self.gathered));
        self.stage = Stage::FilterReached {
          next: 0,
          blob_run: None,
        };
      }
      return Ok(());
    };
    let (green, version) = (target.green, target.version);
    if let Some(reached) = graph.reached_set(green, version) {
      self.gathered = self.gathered.union(&reached);
      let bytes = self.gathered.bytes();
      if bytes > self.gathered_charged {
        admission
          .charge(bytes.saturating_sub(self.gathered_charged))
          .map_err(Refusal::PastAdmission)?;
        self.gathered_charged = bytes;
      }
    }
    counters.reached = counters.reached.saturating_add(1);
    self.stage = Stage::Reached {
      at: at.saturating_add(1),
    };
    Ok(())
  }

  /// One unit of [`Stage::FilterReached`]: advances a bounded gap search, in-flight conversion, or
  /// one type-run window (a container at most, A-639), reserving backing capacity before allocation
  /// and reusing the active blob run end across successive size-checked blobs.
  fn step_filter_reached<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    next: u64,
    blob_run: Option<u64>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if self.sieve.is_converting() {
      let mut reserve = FilterReserve::new(admission, &mut self.kept_charged, &mut self.sieve_temp);
      if let Err(refusal) = self.sieve.keep_step(next, next, &mut reserve) {
        self.drop_sieve(admission);
        return Err(refusal);
      }
      return Ok(());
    }
    match self.sieve.next_step(next) {
      NextStep::End => self.begin_settle_or_finish(admission),
      NextStep::Gap(resume) => {
        let kept_run = blob_run.filter(|&end| resume < end);
        self.stage = Stage::FilterReached {
          next: resume,
          blob_run: kept_run,
        };
        Ok(())
      }
      NextStep::Found(position) => {
        let result = match N::try_from(position) {
          Ok(node) => self.filter_window(graph, node, position, blob_run, admission, counters),
          Err(_) => Ok((position.saturating_add(1), None)),
        };
        match result {
          Ok((end, next_run)) => {
            self.stage = Stage::FilterReached {
              next: end,
              blob_run: next_run,
            };
            Ok(())
          }
          Err(refusal) => {
            self.drop_sieve(admission);
            Err(refusal)
          }
        }
      }
    }
  }

  /// Begins bounded post-filter settlement when the kept form is not yet cheapest, or hands off in
  /// O(1) immediately when it already is.
  fn begin_settle_or_finish(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    if !self.sieve.needs_settle() {
      return self.finish_sieve(admission);
    }
    let mut reserve = FilterReserve::new(admission, &mut self.kept_charged, &mut self.sieve_temp);
    match self.sieve.settle_step(&mut reserve) {
      Ok(_) => {
        self.stage = Stage::SettleReached;
        Ok(())
      }
      Err(Refusal::PastAdmission(_)) if !self.sieve.is_converting() => {
        // Keep the already-charged valid representation rather than failing on a shrinking copy.
        self.finish_sieve(admission)
      }
      Err(refusal) => {
        self.drop_sieve(admission);
        Err(refusal)
      }
    }
  }

  /// One unit of [`Stage::SettleReached`]: advances an active post-filter conversion by at most
  /// one container, then hands off the settled set in O(1) on the next unit.
  fn step_settle_reached(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    if self.sieve.is_converting() {
      let mut reserve = FilterReserve::new(admission, &mut self.kept_charged, &mut self.sieve_temp);
      self.sieve.settle_step(&mut reserve)?;
      return Ok(());
    }
    self.finish_sieve(admission)
  }

  /// Consumes `self.sieve` in O(1) and moves its kept set (and stats) into `self.chosen.objects`.
  fn finish_sieve(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    let (kept, stats) = core::mem::take(&mut self.sieve).finish();
    self.chosen.objects = Held::from_charged(kept, stats, self.kept_charged, admission)?;
    self.stage = Stage::WantsReached { at: 0 };
    Ok(())
  }

  /// Drops temporary sieve buffers on refusal and releases any temporary conversion hold.
  fn drop_sieve(&mut self, admission: &mut Admission) {
    self.sieve = Sieve::default();
    if let Some(hold) = self.sieve_temp.take() {
      admission.release(hold);
    }
  }

  /// Filters the window of the sieve from `node`, at `position`, to the end of its run of one type:
  /// kept or left out whole by the type where the filter decides by type alone; a blob alone where
  /// the filter reads sizes, reusing `blob_run` across blobs in the same run.
  fn filter_window<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    node: N,
    position: u64,
    blob_run: Option<u64>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(u64, Option<u64>), Refusal> {
    let after = position.saturating_add(1);
    let filter = self.asked.filter.as_ref();
    let reads_size = filter.is_some_and(Filter::reads_size);
    let (run_end, kind) = match blob_run {
      Some(end) if reads_size && position < end => (end, Kind::Blob),
      _ => graph.kind_run(node),
    };
    if kind == Kind::Blob && reads_size {
      return self.filter_sized_blob(graph, node, position, run_end, admission);
    }
    let to = run_end.max(after);
    if !filter.is_none_or(|filter| filter.admits(kind, 0, 0)) {
      return Ok((to, None));
    }
    let mut reserve = FilterReserve::new(admission, &mut self.kept_charged, &mut self.sieve_temp);
    match self.sieve.keep_step(position, to, &mut reserve)? {
      KeepStep::More => Ok((position, None)),
      KeepStep::Done(end) => {
        counters.blobless_set_intersections = counters.blobless_set_intersections.saturating_add(1);
        Ok((end, None))
      }
    }
  }

  /// Evaluates a single size-filtered blob inside `[position, run_end)`, retaining `run_end` for
  /// subsequent blobs in the same run.
  fn filter_sized_blob<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    node: N,
    position: u64,
    run_end: u64,
    admission: &mut Admission,
  ) -> Result<(u64, Option<u64>), Refusal> {
    let after = position.saturating_add(1);
    let filter = self.asked.filter.as_ref();
    let kind = Kind::Blob;
    let size = size_for(filter, graph, node, kind);
    let next_run = (after < run_end).then_some(run_end);
    if !filter.is_none_or(|filter| filter.admits(kind, size, 0)) {
      return Ok((after, next_run));
    }
    let mut reserve = FilterReserve::new(admission, &mut self.kept_charged, &mut self.sieve_temp);
    match self.sieve.keep_step(position, after, &mut reserve)? {
      KeepStep::More => Ok((position, Some(run_end))),
      KeepStep::Done(_) => Ok((after, next_run)),
    }
  }

  /// One unit of [`Stage::WantsReached`]: ensures each wanted tag chain, tree or blob is sent
  /// regardless of the per-object filter (rule 4).
  fn step_wants_reached<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    at: usize,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let Some(target) = self.reached_targets.get(at) else {
      self.stage = if self.asked.include_tag {
        Stage::Carried { run: 0, version: 0 }
      } else {
        Stage::Done
      };
      return Ok(());
    };
    let mut current = target.want;
    loop {
      match graph.kind(current) {
        Kind::Tag => {
          self.chosen.objects.insert(current, admission)?;
          let Some(next) = graph.target(current) else {
            break;
          };
          current = next;
        }
        Kind::Tree | Kind::Blob => {
          self.chosen.objects.insert(current, admission)?;
          break;
        }
        Kind::Commit => break,
      }
    }
    self.stage = Stage::WantsReached {
      at: at.saturating_add(1),
    };
    Ok(())
  }

  /// The walk's tip at `at` and its paint (git's `limit_list` seeded): the wants no run answers and the commits the cut
  /// made whole wanted, [`WANT`]; then the common haves, the commits the cut made whole, and the wants a run answers,
  /// had, [`HAVE`]. A want a run answers, met among the wanted, paints nothing there (`None` paint); `None` past the
  /// last tip.
  fn tip(&self, at: usize) -> Option<(N, Option<u8>)> {
    let sides = &self.sides;
    let lists: [(&[N], u8); 5] = [
      (&sides.wants, WANT),
      (&sides.cut.wants, WANT),
      (&sides.common, HAVE),
      (&sides.cut.haves, HAVE),
      (&sides.one_round, HAVE),
    ];
    let mut at = at;
    for (index, (list, paint)) in lists.into_iter().enumerate() {
      let Some(node) = list.get(at) else {
        at = at.saturating_sub(list.len());
        continue;
      };
      let answered = index == 0 && sides.one_round.contains(node);
      return Some((*node, (!answered).then_some(paint)));
    }
    None
  }

  /// One unit of the tips: the tip at `at` painted where it peels to a commit, the walk begun after the last.
  fn paint_tip<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    at: usize,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let Some((node, paint)) = self.tip(at) else {
      self.stage = Stage::Commits;
      return Ok(());
    };
    self.stage = Stage::Tips {
      at: at.saturating_add(1),
    };
    let Some(paint) = paint else {
      return Ok(());
    };
    if let Some(commit) = commit_of(graph, node) {
      self.paint.paint(graph, commit, paint, admission)?;
    }
    Ok(())
  }

  /// One unit of `include-tag`: a version of a run joined to what the runs carry, or a tag judged.
  fn include_tag<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    match self.stage {
      Stage::Carried { run, version } => {
        self.stage = match self.runs.get(run) {
          None => Stage::Tags { next: 0 },
          Some(found) => {
            let version = version.max(found.after.saturating_add(1));
            if version > found.through {
              Stage::Carried {
                run: run.saturating_add(1),
                version: 0,
              }
            } else {
              let brought = graph.brought_set(found.green, version);
              self.carried.join(&brought, admission)?;
              Stage::Carried {
                run,
                version: version.saturating_add(1),
              }
            }
          }
        };
      }
      Stage::Tags { next } => match graph.tags_from(next).next() {
        None => self.stage = Stage::Done,
        Some((at, tag)) => {
          self.stage = Stage::Tags {
            next: at.saturating_add(1),
          };
          let carried = Carried {
            runs: &self.carried.positions,
            filter: self.asked.filter.as_ref(),
          };
          self.chosen.tag(graph, tag, &carried, admission)?;
        }
      },
      _ => {}
    }
    Ok(())
  }

  /// Processes one sent commit at `position` during [`Stage::Choose`].
  fn choose_one<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    position: u64,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if let Ok(commit) = N::try_from(position) {
      if let Some(row) = graph.commit(commit) {
        if self.asked.sparse.is_none() && matches!(self.chosen.opened, Opened::Once(_)) {
          if !self.is_tree_visited(row.tree) {
            self.queue_commit_tree(graph, (commit, row), admission, counters)?;
            if graph.is_waiting() {
              return Ok(());
            }
          }
        } else {
          let against = self.last_root;
          self.open_root_tree(graph, row.tree, against, admission, counters)?;
          if graph.is_waiting() {
            return Ok(());
          }
        }
      }
      if self
        .asked
        .filter
        .as_ref()
        .is_none_or(|filter| filter.admits(Kind::Commit, 0, 0))
      {
        self.chosen.objects.insert(commit, admission)?;
      }
    }
    self.stage = Stage::Choose {
      next: position.saturating_add(1),
    };
    Ok(())
  }

  /// Opens root `tree` against optional diff base `against` and records it as `last_root`.
  fn open_root_tree<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    tree: N,
    against: Option<N>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    graph.commit_begun(admission);
    let view = view_of(&self.asked, &self.held);
    self
      .chosen
      .root(graph, &view, tree, against, admission, counters)?;
    if !graph.is_waiting() {
      self.last_root = Some(tree);
    }
    Ok(())
  }

  /// Whether `tree` is already present in `held` or has already been opened under `Opened::Once`.
  fn is_tree_visited(&self, tree: N) -> bool {
    if self.held.contains(tree) {
      return true;
    }
    matches!(&self.chosen.opened, Opened::Once(opened) if opened.contains(tree))
  }

  /// Returns `cur`'s first non-graft parent and its commit row, if present.
  fn first_parent<S: Graph<Node = N, Green = G>>(
    &self,
    graph: &S,
    cur: N,
  ) -> Option<(N, super::CommitRow<N>)> {
    if self.sides.cut.grafts.contains(&cur) {
      return None;
    }
    let parent = graph.parents(cur).next()?;
    Some((parent, graph.commit(parent)?))
  }

  /// Opens `commit`'s root tree against its own first parent's tree, queuing unvisited first-parent
  /// ancestors in `self.sent` onto `choose_stack` in parent-first order so every commit diffs
  /// against its actual parent rather than an unrelated SHA-1-adjacent commit. When the first
  /// parent's tree is already visited (or the commit has no parent), opens `row.tree` directly with
  /// zero stack usage.
  fn queue_commit_tree<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    (commit, row): (N, super::CommitRow<N>),
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    let mut cur = commit;
    let mut cur_row = row;
    let mut queued = false;
    let base = loop {
      let Some((parent, parent_row)) = self.first_parent(graph, cur) else {
        break None;
      };
      if self.is_tree_visited(parent_row.tree) {
        break Some(parent_row.tree);
      }
      if self.sent.contains(parent) && parent_row.generation < cur_row.generation {
        if cur_row.tree != parent_row.tree {
          self
            .choose_stack
            .push((cur_row.tree, Some(parent_row.tree)));
          queued = true;
        }
        cur = parent;
        cur_row = parent_row;
        continue;
      }
      break None;
    };
    if !queued {
      let against = base.or(self.last_root);
      return self.open_root_tree(graph, cur_row.tree, against, admission, counters);
    }
    self.choose_stack.push((cur_row.tree, base));
    self
      .choose_peak
      .reach::<(N, Option<N>)>(self.choose_stack.len(), admission)
  }

  /// The edges of the sent commit at `position`: each had parent's tree marked held, as git leaves out the trees of
  /// `mark_edges_uninteresting`; nothing for a graft.
  fn edges_of<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    position: u64,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    let Ok(commit) = N::try_from(position) else {
      return Ok(());
    };
    if self.sides.cut.grafts.contains(&commit) {
      return Ok(());
    }
    for parent in graph
      .parents(commit)
      .filter(|parent| !self.sent.contains(*parent))
    {
      if let Some(row) = graph.commit(parent) {
        self.held.insert(parent, admission)?;
        self.mark.push((row.tree, self.last_root));
        self
          .mark_peak
          .reach::<(N, Option<N>)>(self.mark.len(), admission)?;
        if self.last_root.is_none() {
          self.last_root = Some(row.tree);
        }
      }
    }
    Ok(())
  }

  /// The roots of what else the client holds, marked held (the module doc's item 2): for a thin pack in a shallow
  /// exchange, the tree of each had commit git's command line names (each have it lists, each commit a cut made whole);
  /// and each have that is no commit. Bounded by the request.
  fn haves<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.asked.thin && !self.sides.cut.grafts.is_empty() {
      let listed = listed_haves(graph, &self.asked.haves, admission)?;
      for had in listed.iter().chain(&self.sides.cut.haves) {
        if let Some(row) = graph.commit(*had) {
          self.mark.push((row.tree, self.last_root));
          if self.last_root.is_none() {
            self.last_root = Some(row.tree);
          }
        }
      }
    }
    for have in self
      .sides
      .common
      .iter()
      .filter_map(|node| peel(graph, *node))
    {
      if graph.commit(have).is_none() {
        self.mark.push((have, None));
      }
    }
    self
      .mark_peak
      .reach::<(N, Option<N>)>(self.mark.len(), admission)
  }

  /// Marks `node` held, and queues what a tree holds: a tree already held is skipped whole.
  /// Reads the tree's entries before marking it held so a pause on a let-go pack window leaves
  /// `self.mark` and `self.held` unchanged for in-place resumption.
  fn mark_one<S: Graph<Node = N, Green = G>>(
    &mut self,
    graph: &S,
    node: N,
    against: Option<N>,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if self.held.contains(node) {
      return Ok(());
    }
    if graph.kind(node) == Kind::Tree {
      let entries: Vec<(N, Option<N>)> = match against {
        Some(base) if base != node && self.held.contains(base) => graph.diff_entries(node, base),
        _ => graph.entries(node).map(|entry| (entry, None)).collect(),
      };
      if graph.is_waiting() {
        self.mark.push((node, against));
        return Ok(());
      }
      self.held.insert(node, admission)?;
      self.mark.extend(entries);
      self
        .mark_peak
        .reach::<(N, Option<N>)>(self.mark.len(), admission)?;
    } else {
      self.held.insert(node, admission)?;
    }
    Ok(())
  }
}

impl<N: Copy + Ord + Into<u64>> Sets<N> {
  /// Whether a tree walk is under way.
  fn walking(&self) -> bool {
    self.taking.is_some() || !self.open.is_empty() || !self.frames.is_empty()
  }

  /// The kind of the walk's next unit: an entry of the tree being taken, a tree to open, or a `sparse:oid` frame's entry.
  fn walk_kind(&self) -> super::UnitKind {
    if self.taking.is_some() {
      super::UnitKind::TakeEntry
    } else if !self.open.is_empty() {
      super::UnitKind::OpenTree
    } else {
      super::UnitKind::Frame
    }
  }

  /// One entry of the walk under way: the next entry of the tree being taken, the next tree to open, or the
  /// `sparse:oid` walk's next entry.
  fn walk_one<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if self.taking.is_some() {
      return self.take_one(graph, view, admission, counters);
    }
    if let Some((tree, depth, against)) = self.open.pop() {
      return self.open_one(graph, view, (tree, depth, against), admission, counters);
    }
    let Some(patterns) = view.patterns else {
      return Ok(());
    };
    let next = self.frames.last_mut().map(|frame| frame.entries.pop());
    match next {
      Some(Some((entry, name))) => match graph.kind(entry) {
        Kind::Tree => {
          self.enter(graph, view, patterns, entry, &name, admission, counters)?;
          if graph.is_waiting()
            && let Some(frame) = self.frames.last_mut()
          {
            frame.entries.push((entry, name));
          }
          Ok(())
        }
        Kind::Blob => self.blob(view, patterns, entry, &name, admission),
        Kind::Commit | Kind::Tag => Ok(()),
      },
      Some(None) => self.leave(admission),
      None => Ok(()),
    }
  }

  /// A sent commit's root tree, at depth 0, its walk begun.
  fn root<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    tree: N,
    against: Option<N>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if view.held.contains(tree) {
      return Ok(());
    }
    if let Some(patterns) = view.patterns {
      return self.enter(graph, view, patterns, tree, &[], admission, counters);
    }
    if view.admits(Kind::Tree, 0, 0) {
      self.objects.insert(tree, admission)?;
    }
    self.open.push((tree, 1, against));
    self
      .open_peak
      .reach::<(N, u64, Option<N>)>(self.open.len(), admission)
  }

  /// Opens `tree`, its entries met at `depth`: reads its entry ids (diffing against an already-visited `against` tree
  /// when available) and queues them in [`Sets::taking`] to be resolved one a unit. Reads before mutating `self.opened`
  /// so a pause on a let-go pack window leaves the walk unchanged.
  fn open_one<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    (tree, depth, against): (N, u64, Option<N>),
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if !view.filter.is_none_or(|filter| filter.reaches(depth)) || self.was_opened(tree, depth) {
      return Ok(());
    }
    let can_diff = match (&self.opened, against) {
      (Opened::Once(opened), Some(base))
        if base != tree && (view.held.contains(base) || opened.contains(base)) =>
      {
        Some(base)
      }
      _ => None,
    };
    graph.opening_tree(tree, admission);
    let entries = match can_diff {
      Some(base) => TakingEntries::Diff(graph.diff_entry_ids(tree, base)),
      None => TakingEntries::Plain(graph.entry_ids(tree)),
    };
    if graph.is_waiting() {
      self.open.push((tree, depth, against));
      return Ok(());
    }
    self.mark_opened(tree, depth, admission)?;
    counters.trees = counters.trees.saturating_add(1);
    self.begin_taking(entries, depth, admission)
  }

  /// Whether `tree` has already been opened at a depth at least as shallow as `depth`.
  fn was_opened(&self, tree: N, depth: u64) -> bool {
    match &self.opened {
      Opened::Once(opened) => opened.contains(tree),
      Opened::AtDepth(opened) => opened.get(&tree).is_some_and(|before| *before <= depth),
    }
  }

  /// Records `tree` as opened at `depth`.
  fn mark_opened(&mut self, tree: N, depth: u64, admission: &mut Admission) -> Result<(), Refusal> {
    match &mut self.opened {
      Opened::Once(opened) => {
        opened.insert(tree, admission)?;
      }
      Opened::AtDepth(opened) => {
        if opened.insert(tree, depth).is_none() {
          charge::<(N, u64)>(admission)?;
        }
      }
    }
    Ok(())
  }

  /// Holds `entries` in [`Sets::taking`] charged to `admission`, reversed so [`Sets::take_one`] visits in tree order.
  fn begin_taking(
    &mut self,
    mut entries: TakingEntries,
    depth: u64,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if entries.is_empty() {
      return Ok(());
    }
    entries.reverse();
    let held = admission
      .hold(entries.charge_bytes())
      .map_err(Refusal::PastAdmission)?;
    self.taking = Some(Taking {
      entries,
      depth,
      held,
    });
    Ok(())
  }

  /// The tree being taken's next entry, in a unit of its own: chosen where the filter admits it, queued to open where
  /// it is a tree; the tree done once its last is taken.
  fn take_one<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    let Some(taking) = self.taking.as_mut() else {
      return Ok(());
    };
    let (next, depth) = (taking.entries.pop(), taking.depth);
    if taking.entries.is_empty()
      && let Some(done) = self.taking.take()
    {
      admission.release(done.held);
    }
    let Some((id, counterpart_id)) = next else {
      return Ok(());
    };
    counters.entries_most = counters.entries_most.max(1);
    let Some(entry) = graph.entry_node(&id) else {
      return Ok(());
    };
    if view.held.contains(entry) {
      return Ok(());
    }
    let kind = graph.kind(entry);
    let size = view.size_of(graph, entry, kind);
    if view.admits(kind, size, depth) {
      self.objects.insert(entry, admission)?;
    }
    if kind == Kind::Tree {
      let counterpart = counterpart_id.and_then(|cid| graph.entry_node(&cid));
      self
        .open
        .push((entry, depth.saturating_add(1), counterpart));
      self
        .open_peak
        .reach::<(N, u64, Option<N>)>(self.open.len(), admission)?;
    }
    Ok(())
  }

  /// A want that is no commit, or a tag: the want and every tag of its chain, whatever the filter; a wanted tree's walk
  /// begun with its entries met at depth 0.
  fn want<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    want: N,
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    let mut current = want;
    loop {
      match graph.kind(current) {
        Kind::Tag => {
          self.objects.insert(current, admission)?;
          let Some(next) = graph.target(current) else {
            return Ok(());
          };
          current = next;
        }
        Kind::Tree => {
          self.objects.insert(current, admission)?;
          if let Some(patterns) = view.patterns {
            return self.enter(graph, view, patterns, current, &[], admission, counters);
          }
          self.open.push((current, 0, None));
          return self
            .open_peak
            .reach::<(N, u64, Option<N>)>(self.open.len(), admission);
        }
        Kind::Blob => {
          self.objects.insert(current, admission)?;
          return Ok(());
        }
        Kind::Commit => return Ok(()),
      }
    }
  }

  /// Meets `tree`, named `name` in the tree on top of the walk (git's `LOFS_BEGIN_TREE`): sends it, decides the verdict
  /// a path below it that the patterns leave undecided takes, and keeps a frame for it, its entries' bytes held until it
  /// is left; nothing when the client holds it or it is done.
  #[allow(
    clippy::too_many_arguments,
    reason = "the walk's own state, the view, the patterns and the tree met"
  )]
  fn enter<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    view: &View<'_>,
    patterns: &Patterns,
    tree: N,
    name: &[u8],
    admission: &mut Admission,
    counters: &mut Counters,
  ) -> Result<(), Refusal> {
    if view.held.contains(tree) || self.done.contains(tree) {
      return Ok(());
    }
    let mut entries: Vec<(N, Vec<u8>)> = graph.named_entries(tree).collect();
    if graph.is_waiting() {
      return Ok(());
    }
    let base = self.path.len();
    self.path.extend_from_slice(name);
    let inherited = self.frames.last().is_some_and(|frame| frame.matched);
    let matched = decided(patterns.decide(&self.path, true), inherited);
    self.objects.insert(tree, admission)?;
    if !self.path.is_empty() {
      self.path.push(SLASH);
    }
    self.path_peak.reach::<u8>(self.path.len(), admission)?;
    let bytes = core::mem::size_of::<(N, Vec<u8>)>()
      .saturating_mul(entries.len())
      .saturating_add(entries.iter().map(|(_, name)| name.len()).sum())
      .saturating_add(core::mem::size_of::<Frame<N>>());
    let held = admission
      .hold(crate::to_u64(bytes))
      .map_err(Refusal::PastAdmission)?;
    entries.reverse();
    counters.trees = counters.trees.saturating_add(1);
    self.frames.push(Frame {
      tree,
      base,
      matched,
      left_out_below: false,
      entries,
      held,
    });
    Ok(())
  }

  /// Meets `blob`, named `name` in the tree on top of the walk (git's `LOFS_BLOB`): sent when its path is matched;
  /// otherwise left out for now, its tree told, and asked again wherever else it is met.
  fn blob(
    &mut self,
    view: &View<'_>,
    patterns: &Patterns,
    blob: N,
    name: &[u8],
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    if view.held.contains(blob) || self.objects.contains(blob) {
      return Ok(());
    }
    let base = self.path.len();
    self.path.extend_from_slice(name);
    self.path_peak.reach::<u8>(self.path.len(), admission)?;
    let inherited = self.frames.last().is_some_and(|frame| frame.matched);
    let matched = decided(patterns.decide(&self.path, false), inherited);
    self.path.truncate(base);
    if matched {
      self.objects.insert(blob, admission)?;
      return Ok(());
    }
    if let Some(frame) = self.frames.last_mut() {
      frame.left_out_below = true;
    }
    Ok(())
  }

  /// Leaves the tree on top of the walk (git's `LOFS_END_TREE`): done when no blob below it was left out, and its tree
  /// told when one was; its entries' bytes given back.
  fn leave(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    let Some(frame) = self.frames.pop() else {
      return Ok(());
    };
    self.path.truncate(frame.base);
    if let Some(parent) = self.frames.last_mut() {
      parent.left_out_below |= frame.left_out_below;
    }
    admission.release(frame.held);
    if !frame.left_out_below {
      self.done.insert(frame.tree, admission)?;
    }
    Ok(())
  }

  /// `include-tag`, for one annotated tag: it and its chain sent when the chain ends at an object the pack carries.
  fn tag<S: Graph<Node = N>>(
    &mut self,
    graph: &S,
    tag: N,
    carried: &Carried<'_>,
    admission: &mut Admission,
  ) -> Result<(), Refusal> {
    charge::<N>(admission)?;
    let mut chain = vec![tag];
    let mut current = tag;
    let mut ends = None;
    while graph.kind(current) == Kind::Tag {
      let Some(next) = graph.target(current) else {
        break;
      };
      if graph.kind(next) == Kind::Tag {
        charge::<N>(admission)?;
        chain.push(next);
      } else {
        ends = Some(next);
      }
      current = next;
    }
    let packed = ends.is_some_and(|end| self.objects.contains(end) || carried.holds(graph, end));
    if packed {
      for link in chain {
        self.objects.insert(link, admission)?;
      }
    }
    Ok(())
  }
}

/// The commit `node` names through its tags, if it names one.
fn commit_of<S: Graph>(graph: &S, node: S::Node) -> Option<S::Node> {
  peel(graph, node).filter(|peeled| graph.commit(*peeled).is_some())
}

/// The haves git lists for `pack-objects` (`do_got_oid`'s `have_obj`), those the store holds: in the order sent, a
/// commit only when no have before it named it or named it as a parent, any other object each time.
fn listed_haves<S: Graph>(
  graph: &S,
  haves: &[ObjectId],
  admission: &mut Admission,
) -> Result<Vec<S::Node>, Refusal> {
  let mut marked = BTreeSet::new();
  let mut listed = Vec::new();
  for node in haves.iter().filter_map(|id| graph.node(id)) {
    let counts = if graph.commit(node).is_some() {
      let new = marked.insert(node);
      for parent in graph.parents(node) {
        charge::<S::Node>(admission)?;
        marked.insert(parent);
      }
      new
    } else {
      true
    };
    if counts {
      charge::<(S::Node, S::Node)>(admission)?;
      listed.push(node);
    }
  }
  Ok(listed)
}

/// The objects the runs carry, as runs of positions, joined a version a unit (A-745), kept only for `include-tag` to ask
/// of; charged a run's bytes as its runs grow.
#[derive(Default)]
struct RunsCarried {
  /// The positions.
  positions: Positions,
  /// Its runs charged so far.
  charged: usize,
}

impl RunsCarried {
  /// Joins `brought` to what the runs carry.
  fn join(&mut self, brought: &Positions, admission: &mut Admission) -> Result<(), Refusal> {
    self.positions = self.positions.union(brought);
    let runs = self.positions.runs();
    if runs > self.charged {
      admission
        .charge_items::<(u64, u64)>(runs.saturating_sub(self.charged))
        .map_err(Refusal::PastAdmission)?;
      self.charged = runs;
    }
    Ok(())
  }
}

/// What the runs carry as `include-tag` asks it: an object one of them brought that the filter admits.
struct Carried<'c> {
  /// The positions the runs brought.
  runs: &'c Positions,
  /// The filter.
  filter: Option<&'c Filter>,
}

impl Carried<'_> {
  /// Whether the runs carry `node`.
  fn holds<S: Graph>(&self, graph: &S, node: S::Node) -> bool {
    if !self.runs.contains(node.into()) {
      return false;
    }
    let kind = graph.kind(node);
    let size = size_for(self.filter, graph, node, kind);
    self
      .filter
      .is_none_or(|filter| filter.admits(kind, size, 0))
  }
}

/// Whether a path is matched: by its own verdict, or by `inherited`, the verdict of the tree it is in, when its own is
/// undecided.
fn decided(verdict: Verdict, inherited: bool) -> bool {
  match verdict {
    Verdict::Matched => true,
    Verdict::NotMatched => false,
    Verdict::Undecided => inherited,
  }
}
