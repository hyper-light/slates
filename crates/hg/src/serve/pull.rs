//! What a pull reads beside discovery (A-619; §4.17.3 "Pull and clone" items 1 to 3): `listkeys`'s answers, which
//! changesets a `getbundle` sends, and the phase heads and bookmarks that travel with them, each as 7.2 computes it.
//!
//! **The changesets** (7.2's `exchange._computeoutgoing` and `discovery.outgoing`): the client's common nodes the
//! served view does not hold are dropped, the null revision standing for none; the heads are the ones asked for, the
//! served view's own when none are, and one it does not hold is refused; what the client lacks is every ancestor of a
//! head that is no ancestor of a common revision, oldest first. One walk finds it: down the revisions from the newest
//! named, each marked as reached from a head, from a common revision or both, those reached from a head alone being
//! missing, until no revision reached from a head alone is left below (7.2's `missingancestors`). It keeps only the
//! revisions it has reached and not yet visited ([`Frontier`], newest first, each charged as it is first held), so it
//! costs what it visits, never the view's length. What it finds is kept as ranges of revisions ([`Ranges`], A-745: a
//! full clone's is one range, a pull's a few), never a list of every revision.
//!
//! **What the client holds** ([`held`], A-997): its common revisions and all their ancestors, which is most of a long
//! history, so it is kept as what is left out of it ([`Held`]). With `top` the newest common revision, every revision up
//! to `top` descends to a head up to `top` or, along some line of descent, to a parent up to `top` of a revision past
//! it. So what the client lacks up to `top` is exactly what those reach and no common revision does: the same walk, from
//! those instead of the heads asked. Reading every row of the history for it instead took 2.2 to 2.4 ms of a 3.8 ms
//! `getbundle` of one changeset over Mercurial's own 57,036 (Apple M5 Max, 2026-12-10); that walk is now the tests'
//! oracle. It reads each revision past `top`, so a client far behind, with more past `top` than up to it, is told from
//! those up to it instead, each visited once ([`lacked_up_to`]), and so is every client of a view that keeps no heads:
//! what a pull reads here is the shorter side of `top`, or that one side.
//!
//! **Phases** (`_getbundlephasespart`): a publishing repository sends every head public. Another sends each head in its
//! own phase, and with draft heads also the public heads among what the draft heads hold and the public ones do not
//! (`heads(only(draft, public) and public())`), so a client learns where public ends; each phase's nodes sorted.
//!
//! **Bookmarks and `listkeys`.** The `bookmarks` part carries every bookmark naming a changeset the served view holds,
//! by name, but a divergent one (an `@` before its name's end), as 7.2 lists them to a peer (`listbinbookmarks`:
//! `hasnode(v) and not isdivergent(k)`; A-690). `listkeys` answers `namespaces` with 7.2's four, `bookmarks` with each
//! such bookmark's hexadecimal node, and `phases` with the repository's stored draft roots still draft, read past the
//! served filter as 7.2 reads them, so a hidden one among them (each `1`, draft's number; A-691), and `publishing`
//! `True` on a publishing repository (`listphases`), sorted by key; any other namespace answers nothing.
//! `obsolete`'s markers, which 7.2 lists in base85 chunks, come with the markers' exchange.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use super::discovery::head_revs;
use super::{Refusal, Repository, Rev, node_list, node_of, parents_of};
use crate::bookmarks::{Bookmark, divergent};
use crate::phases::{Phase, PhaseHead};
use crate::read::to_u64;
use crate::{Admission, NODE_LEN, Node, PastAdmission, pushkey};

/// Format: the pushkey namespaces 7.2 lists (`pushkey._namespaces`), in the order `listkeys` sorts them.
pub const NAMESPACES: [&[u8]; 4] = [b"bookmarks", b"namespaces", b"obsolete", b"phases"];

/// Format: the `phases` key that tells a client the repository publishes, and its value (`listphases`).
const PUBLISHING: (&[u8], &[u8]) = (b"publishing", b"True");

/// Format: a node list's separator in `getbundle`'s `heads` and `common` (`wireprototypes.decodelist`).
const SPACE: u8 = b' ';

/// Format: a node's hexadecimal digits.
const HEX_LEN: usize = NODE_LEN * 2;

/// Format: a revision marked as reached from a head the walk started at.
const FROM_HEAD: u8 = 1;

/// Format: a revision marked as reached from a common revision.
const FROM_COMMON: u8 = 1 << 1;

/// Revisions as ascending, disjoint ranges, none adjacent to the next (A-745, §4.17.1 "A fetch's answer" rule 1): the
/// changesets a fetch sends, held in the request as a few ranges whatever the history's length.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ranges(Vec<core::ops::Range<Rev>>);

impl Ranges {
  /// How many revisions the ranges hold.
  pub fn len(&self) -> u64 {
    self.0.iter().fold(0_u64, |total, range| {
      total.saturating_add(u64::from(range.end.saturating_sub(range.start)))
    })
  }

