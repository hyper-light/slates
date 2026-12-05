//! A verdict's units decided a slice at a time (A-920 piece 3c; A-658's units, `position`): [`Green::decide_units`]'s
//! dimensions, each a phase over the resolved increment's paths, a unit each, taken on from the key or the index after
//! the last one decided, so a step stops between any two units and the next takes it on there. The whole decision is
//! the phases run to their end with nothing ever spent; the units and their order are the same however it is sliced.
//!
//! **Contract.** Between two of its steps neither the green, the increment nor its resolution changes: an import
//! batch's scratch member and its pending work under the landing turn.

use std::collections::BTreeSet;
use std::ops::Bound;

use super::{Green, Increment, MergeConflictClass, Resolved, node_exclusive_paths, position};

/// Where a decision stands between its steps, and what its earlier phases left for its later ones.
#[derive(Debug, Default)]
pub(crate) struct Deciding {
  /// The phase it is in ([`PHASES`]).
  phase: usize,
  /// The last key the phase decided, for a phase over a map or a set: it goes on after it.
  after: Option<String>,
  /// The next index the phase decides, for a phase over a list or the increment's ops.
  at: usize,
  /// The paths the increment declares removing ([`Resolved::cleared`]), pure in the work so
  /// unit membership in [`Green::decide_handed_some`] never depends on HEAD.
  cleared: BTreeSet<String>,
  /// Source paths of renames that actually remove their source at HEAD (`dst != src` and either
  /// `!green.same_file(src, dst)` or `dst` itself is cleared in this increment), so POSIX no-op
  /// renames never count as clearing children while cleared-destination same-file renames DO
  /// vacate their source (`A-947` Round 14 `R13-B1`, Round 22 `R21-P5`).
  renamed_sources: BTreeSet<String>,
  /// Source paths of non-self renames (`dst != src`) so handed-write footprints know whether a
  /// hard link's home participates in an outgoing rename without allocating adjacency lists
  /// (`A-947` Round-31 `R30-M3`).
  has_outgoing_rename: BTreeSet<String>,
  /// Rename sources that can reach at least one path changed in [`position::Since`] along one or
  /// more non-self outgoing rename edges, precomputed once in O(|renames| log |renames|) on
  /// re-judgments (empty on first judgments) so per-unit footprints check transitive rename-chain
  /// invalidation in O(log |renames|) with zero allocations (`A-947` Round-31 `R30-M3`).
  outgoing_dirty: BTreeSet<String>,
  /// The homes whose nodes the increment hands on to links ([`Green::decide_handed_some`]).
  homes: BTreeSet<String>,
  /// The paths the node-exclusive rule has judged ([`Green::decide_node_exclusive_some`]).
  judged: BTreeSet<String>,
  /// Whether [`Deciding::cleared`] is found: by the first unit's first step where it is judged, else by its own phase.
  cleared_found: bool,
  /// The content paths whose ops do not fit what they edit at the work's base, found so far by the first unit's walk.
  unfit: Vec<String>,
  /// The directory removal being decided over steps, its children counted ([`Green::decide_rmdirs_some`]).
  rmdir: Option<RmdirWalk>,
}

/// A directory's removal being decided over steps ([`Green::decide_rmdirs_some`], A-920): of the paths the increment
/// removes itself under it, from the least, those each of the head's node maps holds, counted a path a unit. A child the
/// work does not remove itself is one more key under the directory in a map than its count there.
#[derive(Debug, Default)]
struct RmdirWalk {
  /// Of the paths counted, those each map holds ([`Green::held_under`]'s order).
  cleared: [usize; 5],
  /// The last path counted.
  after: Option<String>,
}

/// What a phase decides from: the increment and its resolution.
struct DecideIn<'d> {
  inc: &'d Increment,
  r: &'d Resolved,
}

/// What a phase decides into: the units, where it stands, and whether its step is spent.
struct Walk<'w> {
  units: &'w mut position::Units,
  deciding: &'w mut Deciding,
  spent: &'w mut dyn FnMut() -> bool,
}