  /// Whether they hold none.
  pub fn is_empty(&self) -> bool {
    self.0.is_empty()
  }

  /// Whether they hold `rev`.
  pub fn contains(&self, rev: Rev) -> bool {
    let at = self.0.partition_point(|range| range.end <= rev);
    self.0.get(at).is_some_and(|range| range.start <= rev)
  }

  /// The first revision they hold at or after `rev`.
  pub fn next_from(&self, rev: Rev) -> Option<Rev> {
    let at = self.0.partition_point(|range| range.end <= rev);
    self.0.get(at).map(|range| range.start.max(rev))
  }

  /// Every revision they hold, ascending.
  pub fn iter(&self) -> impl Iterator<Item = Rev> + '_ {
    self.0.iter().flat_map(Clone::clone)
  }

  /// Every revision below `count`.
  fn all(count: Rev) -> Ranges {
    core::iter::once(0..count).collect()
  }

  /// The revisions only a head reaches from `frontier` down, a range's room charged to `admission` where one starts.
  fn missing_below(
    mut frontier: Frontier,
    repo: &impl Repository,
    admission: &mut Admission,
  ) -> Result<Ranges, Refusal> {
    let mut ranges: Vec<core::ops::Range<Rev>> = Vec::new();
    while let Some(rev) = frontier.next_missing(repo, admission)? {
      push_below(&mut ranges, rev, admission)?;
    }
    ranges.reverse();
    Ok(Ranges(ranges))
  }
}

/// Adds `rev`, below every revision of `ranges`, to them, newest first: the last one grown where `rev` is next to it,
/// else one begun, its room charged to `admission`.
fn push_below(
  ranges: &mut Vec<core::ops::Range<Rev>>,
  rev: Rev,
  admission: &mut Admission,
) -> Result<(), PastAdmission> {
  match ranges.last_mut() {
    Some(last) if last.start == rev.saturating_add(1) => last.start = rev,
    _ => {
      admission.charge_items::<core::ops::Range<Rev>>(1)?;
      ranges.push(rev..rev.saturating_add(1));
    }
  }
  Ok(())
}

impl FromIterator<core::ops::Range<Rev>> for Ranges {
  /// Ranges from ascending, disjoint ones, as a caller that knows them gives them.
  fn from_iter<I: IntoIterator<Item = core::ops::Range<Rev>>>(ranges: I) -> Self {
    Ranges(
      ranges
        .into_iter()
        .filter(|range| !range.is_empty())
        .collect(),
    )
  }
}

/// What a `getbundle` sends: its heads, the client's common revisions, and the changesets the client lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
  /// The heads asked for, or the served view's heads when none were, oldest first.
  pub heads: Vec<Rev>,
  /// The client's common nodes the served view holds, oldest first; none stands for the null revision.
  pub common: Vec<Rev>,
  /// The changesets the client lacks: every ancestor of a head (the head too) that is no ancestor of a common
  /// revision, as ranges (A-745).
  pub missing: Ranges,
}

/// Appends `listkeys`'s answer for `namespace` (`wireprotov1server.listkeys`: the namespace's keys sorted, encoded as
/// pushkey's `listkeys` lines).
pub fn listkeys(
  repo: &impl Repository,
  namespace: &[u8],
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let draft = Phase::Draft.number().to_string();
  let mut hexes = Vec::new();
  let mut names: Vec<&[u8]> = Vec::new();
  match namespace {
    b"namespaces" => names.extend(NAMESPACES),
    b"bookmarks" => {
      let marks = bookmark_entries(repo, admission)?;
      hex_nodes(
        marks.iter().filter_map(|mark| mark.node),
        admission,
        &mut hexes,
      )?;
      names.extend(marks.iter().map(|mark| mark.name));
    }
    b"phases" => hex_nodes(
      draft_roots(repo, admission)?.into_iter(),
      admission,
      &mut hexes,
    )?,
    _ => {}
  }
  let (digits, _) = hexes.as_chunks::<HEX_LEN>();
  let mut entries: Vec<(&[u8], &[u8])> = Vec::new();
  admission.charge_items::<(&[u8], &[u8])>(names.len().max(digits.len()).saturating_add(1))?;
  match namespace {
    b"namespaces" => entries.extend(names.iter().map(|name| (*name, &b""[..]))),
    b"bookmarks" => entries.extend(names.iter().copied().zip(digits.iter().map(|hex| &hex[..]))),
    b"phases" => {
      entries.extend(digits.iter().map(|hex| (&hex[..], draft.as_bytes())));
      if repo.publishing() {
        entries.push(PUBLISHING);
      }
      entries.sort_unstable();
    }
    _ => {}
  }
  pushkey::encode_listkeys(&entries, out).map_err(|_| Refusal::Unencodable {
    what: "a listkeys key or value holding a tab or a line end",
  })
}