impl Deciding {
  /// Populates [`Self::cleared`], [`Self::renamed_sources`], [`Self::has_outgoing_rename`], and
  /// (when re-judging against `since`) [`Self::outgoing_dirty`] from `green` and `r` once. A
  /// non-self rename `src -> dst` vacates `src` when `!green.noop_same_file(src, dst, base)` OR
  /// when `dst` is cleared by an unlink, rmdir, or another vacating rename in `r`, propagated to a
  /// least fixpoint in O(|renames| log |renames|) (`A-947` Round 14 `R13-B1`, Round 21 `R20-P1`,
  /// Round 22 `R21-P5`, Round 27 `R26-M-S3`, Round 31 `R30-M3`).
  fn init_cleared<'r>(
    &mut self,
    green: &Green,
    r: &'r Resolved,
    base: u64,
    since: Option<&position::Since>,
  ) {
    self.cleared = r.cleared();
    let mut cleared_work: Vec<&'r str> = Vec::new();
    for (dst, src) in &r.renames {
      if dst != src {
        self.has_outgoing_rename.insert(src.clone());
        if !green.noop_same_file(src, dst, base) && self.renamed_sources.insert(src.clone()) {
          cleared_work.push(src.as_str());
        }
      }
    }
    for path in r.unlinks.iter().chain(r.rmdirs.iter()) {
      if r.renames.contains_key(path) {
        cleared_work.push(path.as_str());
      }
    }
    while let Some(dst) = cleared_work.pop() {
      if let Some(src) = r.renames.get(dst)
        && src != dst
        && self.renamed_sources.insert(src.clone())
      {
        cleared_work.push(src.as_str());
      }
    }
    if let Some(since) = since {
      self.init_outgoing_dirty(r, since);
    }
    self.cleared_found = true;
  }

  /// Propagates [`position::Since::path_changed`] backward along `r.renames` (`dst -> src`) once
  /// in O(|renames| log |renames|) time and O(|renames|) space so every node that can reach any
  /// changed rename destination along one or more non-self outgoing rename edges is marked in
  /// [`Self::outgoing_dirty`] (`A-947` Round-31 `R30-M3`).
  fn init_outgoing_dirty<'r>(&mut self, r: &'r Resolved, since: &position::Since) {
    let mut dirty_work: Vec<&'r str> = Vec::new();
    for (dst, src) in &r.renames {
      if dst != src && since.path_changed(dst) && self.outgoing_dirty.insert(src.clone()) {
        dirty_work.push(src.as_str());
      }
    }
    while let Some(node) = dirty_work.pop() {
      if let Some(prev_src) = r.renames.get(node)
        && prev_src != node
        && self.outgoing_dirty.insert(prev_src.clone())
      {
        dirty_work.push(prev_src.as_str());
      }
    }
  }

  /// Computes the set of non-no-op rename sources of `r` at `base` (shared with `stack/judge.rs`
  /// so [`Green::handed_home`] uses identical rename-source rules everywhere, `A-947` Round-28
  /// `R27-M5`).
  pub(super) fn renamed_sources_for(green: &Green, r: &Resolved, base: u64) -> BTreeSet<String> {
    let mut deciding = Self::default();
    deciding.init_cleared(green, r, base, None);
    deciding.renamed_sources
  }

  /// Whether `r` actually emits a removal of `path` at HEAD (excluding POSIX no-op renames).
  fn actually_cleared(&self, r: &Resolved, path: &str) -> bool {
    r.unlinks.contains(path) || r.rmdirs.contains(path) || self.renamed_sources.contains(path)
  }

  /// Whether any non-self rename source strictly beneath `prefix` can reach a changed path along
  /// outgoing rename edges (`A-947` Round-31 `R30-M3`).
  fn has_outgoing_dirty_beneath(&self, prefix: &str) -> bool {
    self
      .outgoing_dirty
      .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
      .next()
      .is_some_and(|src| src.starts_with(prefix))
  }

  /// Whether `path` can reach a changed path along one or more non-self outgoing rename edges
  /// (`A-947` Round-31 `R30-M3`).
  fn outgoing_dirty(&self, path: &str) -> bool {
    self.outgoing_dirty.contains(path)
  }

  /// The non-self incoming rename source targeting `path`, if any.
  fn incoming_rename<'r>(r: &'r Resolved, path: &str) -> Option<&'r str> {
    r.renames
      .get(path)
      .map(String::as_str)
      .filter(|src| *src != path)
  }

  /// One path of what the decision's earlier phases left for its later ones let go: whether one was (A-920 piece 3h,
  /// [`super::Resolved::release_one`]).
  pub(crate) fn release_one(&mut self) -> bool {
    self.cleared.pop_first().is_some()
      || self.renamed_sources.pop_first().is_some()
      || self.has_outgoing_rename.pop_first().is_some()
      || self.outgoing_dirty.pop_first().is_some()
      || self.homes.pop_first().is_some()
      || self.judged.pop_first().is_some()
      || self.unfit.pop().is_some()
  }
}

impl Walk<'_> {
  /// Whether the step is spent once `key` is decided; where it is, the phase goes on after `key` at the next.
  fn spent_after(&mut self, key: &str) -> bool {
    let spent = (self.spent)();
    if spent {
      self.deciding.after = Some(key.to_owned());
    }
    spent
  }

  /// Whether the step is spent once index `at` is decided; where it is, the phase goes on at the next index.
  fn spent_at(&mut self, at: usize) -> bool {
    self.deciding.at = at.saturating_add(1);
    (self.spent)()
  }

  /// The keys after the last one decided: what a phase over a map or a set takes on.
  fn after(&self) -> (Bound<&str>, Bound<&str>) {
    let after = self.deciding.after.as_deref();
    (
      after.map_or(Bound::Unbounded, Bound::Excluded),
      Bound::Unbounded,
    )
  }
}

/// A phase: whether it ended; where it did not, its step is spent.
type Phase = fn(&Green, &DecideIn<'_>, &mut Walk<'_>) -> bool;

/// The phases, in the order the whole verdict pushes its units (A-658, `position`).
const PHASES: [Phase; 17] = [
  Green::decide_first,
  Green::decide_copies_phase,
  Green::decide_specials_some,
  Green::decide_cleared,
  Green::decide_handed_some,
  Green::decide_renames_some,
  Green::decide_creates_some,
  Green::decide_unlinks_some,
  Green::decide_content_some,
  Green::decide_rmdirs_some,
  Green::decide_mkdirs_some,
  Green::decide_modes_some,
  Green::decide_symlinks_some,
  Green::decide_hardlinks_some,
  Green::decide_xattr_sets_some,
  Green::decide_xattr_removes_some,
  Green::decide_node_exclusive_some,
];

/// The files the work removes or replaces: the first unit's footprint names the links to them (A-669).
fn leaving(r: &Resolved) -> Vec<&str> {
  r.unlinks
    .iter()
    .chain(r.renames.keys())
    .map(String::as_str)
    .collect()
}

/// Rename endpoints (`dst` and `src`) whose hardlink state governs whether `Green::handed_home`
/// treats a rename as replacing `dst` (`A-947` Round 15 `R14-B1`) or whether `Green::content_fits`
/// resolves a POSIX no-op rename to the file's canonical home (`A-947` Round 20 `R19-P3`).
fn rename_ends(r: &Resolved) -> Vec<&str> {
  r.renames
    .iter()
    .flat_map(|(dst, src)| [dst.as_str(), src.as_str()])
    .collect()
}

impl Green {
  /// Decides every dimension of an increment unit by unit into `units` (A-658, `position`): each unit one verdict
  /// function over its own paths, in the order the whole verdict pushes its effects and windows, so the verdict reached
  /// at one head is reached at a later one by judging again only the units the versions since changed.
  pub(super) fn decide_units(&self, inc: &Increment, r: &Resolved, units: &mut position::Units) {
    let mut deciding = Deciding::default();
    while !self.decide_some(inc, r, (units, &mut deciding), &mut || false) {}
  }

  /// [`Green::decide_units`] taken on from `deciding`, a unit at least, until `spent`: whether every unit is decided.
  pub(super) fn decide_some(
    &self,
    inc: &Increment,
    r: &Resolved,
    (units, deciding): (&mut position::Units, &mut Deciding),
    spent: &mut dyn FnMut() -> bool,
  ) -> bool {
    let from = DecideIn { inc, r };
    let mut walk = Walk {
      units,
      deciding,
      spent,
    };
    while let Some(phase) = PHASES.get(walk.deciding.phase) {
      if !phase(self, &from, &mut walk) {
        return false;
      }
      walk.deciding.phase = walk.deciding.phase.saturating_add(1);
      walk.deciding.after = None;
      walk.deciding.at = 0;
    }
    true
  }

  /// What the work and its base decide: an operation no verdict applies, an edit that does not fit what it edits. The
  /// head decides one thing of it, the file an edit declared at a link edits when the work hands that file's node on to
  /// the link (A-669), which turns only with the links naming the files the work removes or replaces. One unit, judged
  /// over steps (A-920 3j): its first asks whether it is judged at all ([`position::Units::judges`]) and finds the paths
  /// the work removes itself; then each content path's fit to its base is a unit of the walk ([`Green::content_fits`]),
  /// the unfit kept; and the unit is pushed whole when the walk ends, so the units are the same however it is sliced.
  fn decide_first(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let r = from.r;
    if walk.deciding.at == 0 {
      walk.deciding.at = 1;
      let left = leaving(r);
      let ends = rename_ends(r);
      let footprint = position::Footprint::links_naming(&left).and_paths(&ends);
      if !walk.units.judges(&footprint) {
        return self.first_unit_pushed(from, walk);
      }
      walk
        .deciding
        .init_cleared(self, r, from.inc.base, walk.units.prior_since());
      if (walk.spent)() {
        return false;
      }
    }
    for (path, ops) in r.content.range::<str, _>(walk.after()) {
      if !self.content_fits(
        from.inc,
        r,
        (&walk.deciding.cleared, &walk.deciding.renamed_sources),
        (path.as_str(), ops.as_slice()),
      ) {
        walk.deciding.unfit.push(path.clone());
      }
      if walk.spent_after(path) {
        return false;
      }
    }
    self.first_unit_pushed(from, walk)
  }