/// Writes each node's 40 hexadecimal digits one after another into `hexes`, charged first.
fn hex_nodes(
  nodes: impl Iterator<Item = Node> + Clone,
  admission: &mut Admission,
  hexes: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let len = nodes
    .clone()
    .count()
    .saturating_mul(NODE_LEN.saturating_mul(2));
  admission.charge(to_u64(len))?;
  hexes.reserve_exact(len);
  for node in nodes {
    pushkey::encode_hex(&node, hexes);
  }
  Ok(())
}

/// The repository's stored draft roots still draft, sorted, each once ([`Repository::draft_roots`]: 7.2's
/// `listphases`, a hidden one among them; A-691), charged first.
fn draft_roots(repo: &impl Repository, admission: &mut Admission) -> Result<Vec<Node>, Refusal> {
  admission.charge_items::<Node>(repo.draft_roots().count())?;
  let mut roots: Vec<Node> = repo.draft_roots().collect();
  roots.sort_unstable();
  roots.dedup();
  Ok(roots)
}

/// Every bookmark naming a changeset the served view holds, but a divergent one, sorted by name (`listbinbookmarks`:
/// `hasnode(v) and not isdivergent(k)`), as the `bookmarks` part carries them and `listkeys` lists them.
pub fn bookmark_entries<'r>(
  repo: &'r impl Repository,
  admission: &mut Admission,
) -> Result<Vec<Bookmark<'r>>, Refusal> {
  let held = || {
    repo
      .bookmarks()
      .filter(|(name, node)| !divergent(name) && repo.rev(node).is_some())
  };
  admission.charge_items::<Bookmark<'_>>(held().count())?;
  let mut marks: Vec<Bookmark<'r>> = held()
    .map(|(name, node)| Bookmark {
      name,
      node: Some(node),
    })
    .collect();
  marks.sort_unstable_by(|left, right| left.name.cmp(right.name));
  Ok(marks)
}

/// `getbundle`'s choice of changesets for its space-separated `heads` and `common` node lists (7.2's
/// `_computeoutgoing`).
pub fn outgoing(
  repo: &impl Repository,
  heads: &[u8],
  common: &[u8],
  admission: &mut Admission,
) -> Result<Outgoing, Refusal> {
  let asked = node_list(heads, SPACE, admission)?;
  let heads = if asked.is_empty() {
    head_revs(repo, admission)?
  } else {
    admission.charge_items::<Rev>(asked.len())?;
    let mut revs = Vec::with_capacity(asked.len());
    for node in &asked {
      revs.push(repo.rev(node).ok_or(Refusal::UnknownNode { node: *node })?);
    }
    revs.sort_unstable();
    revs.dedup();
    revs
  };
  let named = node_list(common, SPACE, admission)?;
  admission.charge_items::<Rev>(named.len())?;
  let mut common: Vec<Rev> = named.iter().filter_map(|node| repo.rev(node)).collect();
  common.sort_unstable();
  common.dedup();
  // A clone of every head: everything, nothing walked.
  let missing = if common.is_empty() && (asked.is_empty() || are_every_head(repo, &heads)) {
    Ranges::all(repo.count())
  } else {
    missing(repo, &heads, &common, admission)?
  };
  Ok(Outgoing {
    heads,
    common,
    missing,
  })
}

/// The ancestors of `heads` (themselves included) that are no ancestor of `common`, oldest first: one walk down from
/// the newest revision named, stopping once no revision reached from a head alone is left below ([`Frontier`]).
pub fn missing(
  repo: &impl Repository,
  heads: &[Rev],
  common: &[Rev],
  admission: &mut Admission,
) -> Result<Ranges, Refusal> {
  if let Some(top) = heads.iter().chain(common).copied().max()
    && top >= repo.count()
  {
    return Err(Refusal::Graph { rev: top });
  }
  let mut frontier = Frontier::default();
  for (revs, mark) in [(heads, FROM_HEAD), (common, FROM_COMMON)] {
    for rev in revs {
      frontier.reach(*rev, mark, admission)?;
    }
  }
  Ranges::missing_below(frontier, repo, admission)
}

/// Whether `heads`, oldest first, are every topological head of a view that keeps them, so every revision is an ancestor
/// of one.
fn are_every_head(repo: &impl Repository, heads: &[Rev]) -> bool {
  repo
    .maintained_topological_heads()
    .is_some_and(|every| every == heads)
}

/// The revisions a walk down the graph has reached and not yet visited, each with what reached it (A-997): taken newest
/// first, so a revision is taken once, after everything that can reach it. Each entry past the most it has held is
/// charged before it is made.
#[derive(Debug, Default)]
struct Frontier {
  /// What reached each revision: [`FROM_HEAD`], [`FROM_COMMON`] or both.
  reached: BTreeMap<Rev, u8>,
  /// How many of them a head alone reached: at none, everything below is the client's or nobody's.
  from_heads_alone: u64,
  /// The entries charged: the most held at once.
  charged: usize,
}

impl Frontier {
  /// Whether `mark` says a head reached the revision and no common revision did.
  fn is_heads_alone(mark: u8) -> bool {
    mark & FROM_HEAD != 0 && mark & FROM_COMMON == 0
  }

  /// Marks `rev` as reached by `mark`.
  fn reach(&mut self, rev: Rev, mark: u8, admission: &mut Admission) -> Result<(), PastAdmission> {
    let held = self.reached.len();
    let (before, now) = match self.reached.entry(rev) {
      Entry::Occupied(mut entry) => {
        let before = *entry.get();
        *entry.get_mut() |= mark;
        (Self::is_heads_alone(before), *entry.get())
      }
      Entry::Vacant(entry) => {
        if held >= self.charged {
          admission.charge_items::<(Rev, u8)>(1)?;
          self.charged = held.saturating_add(1);
        }
        entry.insert(mark);
        (false, mark)
      }
    };
    match (before, Self::is_heads_alone(now)) {
      (false, true) => self.from_heads_alone = self.from_heads_alone.saturating_add(1),
      (true, false) => self.from_heads_alone = self.from_heads_alone.saturating_sub(1),
      _ => {}
    }
    Ok(())
  }

  /// Takes `rev`, at or past every revision held, where it was reached.
  fn take(&mut self, rev: Rev) -> bool {
    self
      .reached
      .last_key_value()
      .is_some_and(|(next, _)| *next == rev)
      && self.reached.pop_last().is_some()
  }

  /// The next revision down a head alone reaches, its parents reached in turn; none once no such revision is left. A
  /// revision past the view, or a parent not before its child, is refused as the graph's fault.
  fn next_missing(
    &mut self,
    repo: &impl Repository,
    admission: &mut Admission,
  ) -> Result<Option<Rev>, Refusal> {
    while self.from_heads_alone > 0 {
      let Some((rev, mark)) = self.reached.pop_last() else {
        break;
      };
      let alone = Self::is_heads_alone(mark);
      let onward = if alone { FROM_HEAD } else { FROM_COMMON };
      for parent in parents_of(repo, rev)?.into_iter().flatten() {
        self.reach(parent, onward, admission)?;
      }
      if alone {
        self.from_heads_alone = self.from_heads_alone.saturating_sub(1);
        return Ok(Some(rev));
      }
    }
    Ok(None)
  }
}

/// The changesets a pull's client holds (module docs): its common revisions and all their ancestors, kept as what it
/// lacks of the revisions up to its newest, so a pull over a long history holds and charges only what is new.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
  /// The newest revision it holds; none where it holds nothing.
  top: Option<Rev>,
  /// The revisions up to `top` it lacks.
  lacked: Ranges,
}

impl Held {
  /// Whether the client holds nothing: it clones.
  pub fn is_empty(&self) -> bool {
    self.top.is_none()
  }

  /// Whether the client holds `rev`.
  pub fn contains(&self, rev: Rev) -> bool {
    self.top.is_some_and(|top| rev <= top) && !self.lacked.contains(rev)
  }
}

/// What a client whose common revisions are `common` holds of the view (module docs): from the heads the view keeps
/// ([`Repository::maintained_topological_heads`]) and the revisions past the client's newest, where those are the fewer;
/// else from the revisions up to it. A view that filters changesets out keeps no heads, since a parent may be a head
/// there only because its child is left out.
pub fn held(
  repo: &impl Repository,
  common: &[Rev],
  admission: &mut Admission,
) -> Result<Held, Refusal> {
  let Some(top) = common.iter().copied().max() else {
    return Ok(Held::default());
  };
  if top >= repo.count() {
    return Err(Refusal::Graph { rev: top });
  }
  let heads = repo.maintained_topological_heads();
  if heads.is_some() {
    count_pull(|counts| &mut counts.new_only_held_calls);
  }
  let past_top = repo.count().saturating_sub(top);
  let lacked = match heads.filter(|_| past_top <= top) {
    Some(heads) => lacked_below_heads(repo, heads, (top, common), admission)?,
    None => lacked_up_to(repo, (top, common), admission)?,
  };
  Ok(Held {
    top: Some(top),
    lacked,
  })
}

/// What a client of `common` lacks of the revisions up to `top`, its newest, each of them visited, newest first: one not
/// reached from a common revision by its turn never is, since what would reach it comes after it. Only what the client
/// holds is read.
fn lacked_up_to(
  repo: &impl Repository,
  (top, common): (Rev, &[Rev]),
  admission: &mut Admission,
) -> Result<Ranges, Refusal> {
  let mut frontier = Frontier::default();
  for rev in common {
    frontier.reach(*rev, FROM_COMMON, admission)?;
  }
  let mut lacked = Vec::new();
  for rev in (0..=top).rev() {
    if !frontier.take(rev) {
      push_below(&mut lacked, rev, admission)?;
      continue;
    }
    for parent in parents_of(repo, rev)?.into_iter().flatten() {
      frontier.reach(parent, FROM_COMMON, admission)?;
    }
  }
  lacked.reverse();
  Ok(Ranges(lacked))
}