  /// The first unit pushed ([`Green::decide_first`]): its windows the work's invalid operations and its unfit content,
  /// as found by its walk; judged whole here should the units judge it where its first step found they would not.
  fn first_unit_pushed(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (inc, r) = (from.inc, from.r);
    let unfit = core::mem::take(&mut walk.deciding.unfit);
    let walked = walk.deciding.cleared_found;
    let left = leaving(r);
    let ends = rename_ends(r);
    let footprint = position::Footprint::links_naming(&left).and_paths(&ends);
    walk.units.unit(footprint, |_, sink| {
      let unfit = if walked {
        unfit
      } else {
        let mut fresh = Deciding::default();
        fresh.init_cleared(self, r, inc.base, None);
        r.content
          .iter()
          .filter(|(path, ops)| {
            !self.content_fits(
              inc,
              r,
              (&fresh.cleared, &fresh.renamed_sources),
              (path.as_str(), ops.as_slice()),
            )
          })
          .map(|(path, _)| path.clone())
          .collect()
      };
      sink.windows(
        r.invalid
          .iter()
          .chain(unfit.iter())
          .map(|path| Green::window(path, MergeConflictClass::TypeChanged)),
      );
    });
    true
  }

  /// Copies first, and what lands on their trees after them (A-586): their effects lead, as commit applies them. One
  /// unit, whole.
  fn decide_copies_phase(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    if !from.r.copies.is_empty() {
      walk
        .units
        .copies(|sink| self.decide_copy_unit(from.inc, from.r, sink));
    }
    true
  }