/// What a client of `common` lacks of the revisions up to `top`, its newest, from `heads`, the view's own (module docs):
/// what those up to `top`, and the parents up to it of each revision past it, reach and no common revision does.
fn lacked_below_heads(
  repo: &impl Repository,
  heads: Vec<Rev>,
  (top, common): (Rev, &[Rev]),
  admission: &mut Admission,
) -> Result<Ranges, Refusal> {
  admission.charge_items::<Rev>(heads.len())?;
  let mut frontier = Frontier::default();
  for head in heads.into_iter().filter(|head| *head <= top) {
    frontier.reach(head, FROM_HEAD, admission)?;
  }
  for past in top.saturating_add(1)..repo.count() {
    for parent in parents_of(repo, past)?.into_iter().flatten() {
      if parent <= top {
        frontier.reach(parent, FROM_HEAD, admission)?;
      }
    }
  }
  for rev in common {
    frontier.reach(*rev, FROM_COMMON, admission)?;
  }
  Ranges::missing_below(frontier, repo, admission)
}

/// What this thread's pulls were spared since the last [`take_pull_counts`]: the fast paths' non-vacuity counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PullCounts {
  /// Pulls over a view that keeps its heads, whose held set was made from the shorter side of the client's newest common
  /// revision, no walk of the history ([`held`]).
  pub new_only_held_calls: u64,
  /// Missing changesets whose files were found in the lines their manifests' stored deltas wrote, no manifest rebuilt
  /// (`super::getbundle`'s walk).
  pub manifest_delta_hits: u64,
}

std::thread_local! {
  /// This thread's [`PullCounts`].
  static PULL_COUNTS: core::cell::Cell<PullCounts> = const {
    core::cell::Cell::new(PullCounts {
      new_only_held_calls: 0,
      manifest_delta_hits: 0,
    })
  };
}

/// Adds one to the count `which` names.
pub(crate) fn count_pull(which: impl FnOnce(&mut PullCounts) -> &mut u64) {
  PULL_COUNTS.with(|counts| {
    let mut now = counts.get();
    let count = which(&mut now);
    *count = count.saturating_add(1);
    counts.set(now);
  });
}

/// This thread's pull counts since the last call, begun again at zero.
pub fn take_pull_counts() -> PullCounts {
  PULL_COUNTS.with(|counts| counts.replace(PullCounts::default()))
}

/// The `phase-heads` part's entries for a `getbundle` of `heads` (7.2's `_getbundlephasespart`): every head public
/// on a publishing repository; otherwise each head in its phase, and with draft heads the public heads of what the
/// draft heads hold and the public heads do not; each phase's nodes sorted, public first.
pub fn phase_heads(
  repo: &impl Repository,
  heads: &[Rev],
  admission: &mut Admission,
) -> Result<Vec<PhaseHead>, Refusal> {
  let mut public: Vec<Rev> = Vec::new();
  let mut draft: Vec<Rev> = Vec::new();
  for head in heads {
    if repo.publishing() || repo.phase(*head) == Phase::Public {
      public.push(*head);
    } else {
      draft.push(*head);
    }
  }
  if !draft.is_empty() {
    let only = missing(repo, &draft, &public, admission)?;
    admission.charge_items::<(Rev, bool)>(usize::try_from(only.len()).unwrap_or(usize::MAX))?;
    let held: Vec<Rev> = only
      .iter()
      .filter(|rev| repo.phase(*rev) == Phase::Public)
      .collect();
    let mut parent_of_held = vec![false; held.len()];
    for rev in &held {
      for parent in parents_of(repo, *rev)?.into_iter().flatten() {
        if let Ok(at) = held.binary_search(&parent)
          && let Some(slot) = parent_of_held.get_mut(at)
        {
          *slot = true;
        }
      }
    }
    public.extend(
      held
        .iter()
        .zip(&parent_of_held)
        .filter(|(_, parent)| !**parent)
        .map(|(rev, _)| *rev),
    );
  }
  let mut entries = Vec::new();
  for (phase, revs) in [(Phase::Public, public), (Phase::Draft, draft)] {
    let mut nodes = Vec::with_capacity(revs.len());
    for rev in revs {
      nodes.push(node_of(repo, rev)?);
    }
    nodes.sort_unstable();
    nodes.dedup();
    admission.charge_items::<PhaseHead>(nodes.len())?;
    entries.extend(nodes.into_iter().map(|node| PhaseHead { phase, node }));
  }
  Ok(entries)
}

#[cfg(test)]
mod held_tests {
  use core::cell::Cell;
  use std::collections::BTreeSet;

  use slates_vcs::ContentStore;

  use super::super::discovery::walked_head_revs;
  use super::super::getbundle::common_ancestors;
  use super::super::indexed::{Indexed, State};
  use super::super::tests::{TEST_LINE, joined, room};
  use super::{Held, Ranges, Refusal, Repository, Rev, held, missing, outgoing, take_pull_counts};
  use crate::index::{HgIndex, NewChangeset};
  use crate::phases::{Phase, PhaseHead};
  use crate::render::StepCopy;
  use crate::{Admission, NULL_NODE, Node, node};

  /// Shape: the histories drawn, each read whole and filtered.
  const HISTORIES: usize = 150;

  /// Shape: the most changesets of one history: enough for several branches, merges and roots at once.
  const MOST_CHANGESETS: usize = 24;

  /// Shape: the generator's seed (SplitMix64), fixed so a failing history is made again.
  const SEED: u64 = 0x5eed_0997;

  /// A fixed-seed generator.
  struct Draw(u64);

  impl Draw {
    /// The next value below `most`.
    fn below(&mut self, most: usize) -> usize {
      self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
      let mut mixed = self.0;
      mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
      mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
      usize::try_from((mixed ^ (mixed >> 31)) % u64::try_from(most.max(1)).unwrap()).unwrap()
    }

    /// `count` of the revisions below `of`, sorted, each once.
    fn revs(&mut self, count: usize, of: Rev) -> Vec<Rev> {
      let of = usize::try_from(of).unwrap();
      let drawn: BTreeSet<Rev> = (0..if of == 0 { 0 } else { count })
        .map(|_| Rev::try_from(self.below(of)).unwrap())
        .collect();
      drawn.into_iter().collect()
    }

    /// The parents of the next changeset after `nodes`: none once in seven, two of them once in four, else one, the
    /// last half the time.
    fn parents(&mut self, nodes: &[Node]) -> [Node; 2] {
      if nodes.is_empty() || self.below(7) == 0 {
        return [NULL_NODE; 2];
      }
      let first = if self.below(2) == 0 {
        nodes.len() - 1
      } else {
        self.below(nodes.len())
      };
      let second = self.below(nodes.len());
      let merged = self.below(4) == 0 && second != first;
      [nodes[first], if merged { nodes[second] } else { NULL_NODE }]
    }
  }

  /// An index of a drawn history, and its nodes in order.
  fn drawn_history(draw: &mut Draw, store: &mut ContentStore) -> (HgIndex, Vec<Node>) {
    let mut index = HgIndex::new();
    let mut nodes: Vec<Node> = Vec::new();
    for revision in 0..1 + draw.below(MOST_CHANGESETS) {
      let [p1, p2] = draw.parents(&nodes);
      let text = format!(
        "{}\nada\n{revision} 0\n\nchangeset {revision}",
        "0".repeat(40)
      );
      let drawn = node::compute(&p1, &p2, text.as_bytes()).unwrap();
      let changeset = NewChangeset {
        node: drawn,
        p1,
        p2,
        flags: 0,
        len: u64::try_from(text.len()).unwrap(),
        text: store.put_object(text.as_bytes()).unwrap(),
        manifest: NULL_NODE,
        closed: false,
        branch: b"default",
      };
      index.append_changesets(store, &[changeset]).unwrap();
      nodes.push(drawn);
    }
    (index, nodes)
  }

  /// What the revisions `common` descend from, themselves too, by following every parent: the oracle, sharing nothing
  /// with either walk.
  fn followed(view: &impl Repository, common: &[Rev]) -> BTreeSet<Rev> {
    let mut seen = BTreeSet::new();
    let mut next: Vec<Rev> = common.to_vec();
    while let Some(rev) = next.pop() {
      if seen.insert(rev) {
        next.extend(view.parents(rev).into_iter().flatten());
      }
    }
    seen
  }

  /// What the histories drawn covered: each must have been met for the test to mean anything.
  #[derive(Debug, Default)]
  struct Met {
    merges: usize,
    later_roots: usize,
    filtered: usize,
    exposed_heads: usize,
    lacked_below_top: usize,
  }

  impl Met {
    /// Notes what `view`, whose changelog holds `whole` changesets, shows.
    fn note(&mut self, view: &Indexed<'_>, index: &HgIndex, whole: usize) {
      let parents = |rev: Rev| view.parents(rev).into_iter().flatten().count();
      self.merges += (0..view.count()).filter(|rev| parents(*rev) == 2).count();
      self.later_roots += (1..view.count()).filter(|rev| parents(*rev) == 0).count();
      if usize::try_from(view.count()).unwrap() < whole {
        self.filtered += 1;
        let kept: BTreeSet<Rev> = index.topological_head_revs().into_iter().collect();
        let own = walked_head_revs(view, &mut room()).unwrap();
        self.exposed_heads += own.iter().filter(|head| !kept.contains(head)).count();
      }
    }