  /// Each IPC node the increment makes, a unit each.
  fn decide_specials_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let r = from.r;
    for (path, node) in r.specials.range::<str, _>(walk.after()) {
      let unlinked = r.unlinks.contains(path);
      walk.units.unit(position::Footprint::path(path), |_, sink| {
        sink.of(self.merge_special(path, from.inc.base, *node, unlinked))
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The paths the increment removes itself: a rename over a file and a directory's removal read them.
  fn decide_cleared(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    if !walk.deciding.cleared_found {
      walk
        .deciding
        .init_cleared(self, from.r, from.inc.base, walk.units.prior_since());
    }
    true
  }

  /// Stack-allocated extra paths (`home` and optional incoming rename source) plus outgoing
  /// rename-chain dirty flag governing [`Green::handed_home`] when `path` is a hard link to `home`
  /// (`A-947` Round 15 `R14-B1`, Round 28 `R27-M5`, Round 31 `R30-M3`).
  fn handed_extra_paths<'a>(
    &'a self,
    r: &'a Resolved,
    deciding: &'a Deciding,
    path: &str,
  ) -> ([&'a str; 2], usize, bool) {
    let Some(home) = self.hardlinks.get(path).map(String::as_str) else {
      return (["", ""], 0, false);
    };
    let incoming = Deciding::incoming_rename(r, home);
    let has_outgoing = deciding.has_outgoing_rename.contains(home);
    if !r.unlinks.contains(home) && incoming.is_none() && !has_outgoing {
      return (["", ""], 0, false);
    }
    let dirty = has_outgoing && deciding.outgoing_dirty(home);
    match incoming {
      Some(src) => ([home, src], 2, dirty),
      None => ([home, ""], 1, dirty),
    }
  }

  /// The writes a node takes to the link it passes to (A-669), a unit each: each link the increment declares writes at
  /// whose node's home it removes or replaces ([`Green::handed_home`]), judged and handed on ([`Green::merge_handed`]).
  /// Notes the homes handed on, which the removals read ([`Green::decide_renames_some`],
  /// [`Green::decide_unlinks_some`]); the content's unit for each such link is empty. Whether a link stands at a path
  /// the work writes is the head's, while which units there are is the work's alone (A-658, `position`), so a work that
  /// removes or replaces a file has a unit for every path it writes and declares nothing else of, empty where no node
  /// passes: its footprint is the path, the home its node passes from when one does, and any non-self incoming/outgoing
  /// rename endpoints governing its link target.
  fn decide_handed_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (inc, r) = (from.inc, from.r);
    if r.unlinks.is_empty() && r.renames.is_empty() {
      return true; // nothing removed or replaced: no node passes on
    }
    for (heir, ops) in r.content.range::<str, _>(walk.after()) {
      if !r.declares_more_than_writes(heir, &walk.deciding.cleared) {
        let home = self.handed_home(
          r,
          heir,
          inc.base,
          (&walk.deciding.cleared, &walk.deciding.renamed_sources),
        );
        walk.deciding.homes.extend(home.map(str::to_owned));
        let (extra_buf, extra_len, extra_dirty) = self.handed_extra_paths(r, walk.deciding, heir);
        let extra = extra_buf.get(..extra_len).unwrap_or(&[]);
        let footprint = home
          .map_or(position::Footprint::path(heir), |home| {
            position::Footprint::pair(heir, home)
          })
          .and_paths(extra)
          .and_dirty(extra_dirty);
        walk.units.unit(footprint, |_, sink| {
          let Some(home) = home else {
            return;
          };
          let unlinked = r.unlinks.contains(home);
          match self.merge_handed((heir, ops), (home, unlinked), (inc.base, inc.post())) {
            Ok(effects) => sink.effect_list(effects),
            Err(window) => sink.windows([window]),
          }
        });
      }
      if walk.spent_after(heir) {
        return false;
      }
    }
    true
  }

  /// The content dimension's renames, a unit each. A replacement by a rename of a file whose node a link the work's base
  /// never had now names is refused before it is merged, unless the increment hands the node on itself (the homes,
  /// [`Green::decide_handed_some`]): rename against rename for a replaced destination, as a change the work did not see
  /// is ([`Green::leaves_to_an_unseen_link`], A-670). Such a unit reads the links naming its file, whose changes are
  /// recorded at the links' own names, never at the file's, so its footprint names them (A-658, `position`).
  fn decide_renames_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (inc, r) = (from.inc, from.r);
    for (dst, source) in r.renames.range::<str, _>(walk.after()) {
      let ops = r.content.get(dst).map(Vec::as_slice).unwrap_or(&[]);
      let replaced = [dst.as_str()];
      let footprint = position::Footprint::pair(dst, source)
        .and_links_naming(&replaced)
        .and_dirty(walk.deciding.outgoing_dirty(dst));
      let dst_cleared = walk.deciding.actually_cleared(r, dst);
      let homes = &walk.deciding.homes;
      walk.units.unit(footprint, |_, sink| {
        let noop = self.is_noop_rename(source, dst, dst_cleared, inc.base);
        let unseen =
          !noop && !dst_cleared && self.leaves_to_an_unseen_link(dst, inc.base, (r, homes));
        let merged = if unseen {
          Err(Green::window(dst, MergeConflictClass::RenameRename))
        } else {
          let moved = (inc.base, inc.post());
          self.merge_rename(
            (dst, ops),
            moved,
            (source.as_str(), dst_cleared),
            sink.effects,
          )
        };
        if let Err(window) = merged {
          sink.windows.push(window);
        }
      });
      if walk.spent_after(dst) {
        return false;
      }
    }
    true
  }

  /// The content dimension's creates, a unit each.
  fn decide_creates_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (inc, r) = (from.inc, from.r);
    for path in r.creates.range::<str, _>(walk.after()) {
      let footprint = position::Footprint::path(path).and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        let content = r.content.get(path).map(Vec::as_slice).unwrap_or(&[]);
        sink.of(self.merge_create(path, (content, inc.post()), (r, renamed_sources)))
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The content dimension's unlinks, a unit each. A removal of a file whose node a link the work's base never had now
  /// names is refused before it is merged, unless the increment hands the node on itself: delete against modify, as a
  /// change the work did not see is ([`Green::leaves_to_an_unseen_link`], A-670); its footprint names the links.
  fn decide_unlinks_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    for path in r.unlinks.range::<str, _>(walk.after()) {
      let removed = [path.as_str()];
      let footprint = position::Footprint::path(path)
        .and_links_naming(&removed)
        .and_dirty(walk.deciding.outgoing_dirty(path));
      let homes = &walk.deciding.homes;
      walk.units.unit(footprint, |_, sink| {
        sink.of(if self.leaves_to_an_unseen_link(path, base, (r, homes)) {
          Err(Green::window(path, MergeConflictClass::DeleteModify))
        } else {
          self.merge_unlink(path, base)
        })
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// Extra footprint paths and outgoing-rename dirty flag for a content edit unit at `path`
  /// (`A-947` Round 20 `R19-P3`, Round 21 `R20-P1`, Round 28 `R27-M5`, Round 31 `R30-M3`).
  fn content_extra_paths<'a>(
    &'a self,
    r: &'a Resolved,
    deciding: &'a Deciding,
    path: &'a str,
    target: &'a str,
  ) -> (Vec<&'a str>, bool) {
    let (handed_buf, handed_len, handed_dirty) = self.handed_extra_paths(r, deciding, path);
    let incoming = r.renames.get(path).map(String::as_str);
    let target_extra = (target != path).then_some(target);
    let target_rename_src = (target != path)
      .then(|| r.renames.get(target).map(String::as_str))
      .flatten();
    let sibling_rename_srcs = (target != path)
      .then(|| self.links_to.get(target))
      .flatten()
      .into_iter()
      .flatten()
      .filter(|other| other.as_str() != path && r.content.contains_key(other.as_str()))
      .filter_map(|other| r.renames.get(other.as_str()).map(String::as_str));
    let dirty = handed_dirty
      || deciding.outgoing_dirty(path)
      || (target != path && deciding.outgoing_dirty(target));
    let paths = handed_buf
      .get(..handed_len)
      .unwrap_or(&[])
      .iter()
      .copied()
      .chain(incoming)
      .chain(target_extra)
      .chain(target_rename_src)
      .chain(sibling_rename_srcs)
      .collect();
    (paths, dirty)
  }

  /// Whether canonical `target` (`target != path`) collides with another write, create, non-no-op
  /// incoming rename, or sibling no-op hardlink content edit in `r` (`A-947` Round 21 `R20-P1`,
  /// Round 22 `R21-P5`).
  fn canonical_target_collides(
    &self,
    r: &Resolved,
    deciding: &Deciding,
    (path, target): (&str, &str),
    base: u64,
  ) -> bool {
    if r.content.contains_key(target) || r.creates.contains(target) {
      return true;
    }
    if r.renames.get(target).is_some_and(|src| {
      !self.is_noop_rename(src, target, deciding.actually_cleared(r, target), base)
    }) {
      return true;
    }
    self.links_to.get(target).is_some_and(|links| {
      links.iter().any(|other| {
        other != path
          && !r.creates.contains(other)
          && r.content.contains_key(other)
          && r.renames.get(other).is_some_and(|src| {
            self.is_noop_rename(src, other, deciding.actually_cleared(r, other), base)
          })
      })
    })
  }

  /// The content dimension's edits, a unit each: every path the increment edits without creating
  /// gets a unit (pure in `r`, preserving A-658 unit membership); non-no-op renames leave their
  /// ops to [`Green::decide_renames_some`], while POSIX no-op renames (`src == path` or unchanged
  /// `same_file(src, path)` with uncleared `path`) apply edits to the canonical file home so
  /// writes are never silently dropped or redirected onto stale/colliding targets (`A-947` Round
  /// 20 `R19-P3`, Round 21 `R20-P1`, `R20-S2`, Round 22 `R21-P5`).
  fn decide_content_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (inc, r) = (from.inc, from.r);
    for (path, ops) in r.content.range::<str, _>(walk.after()) {
      if !r.creates.contains(path) {
        let cleared = &walk.deciding.cleared;
        let rename_src = r.renames.get(path).map(String::as_str);
        let path_cleared = walk.deciding.actually_cleared(r, path);
        let noop_rename =
          rename_src.is_some_and(|src| self.is_noop_rename(src, path, path_cleared, inc.base));
        let target = if noop_rename {
          self.file_named(path)
        } else {
          path.as_str()
        };
        let target_cleared =
          r.unlinks.contains(target) || walk.deciding.renamed_sources.contains(target);
        let (extra_paths, extra_dirty) = self.content_extra_paths(r, walk.deciding, path, target);
        let target_links = [target];
        let footprint = if target != path {
          position::Footprint::path(path)
            .and_paths(&extra_paths)
            .and_links_naming(&target_links)
            .and_dirty(extra_dirty)
        } else {
          position::Footprint::path(path)
            .and_paths(&extra_paths)
            .and_dirty(extra_dirty)
        };
        let deciding = &*walk.deciding;
        walk.units.unit(footprint, |placed, sink| {
          if rename_src.is_some() && !noop_rename {
            return;
          }
          // A link's writes go with the node handed on to it (`decide_handed_some`); only a change at the link or
          // at a non-self rename targeting or leaving its home turns that.
          if self
            .handed_home(r, path, inc.base, (cleared, &deciding.renamed_sources))
            .is_some()
          {
            return;
          }
          if target != path && self.changed_last(self.hardlink_changed_of(path), path) > inc.base {
            sink.of(Err(Green::window(path, MergeConflictClass::TypeChanged)));
            return;
          }
          if target != path && self.canonical_target_collides(r, deciding, (path, target), inc.base)
          {
            sink.of(Err(Green::window(path, MergeConflictClass::Overlap)));
            return;
          }
          let usable_placed =
            placed.filter(|(at, _)| self.changed_last(self.hardlink_changed_of(path), path) <= *at);
          self.merge_content(inc, target, target_cleared, (ops, usable_placed), sink);
        });
      }
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The directories the increment makes, a unit each.
  fn decide_mkdirs_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    for path in from.r.mkdirs.range::<str, _>(walk.after()) {
      let footprint = position::Footprint::path(path).and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        sink.of(self.merge_mkdir(path, (from.r, renamed_sources)))
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The directories the increment removes, a unit each over the directory's tree.
  ///
  /// A removal's children are counted, never walked whole (A-920: a directory of 9,000 files the work removed walked them
  /// all in one unit, 4.96 ms debug): the head's keys under the directory in each map, a descent each; and the paths the
  /// work removes itself under it, a path a unit, counted where each map holds them. A child survives exactly where a
  /// map holds more keys under the directory than its count, so the removal is delete against modify there.
  fn decide_rmdirs_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    // Taken on after the last directory decided; a removal whose children were being counted is taken on again there.
    let after = walk.deciding.after.clone();
    let from_after = after.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    for path in from
      .r
      .rmdirs
      .range::<str, _>((from_after, Bound::Unbounded))
    {
      let Some(decided) = self.rmdir_decided(path, from, walk) else {
        return false;
      };
      let prefix = format!("{path}/");
      let footprint = position::Footprint::directory(path)
        .and_dirty(walk.deciding.has_outgoing_dirty_beneath(&prefix));
      walk.units.unit(footprint, |_, sink| sink.of(decided));
      // Its place kept whether the step is spent here or not: a step spent counting a later directory's children takes
      // the phase on after this one, never at it again. Kept only when spent, the next step decided this directory a
      // second time over the later one's half-made count, a unit pushed twice and a removal the work makes whole judged
      // delete against modify (the git-2000 import's r593, 2026-11-27; red in
      // `applying_tests::a_revision_removing_a_directorys_files_then_the_directory_is_accepted_however_it_is_judged`).
      walk.deciding.after = Some(path.clone());
      if (walk.spent)() {
        return false;
      }
    }
    true
  }

  /// The removal of the directory at `path` decided ([`Green::decide_rmdirs_some`]), its children counted from where the
  /// last step left them: none while the step is spent before they all are. Also refuses when the
  /// increment adds any new descendant strictly beneath `path` without recreating `path` via
  /// `mkdir` (`A-947` Round 13 `R12-B1`).
  fn rmdir_decided(
    &self,
    path: &str,
    from: &DecideIn<'_>,
    walk: &mut Walk<'_>,
  ) -> Option<Result<Option<super::Effect>, super::ConflictWindow>> {
    if walk.deciding.rmdir.is_none() {
      if let Some(decided) = self.rmdir_before_children(path, from.inc.base) {
        return Some(decided);
      }
      walk.deciding.rmdir = Some(RmdirWalk::default());
    }
    let prefix = format!("{path}/");
    if !self.rmdir_children_counted(from.r, &prefix, walk) {
      return None;
    }
    let counted = walk.deciding.rmdir.take().unwrap_or_default();
    let live = self
      .held_under(&prefix)
      .iter()
      .zip(counted.cleared)
      .any(|(held, cleared)| *held > cleared)
      || (!from.r.mkdirs.contains(path) && from.r.adds_child_beneath(&prefix));
    Some(if live {
      Err(Green::window(path, MergeConflictClass::DeleteModify))
    } else {
      Ok(Some(super::Effect::RemoveDir(path.to_owned())))
    })
  }

  /// The paths the work removes itself under `prefix` counted where each of the head's maps holds
  /// them and the increment's removal op matches that node kind, a path a unit from the last
  /// counted: whether all are, else the step is spent.
  fn rmdir_children_counted(&self, r: &Resolved, prefix: &str, walk: &mut Walk<'_>) -> bool {
    let Walk {
      deciding, spent, ..
    } = walk;
    let Deciding {
      cleared,
      renamed_sources,
      rmdir,
      ..
    } = &mut **deciding;
    let Some(counting) = rmdir.as_mut() else {
      return true;
    };
    let mut counted = 0u64;
    let all = loop {
      let from = counting
        .after
        .as_deref()
        .map_or(Bound::Included(prefix), Bound::Excluded);
      let Some(child) = cleared
        .range::<str, _>((from, Bound::Unbounded))
        .next()
        .filter(|child| child.starts_with(prefix))
      else {
        break true;
      };
      for (count, removed) in
        counting
          .cleared
          .iter_mut()
          .zip(self.cleared_kinds_at(r, renamed_sources, child))
      {
        if removed {
          *count = count.saturating_add(1);
        }
      }
      counting.after = Some(child.clone());
      counted = counted.saturating_add(1);
      if spent() {
        break false;
      }
    };
    self.rmdir_children_noted(counted);
    all
  }

  /// The modes the increment sets, a unit each.
  fn decide_modes_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    for (path, mode) in r.modes.range::<str, _>(walk.after()) {
      let incoming = Deciding::incoming_rename(r, path);
      let footprint = position::Footprint::path(path)
        .and_paths(incoming.as_slice())
        .and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        sink.of(self.merge_setmode(path, base, *mode, (r, renamed_sources)))
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The symbolic links the increment makes, a unit each.
  fn decide_symlinks_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    for (path, target) in r.symlinks.range::<str, _>(walk.after()) {
      let footprint = position::Footprint::path(path).and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        sink.of(self.merge_symlink(path, base, target, (r, renamed_sources)))
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The hard links the increment makes, a unit each; a hard link's unit reads the node it names (A-646): a path at
  /// the base or one the work makes; none when the document names a node the work does not make, or links that never
  /// reach one.
  fn decide_hardlinks_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    for (path, target) in r.hardlinks.range::<str, _>(walk.after()) {
      let node = r.link_node(target);
      let alias_dirty =
        matches!(node, Some((alias, None)) if alias != path && walk.deciding.outgoing_dirty(alias));
      let footprint = node
        .map_or(position::Footprint::path(path), |(home, _)| {
          position::Footprint::pair(path, home)
        })
        .and_dirty(walk.deciding.outgoing_dirty(path) || alias_dirty);
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        sink.of(match node {
          Some(node) => self.merge_hardlink(path, base, node, (r, renamed_sources)),
          None => Err(Green::window(path, MergeConflictClass::TypeChanged)),
        })
      });
      if walk.spent_after(path) {
        return false;
      }
    }
    true
  }

  /// The extended attributes the increment sets, a unit each, in the order it declares them.
  fn decide_xattr_sets_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    let mut at = walk.deciding.at;
    while let Some((path, name, value)) = r.xattr_sets.get(at) {
      let incoming = Deciding::incoming_rename(r, path);
      let footprint = position::Footprint::path(path)
        .and_paths(incoming.as_slice())
        .and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        sink.of(self.merge_set_xattr(path, name, base, value, (r, renamed_sources)))
      });
      if walk.spent_at(at) {
        return false;
      }
      at = at.saturating_add(1);
    }
    true
  }

  /// The extended attributes the increment removes, a unit each, in the order it declares them.
  fn decide_xattr_removes_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let (base, r) = (from.inc.base, from.r);
    let mut at = walk.deciding.at;
    while let Some((path, name)) = r.xattr_removes.get(at) {
      let incoming = Deciding::incoming_rename(r, path);
      let footprint = position::Footprint::path(path)
        .and_paths(incoming.as_slice())
        .and_dirty(walk.deciding.outgoing_dirty(path));
      let renamed_sources = &walk.deciding.renamed_sources;
      walk.units.unit(footprint, |_, sink| {
        let established = self.metadata_established(path, base, (r, renamed_sources));
        sink.of(self.merge_remove_xattr(path, name, base, established))
      });
      if walk.spent_at(at) {
        return false;
      }
      at = at.saturating_add(1);
    }
    true
  }