    /// Whether every shape was met.
    fn all(&self) -> bool {
      [
        self.merges,
        self.later_roots,
        self.filtered,
        self.exposed_heads,
        self.lacked_below_top,
      ]
      .iter()
      .all(|met| *met > 0)
    }
  }

  /// What a client of `common` holds of `view`, held for every revision to the oracle and to the walk of the whole
  /// history it replaced: how many revisions below its newest it lacks. The fast path is counted where the view keeps
  /// its heads (`kept`) and the client holds something, and only there.
  fn assert_held_as_walked(view: &Indexed<'_>, common: &[Rev], kept: bool) -> usize {
    let _ = take_pull_counts();
    let client = held(view, common, &mut room()).unwrap();
    assert_eq!(
      take_pull_counts().new_only_held_calls,
      u64::from(kept && !common.is_empty())
    );
    let oracle = followed(view, common);
    let walked = common_ancestors(view, common, &mut room()).unwrap();
    for rev in 0..=view.count() {
      let expected = oracle.contains(&rev);
      assert_eq!(client.contains(rev), expected, "{rev} of {common:?}");
      assert_eq!(walked.contains(rev), expected, "the full walk: {rev}");
    }
    common.iter().max().map_or(0, |top| {
      (0..*top).filter(|rev| !oracle.contains(rev)).count()
    })
  }

  /// `getbundle`'s choice for a client of `common` asking for every head, unnamed and named, and for `some` revisions
  /// where there are any, is what following every parent finds.
  fn assert_outgoing_as_followed(view: &Indexed<'_>, common: &[Rev], some: &[Rev]) {
    let nodes = |revs: &[Rev]| joined(revs.iter().map(|rev| view.node(*rev).unwrap()));
    let every = super::head_revs(view, &mut room()).unwrap();
    let client = followed(view, common);
    let named = (!some.is_empty()).then(|| (nodes(some), some));
    let all = [(Vec::new(), &every[..]), (nodes(&every), &every[..])];
    for (asked, heads) in all.into_iter().chain(named) {
      let sent = outgoing(view, &asked, &nodes(common), &mut room()).unwrap();
      let expected: Vec<Rev> = followed(view, heads).difference(&client).copied().collect();
      assert_eq!(sent.missing.iter().collect::<Vec<_>>(), expected);
    }
  }

  /// One view of a drawn history, its `roots` secret, read by clients that hold nothing, its first revision, its last,
  /// and draws of its revisions.
  fn check_view(
    draw: &mut Draw,
    (index, store): (&HgIndex, &ContentStore),
    (roots, whole): (&[PhaseHead], usize),
    met: &mut Met,
  ) {
    let state = State {
      roots,
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    let copy = StepCopy::unlearned(u64::MAX, TEST_LINE);
    let view = Indexed::new(index, store, state, (copy, &mut room())).unwrap();
    met.note(&view, index, whole);
    let kept = usize::try_from(view.count()).unwrap() == whole;
    let last = view.count().checked_sub(1);
    let mut clients = vec![Vec::new()];
    clients.extend(last.map(|last| vec![last]));
    clients.extend(last.map(|_| vec![0]));
    clients.extend((1..4).map(|count| draw.revs(count, view.count())));
    for common in clients {
      met.lacked_below_top += assert_held_as_walked(&view, &common, kept);
      let some = draw.revs(2, view.count());
      assert_outgoing_as_followed(&view, &common, &some);
    }
  }

  /// A-997. Do: draw histories of roots, lines, branches and merges; read each whole, and with some of its changesets
  /// secret, so a public parent is a head of the view that the index does not keep as one; for clients holding nothing,
  /// the first revision, the last, and draws of several, ask what each holds and what it is sent. Expect: revision for
  /// revision, exactly what following every parent finds, and what the walk of the whole history found; the fast path
  /// taken on every unfiltered view whose client holds something, never on a filtered one; and every shape met.
  #[test]
  fn hg_pull_new_only_held_matches_full_walk_oracle_on_random_unfiltered_and_filtered_dags() {
    let mut draw = Draw(SEED);
    let mut store = ContentStore::new(64 * 1024 * 1024, 16 * 1024).unwrap();
    let mut met = Met::default();
    for _ in 0..HISTORIES {
      let (index, nodes) = drawn_history(&mut draw, &mut store);
      let secret: Vec<PhaseHead> = draw
        .revs(2, Rev::try_from(nodes.len()).unwrap())
        .into_iter()
        .map(|rev| PhaseHead {
          phase: Phase::Secret,
          node: nodes[usize::try_from(rev).unwrap()],
        })
        .collect();
      for roots in [&[][..], &secret[..]] {
        check_view(&mut draw, (&index, &store), (roots, nodes.len()), &mut met);
      }
    }
    assert!(met.all(), "a shape was never drawn: {met:?}");
  }

  /// A line of `len` changesets that keeps its one head, or as a filtered view none, and counts the rows read of it.
  struct Line {
    len: Rev,
    filtered: bool,
    rows: Cell<u64>,
  }

  impl Line {
    fn of(len: Rev) -> Line {
      Line {
        len,
        filtered: false,
        rows: Cell::new(0),
      }
    }
  }

  impl Repository for Line {
    fn markers(&self) -> impl Iterator<Item = crate::obsmarkers::Marker<'_>> {
      core::iter::empty()
    }
    fn count(&self) -> Rev {
      self.len
    }
    fn node(&self, rev: Rev) -> Option<Node> {
      (rev < self.len).then_some(NULL_NODE)
    }
    fn rev(&self, _node: &Node) -> Option<Rev> {
      None
    }
    fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
      self.rows.set(self.rows.get() + 1);
      [rev.checked_sub(1), None]
    }
    fn branch(&self, _rev: Rev) -> &[u8] {
      b"default"
    }
    fn closes(&self, _rev: Rev) -> bool {
      false
    }
    fn maintained_topological_heads(&self) -> Option<Vec<Rev>> {
      (!self.filtered).then(|| self.len.checked_sub(1).into_iter().collect())
    }
    fn phase(&self, _rev: Rev) -> Phase {
      Phase::Public
    }
    fn publishing(&self) -> bool {
      true
    }
    fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
      core::iter::empty()
    }
    fn draft_roots(&self) -> impl Iterator<Item = Node> {
      core::iter::empty()
    }
    fn tags_file(&self, _rev: Rev, _room: &mut Admission) -> Result<Option<Node>, Refusal> {
      Ok(None)
    }
  }

  /// The rows read and the bytes charged to find what a client one changeset behind a line of `len` holds and lacks.
  fn one_behind(len: Rev) -> (u64, u64) {
    let line = Line::of(len);
    let (tip, common) = (len - 1, [len - 2]);
    let mut admission = room();
    let client: Held = held(&line, &common, &mut admission).unwrap();
    assert!(client.contains(0) && client.contains(len - 2) && !client.contains(tip));
    let sent: Ranges = missing(&line, &[tip], &common, &mut admission).unwrap();
    assert_eq!(sent.iter().collect::<Vec<_>>(), [tip]);
    (line.rows.get(), u64::MAX - admission.left())
  }

  /// A-997. Do: find what a client one changeset behind holds and lacks, over lines of a hundred and of a million
  /// changesets. Expect: as many rows read and as many bytes charged over one as over the other, so a pull costs what
  /// it sends, whatever the history (a byte and a row for each revision of it before).
  #[test]
  fn a_pull_of_one_changeset_reads_and_charges_the_same_however_long_the_history() {
    assert_eq!(one_behind(100), one_behind(1_000_000));
  }

  /// A-997. Do: find what a client of a line's second changeset holds, over lines of a hundred and of a million; and what
  /// one of each changeset of a line of fifty holds, over a view that keeps its heads and one that filters changesets out
  /// and keeps none. Expect: two rows read and as many bytes charged however much lies past the client; and never more
  /// rows than the client holds, nor, where the view keeps its heads, than one past the half of the line.
  #[test]
  fn a_client_far_behind_or_of_a_filtered_view_costs_no_more_than_what_it_holds() {
    let far_behind = |len: Rev| {
      let line = Line::of(len);
      let mut admission = room();
      let client = held(&line, &[1], &mut admission).unwrap();
      assert!(client.contains(0) && client.contains(1) && !client.contains(2));
      (line.rows.get(), u64::MAX - admission.left())
    };
    assert_eq!(far_behind(100).0, 2);
    assert_eq!(far_behind(100), far_behind(1_000_000));
    for (top, filtered) in (0..50).flat_map(|top| [(top, false), (top, true)]) {
      let line = Line {
        filtered,
        ..Line::of(50)
      };
      let client = held(&line, &[top], &mut room()).unwrap();
      assert!((0..50).all(|rev| client.contains(rev) == (rev <= top)));
      let most = if filtered { top + 1 } else { (top + 1).min(26) };
      assert!(
        line.rows.get() <= u64::from(most),
        "{} rows for {top}, filtered: {filtered}",
        line.rows.get()
      );
    }
  }

  /// A-997. Do: ask for the ancestors of a revision past the view, for a client of a revision past it. Expect: each
  /// refused as the graph's fault, naming it.
  #[test]
  fn a_revision_past_the_view_is_refused_as_the_graphs_fault() {
    let line = Line::of(3);
    let past = Err(Refusal::Graph { rev: 3 });
    assert_eq!(missing(&line, &[3], &[], &mut room()), past);
    assert_eq!(missing(&line, &[], &[3], &mut room()), past);
    assert_eq!(
      held(&line, &[3], &mut room()).map(|_| ()),
      Err(Refusal::Graph { rev: 3 })
    );
  }
}