  /// The node-exclusive rule (§4.17.4 item 3, rules 1 and 2; A-542): a path an operation marked node-exclusive changes,
  /// a move's source among them, that changed in any dimension after the increment's base is a conflict, however
  /// disjoint the bytes and however identical the change, as FSFS's commit-time merge judges a node (`tree.c`
  /// `merge()`: a file changed on both sides fails, "even an identical replacement", and two additions are "not
  /// auto-mergeable"). The dimension verdicts have run and added their own windows; this pass refuses only what they
  /// would accept. Each path is one lookup of its last change in the change index (`latest_change`), and is judged once,
  /// a unit of its own; an op a unit of the walk.
  fn decide_node_exclusive_some(&self, from: &DecideIn<'_>, walk: &mut Walk<'_>) -> bool {
    let inc = from.inc;
    let mut at = walk.deciding.at;
    while let Some(op) = inc.doc.ops.get(at) {
      if op.is_node_exclusive() {
        self.decide_node_exclusive_op(inc, op, walk);
      }
      if walk.spent_at(at) {
        return false;
      }
      at = at.saturating_add(1);
    }
    true
  }

  /// [`Green::decide_node_exclusive_some`]'s each node-exclusive op: each path it names not judged yet, a unit.
  fn decide_node_exclusive_op(
    &self,
    inc: &Increment,
    op: &crate::ops_doc::Op,
    walk: &mut Walk<'_>,
  ) {
    for (index, class) in node_exclusive_paths(op) {
      let Some(path) = inc.doc.paths.path(index) else {
        continue;
      };
      if walk.deciding.judged.insert(path.to_owned()) {
        walk.units.unit(position::Footprint::path(path), |_, sink| {
          let changed = self.changed_after(path, inc.base);
          sink.windows(changed.then(|| Green::window(path, class)));
        });
      }
    }
  }
}
