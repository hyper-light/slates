//! A set of object positions (A-614; §4.17.2 "The repository in git's terms", item 3: "kept per green as a compressed
//! bitmap over the repository's object positions"). Positions are given in arrival order, so the objects one push brings
//! new to the repository are one run, and a green's reached set is a few runs however many objects it holds. A set is
//! kept in whichever of three forms costs least, as Roaring keeps each container [A: Lemire, Ssi-Yan-Kai and Kaser,
//! "Consistently faster and smaller compressed bitmaps with Roaring", Software: Practice and Experience 46, 2016]: runs
//! `[start, end)`, 16 bytes a run; a sorted list, 8 bytes a position; or a bit for each position across the set's span,
//! 8 bytes a 64 of them. So a set never costs more than 8 bytes a position, the per-object handle it replaced (A-745 item
//! 4: a shallow clone's plan of a tip's tree, its objects brought by many pushes, had cost a run, 16 bytes, an object),
//! and one push's objects stay one run. A position is below `u64::MAX`, which the repository never gives.
//!
//! The form is chosen when a set is made whole (`of`, `from_runs`, a union, an intersection, a difference): each costs
//! one pass over the runs it holds, and a bit table's a pass over its words, never its positions: a union, an
//! intersection or a difference with a table on either side is taken a word at a time, and a table's runs, counts and
//! bounds are read with a word's own counts (gate r870, main 01a20182 2026-11-24: a clone of git/git spent about 100 s
//! before its first pack byte deriving 1,027 refs' sets, its set work position by position through iterator chains). An insert keeps the set's form (a walk inserts an object at a time and is never made
//! to convert), but for a bit table it would grow past what the list form costs, where it becomes the list. Two sets are
//! equal when they hold the same positions, whatever their forms; a set is encoded as its runs (`run_pairs`), so what
//! is kept as content is the same whatever form a set was in.
//!
//! It is the crate's, not the store's: the negotiation's answer and the pack's plan carry the objects they send as
//! positions too (A-745), and the negotiation names no store.

use std::borrow::Cow;

/// A set made a position at a time, the positions given ascending, each once (a part's record made a placed entry a
/// unit, the encode keep's slice; CLAUDE.md §3): its runs and its list kept as they grow, each push O(1), so the set is
/// taken in whichever of the two costs less with no pass over its positions ([`Ascending::finish`]). The bit table is
/// not offered: choosing it is a pass over the span, and the cheaper of runs and list never costs more than eight bytes
/// a position (module docs).
#[derive(Clone, Debug, Default)]
pub struct Ascending {
  runs: Vec<(u64, u64)>,
  list: Vec<u64>,
}

impl Ascending {
  /// Adds `position`, past every position added before; one at or before the last is passed over, so the set stays
  /// ascending and each position once.
  pub fn push(&mut self, position: u64) {
    if self.list.last().is_some_and(|last| position <= *last) {
      return;
    }
    self.list.push(position);
    match self.runs.last_mut() {
      Some((_, end)) if *end == position => *end = position.saturating_add(1),
      _ => self.runs.push((position, position.saturating_add(1))),
    }
  }

  /// The runs the positions make.
  pub fn runs(&self) -> usize {
    self.runs.len()
  }

  /// The set, in the cheaper of its runs and its list (runs where they tie, as [`Positions::of`] settles them).
  pub fn finish(self) -> Positions {
    let runs = RUN_BYTES.saturating_mul(crate::to_u64(self.runs.len()));
    let list = WORD_BYTES.saturating_mul(crate::to_u64(self.list.len()));
    let form = if runs <= list {
      Form::Runs(self.runs)
    } else {
      Form::List(self.list)
    };
    Positions { form }
  }
}

/// A set of positions in its cheapest form (module docs).
#[derive(Clone, Debug, Default)]
pub struct Positions {
  form: Form,
}

/// The three forms a set is kept in (module docs).
#[derive(Clone, Debug)]
enum Form {
  /// Runs `[start, end)`, ascending, never touching or overlapping.
  Runs(Vec<(u64, u64)>),
  /// Positions, ascending, each once.
  List(Vec<u64>),
  /// A bit for each position from `start` (a word's first position), a word for each 64.
  Bits { start: u64, words: Vec<u64> },
}

impl Default for Form {
  fn default() -> Form {
    Form::Runs(Vec::new())
  }
}

/// Measurements [`Positions::settle`] uses to choose the cheapest representation and trim a live
/// bit table in place.
struct SettleStats {
  /// Contiguous runs `[start, end)` in the set.
  runs: u64,
  /// Distinct positions in the set.
  count: u64,
  /// Lowest position in the set.
  first: u64,
  /// Highest position in the set.
  last: u64,
  /// Live word bounds `(first_word, last_word_excl)` when already stored as [`Form::Bits`].
  bits_trim: Option<(usize, usize)>,
}

/// Format: the positions one word of a bit table holds.
const WORD_BITS: u64 = u64::BITS as u64;
/// Format: the bytes a run costs: its two positions.
const RUN_BYTES: u64 = 16;
/// Format: the bytes a listed position, or a word of a bit table, costs.
const WORD_BYTES: u64 = 8;

impl PartialEq for Positions {
  fn eq(&self, other: &Positions) -> bool {
    match (&self.form, &other.form) {
      (Form::Runs(mine), Form::Runs(theirs)) => mine == theirs,
      (Form::List(mine), Form::List(theirs)) => mine == theirs,
      (
        Form::Bits {
          start: s1,
          words: w1,
        },
        Form::Bits {
          start: s2,
          words: w2,
        },
      ) => bits_eq((*s1, w1), (*s2, w2)),
      _ => self.runs_iter().eq(other.runs_iter()),
    }
  }
}

impl Eq for Positions {}

impl Positions {
  /// The empty set.
  pub fn new() -> Positions {
    Positions::default()
  }

  /// The set of `positions`, given in any order, repeats allowed.
  pub fn of(mut positions: Vec<u64>) -> Positions {
    positions.sort_unstable();
    positions.dedup();
    let mut set = Positions {
      form: Form::List(positions),
    };
    set.settle();
    set
  }

  /// The positions from `start` up to `end`, one run, made without listing them (A-665: the view
  /// starts from every position the repository gave); empty when `end` is not past `start`.
  pub fn span(start: u64, end: u64) -> Positions {
    if end <= start {
      return Positions::new();
    }
    // Settled as every made set is: one position is a list's 8 bytes, never a run's 16 (the sweep after r870's union).
    Positions::of_runs(vec![(start, end)])
  }

  /// The set of runs `runs`, ascending and apart, in its cheapest form.
  fn of_runs(runs: Vec<(u64, u64)>) -> Positions {
    let mut set = Positions {
      form: Form::Runs(runs),
    };
    set.settle();
    set
  }

  /// A bit table's set (the negotiation's walk keeps its own, A-745): `words` from `start`, a word's first position, in
  /// its cheapest form.
  pub(crate) fn of_bits(start: u64, words: Vec<u64>) -> Positions {
    let mut set = Positions {
      form: Form::Bits {
        start: start.saturating_sub(start % WORD_BITS),
        words,
      },
    };
    set.settle();
    set
  }

  /// The bytes the set costs in its form.
  pub fn bytes(&self) -> u64 {
    match &self.form {
      Form::Runs(runs) => RUN_BYTES.saturating_mul(crate::to_u64(runs.len())),
      Form::List(list) => WORD_BYTES.saturating_mul(crate::to_u64(list.len())),
      Form::Bits { words, .. } => WORD_BYTES.saturating_mul(crate::to_u64(words.len())),
    }
  }

  /// This set, settled in its cheapest form ([`Positions::settle`]).
  fn settled(&self) -> Positions {
    let mut set = self.clone();
    set.settle();
    set
  }

  /// Puts the set in its cheapest form (module docs): the runs, the list or the bit table, whichever costs fewest bytes,
  /// runs before the list and the list before the table where two tie.
  fn settle(&mut self) {
    let Some(stats) = self.settle_stats() else {
      self.form = Form::Runs(Vec::new());
      return;
    };
    let span_words = (stats.last / WORD_BITS)
      .saturating_sub(stats.first / WORD_BITS)
      .saturating_add(1);
    let costs = [
      RUN_BYTES.saturating_mul(stats.runs),
      WORD_BYTES.saturating_mul(stats.count),
      WORD_BYTES.saturating_mul(span_words),
    ];
    let cheapest = (0..costs.len())
      .min_by_key(|at| costs.get(*at).copied().unwrap_or(u64::MAX))
      .unwrap_or(0);
    if cheapest == 2
      && let (Form::Bits { start, words }, Some(trim)) = (&mut self.form, stats.bits_trim)
    {
      trim_bits_in_place(start, words, trim);
      return;
    }
    let start = stats.first.saturating_sub(stats.first % WORD_BITS);
    let form = match (cheapest, &self.form) {
      (0, Form::Runs(_)) | (1, Form::List(_)) | (2, Form::Bits { .. }) => return,
      (0, Form::Bits { start, words }) => Form::Runs(runs_of_bits(*start, words)),
      (0, _) => Form::Runs(self.runs_iter().collect()),
      (1, _) => Form::List(self.iter().collect()),
      _ => Form::Bits {
        start,
        words: self.table(start, usize::try_from(span_words).unwrap_or(0)),
      },
    };
    self.form = form;
  }

  /// [`Self::stats`] plus, when kept as a bit table, its live word bounds so [`Self::settle`]
  /// trims an already-cheapest table in place without allocating a second copy.
  fn settle_stats(&self) -> Option<SettleStats> {
    match &self.form {
      Form::Bits { start, words } => {
        let (runs, count, first, last, first_word, last_word) = bits_stats(*start, words)?;
        Some(SettleStats {
          runs,
          count,
          first,
          last,
          bits_trim: Some((first_word, last_word)),
        })
      }
      _ => {
        let (runs, count, first, last) = self.stats()?;
        Some(SettleStats {
          runs,
          count,
          first,
          last,
          bits_trim: None,
        })
      }
    }
  }

  /// The set's runs, its positions, its first and its last position; none when empty. Each form's own way, a word at a
  /// time for a bit table (gate r870: a clone's derivation spent most of its 100 s settling sets position by position).
  fn stats(&self) -> Option<(u64, u64, u64, u64)> {
    match &self.form {
      Form::Runs(runs) => {
        let first = runs.first()?.0;
        let last = runs.last()?.1.saturating_sub(1);
        let count = runs.iter().fold(0_u64, |count, run| {
          count.saturating_add(run.1.saturating_sub(run.0))
        });
        Some((crate::to_u64(runs.len()), count, first, last))
      }
      Form::List(list) => {
        let (first, last) = (*list.first()?, *list.last()?);
        let breaks = list
          .windows(2)
          .filter(|pair| matches!(pair, [left, right] if right.saturating_sub(*left) > 1))
          .count();
        Some((
          crate::to_u64(breaks).saturating_add(1),
          crate::to_u64(list.len()),
          first,
          last,
        ))
      }
      Form::Bits { start, words } => {
        let (runs, count, first, last, ..) = bits_stats(*start, words)?;
        Some((runs, count, first, last))
      }
    }
  }

  /// The set's first position and the position past its last; none when empty.
  fn bounds(&self) -> Option<(u64, u64)> {
    match &self.form {
      Form::Runs(runs) => Some((runs.first()?.0, runs.last()?.1)),
      Form::List(list) => Some((*list.first()?, list.last()?.saturating_add(1))),
      Form::Bits { .. } => self
        .stats()
        .map(|(_, _, first, last)| (first, last.saturating_add(1))),
    }
  }

  /// The set as a bit table of `len` words from `start` (a word's first position), a word at a time where it is runs or
  /// a table, positions outside the table left out.
  fn table(&self, start: u64, len: usize) -> Vec<u64> {
    let mut words = vec![0_u64; len];
    match &self.form {
      Form::Runs(runs) => {
        for run in runs {
          fill(&mut words, start, *run);
        }
      }
      Form::List(list) => {
        for position in list {
          fill(&mut words, start, (*position, position.saturating_add(1)));
        }
      }
      Form::Bits {
        start: from,
        words: theirs,
      } => {
        // Both tables begin at a word's first position, so a word of one is a word of the other.
        let shift = |position: u64| crate::to_u64(usize::MAX).min(position / WORD_BITS);
        for (at, word) in theirs.iter().enumerate() {
          let Some(target) = shift(*from)
            .checked_add(crate::to_u64(at))
            .and_then(|at| at.checked_sub(shift(start)))
            .and_then(|at| usize::try_from(at).ok())
          else {
            continue;
          };
          if let Some(slot) = words.get_mut(target) {
            *slot = *word;
          }
        }
      }
    }
    words
  }

  /// This set and `other` combined a word at a time by `op` over the positions `[from, to)` (both sets read as bit
  /// tables there), in its cheapest form.
  fn combined(
    &self,
    other: &Positions,
    (from, to): (u64, u64),
    op: impl Fn(u64, u64) -> u64,
  ) -> Positions {
    if to <= from {
      return Positions::new();
    }
    let start = from.saturating_sub(from % WORD_BITS);
    let len = to
      .saturating_sub(1)
      .saturating_sub(start)
      .checked_div(WORD_BITS)
      .unwrap_or(0)
      .saturating_add(1);
    let len = usize::try_from(len).unwrap_or(0);
    let (mine, theirs) = (self.table(start, len), other.table(start, len));
    let words = mine
      .iter()
      .zip(&theirs)
      .map(|(mine, theirs)| op(*mine, *theirs))
      .collect();
    Positions::of_bits(start, words)
  }

  /// Whether this set or `other` is a bit table: their union, intersection and difference are then taken a word at a
  /// time (gate r870: position by position, a clone's derivation over git/git's 1,027 refs took about 100 s).
  fn either_bits(&self, other: &Positions) -> bool {
    matches!(self.form, Form::Bits { .. }) || matches!(other.form, Form::Bits { .. })
  }

  /// Whether the set holds `position`.
  pub fn contains(&self, position: u64) -> bool {
    match &self.form {
      Form::Runs(runs) => {
        let after = runs.partition_point(|run| run.0 <= position);
        after
          .checked_sub(1)
          .and_then(|at| runs.get(at))
          .is_some_and(|run| position < run.1)
      }
      Form::List(list) => list.binary_search(&position).is_ok(),
      Form::Bits { start, words } => bit(*start, words, position),
    }
  }

  /// The union of this set and `other`: the two sets' runs merged in one pass over both, or word-wise bitwise OR when
  /// either is a bit table.
  pub fn union(&self, other: &Positions) -> Positions {
    if self.either_bits(other) {
      return self.union_with_bits(other);
    }
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let (mut mine, mut theirs) = (self.runs_iter().peekable(), other.runs_iter().peekable());
    loop {
      let next = match (mine.peek(), theirs.peek()) {
        (Some(left), Some(right)) if left.0 <= right.0 => mine.next(),
        (Some(_), Some(_)) | (None, Some(_)) => theirs.next(),
        (Some(_), None) => mine.next(),
        (None, None) => break,
      };
      let Some((start, end)) = next else { break };
      match runs.last_mut() {
        Some(last) if start <= last.1 => last.1 = last.1.max(end),
        _ => runs.push((start, end)),
      }
    }
    Positions::of_runs(runs)
  }

  /// Word-wise union where at least one side is a bit table: single-buffer when both are tables, else word OR over
  /// their combined span, settled when one side is empty (r870).
  fn union_with_bits(&self, other: &Positions) -> Positions {
    if let (
      Form::Bits {
        start: s1,
        words: w1,
      },
      Form::Bits {
        start: s2,
        words: w2,
      },
    ) = (&self.form, &other.form)
    {
      return bits_union((*s1, w1), (*s2, w2));
    }
    match (self.bounds(), other.bounds()) {
      (Some(mine), Some(theirs)) => self.combined(
        other,
        (mine.0.min(theirs.0), mine.1.max(theirs.1)),
        |mine, theirs| mine | theirs,
      ),
      // The one side that holds anything, in its cheapest form: a table kept as it came can cost more than its
      // positions do (r870's property test: a 3-word table of two positions, 24 bytes against a list's 16).
      (Some(_), None) => self.settled(),
      (None, _) => other.settled(),
    }
  }

  /// The positions held.
  pub fn len(&self) -> u64 {
    match &self.form {
      Form::Runs(runs) => runs.iter().fold(0_u64, |count, run| {
        count.saturating_add(run.1.saturating_sub(run.0))
      }),
      Form::List(list) => crate::to_u64(list.len()),
      Form::Bits { words, .. } => words.iter().fold(0_u64, |count, word| {
        count.saturating_add(u64::from(word.count_ones()))
      }),
    }
  }

  /// Whether the set holds no position.
  pub fn is_empty(&self) -> bool {
    match &self.form {
      Form::Runs(runs) => runs.is_empty(),
      Form::List(list) => list.is_empty(),
      Form::Bits { words, .. } => words.iter().all(|word| *word == 0),
    }
  }

  /// The runs the set's positions make.
  pub fn runs(&self) -> usize {
    match &self.form {
      Form::Runs(runs) => runs.len(),
      Form::Bits { .. } => self
        .stats()
        .map_or(0, |(runs, ..)| usize::try_from(runs).unwrap_or(usize::MAX)),
      Form::List(_) => self.runs_iter().count(),
    }
  }

  /// The runs `[start, end)`, ascending: what a derived value encodes (A-647 part 2), the same whatever the set's form.
  pub(crate) fn run_pairs(&self) -> Cow<'_, [(u64, u64)]> {
    match &self.form {
      Form::Runs(runs) => Cow::Borrowed(runs),
      // A table's runs read a word at a time (gate r870: a derived value's put read them position by position).
      Form::Bits { start, words } => Cow::Owned(runs_of_bits(*start, words)),
      Form::List(_) => Cow::Owned(self.runs_iter().collect()),
    }
  }

  /// Copies into this set the window of `source`'s kept units from unit `at`, `count` at most: its runs, listed
  /// positions or table words, whichever its form keeps, read from `at` on and none before (A-745 item 4: a reader takes
  /// a plan a window a turn, so a turn's work is its window, never the plan). This set is taken as empty when `at` is 0
  /// and as the windows before otherwise, so once the last window is copied it is equal to `source`, in its form. The
  /// unit after the window, or `None` once the last is copied; and the units read.
  pub(crate) fn copy_window(
    &mut self,
    source: &Positions,
    at: usize,
    count: usize,
  ) -> (Option<usize>, usize) {
    /// The units of `units` from `at`, `count` at most, and the unit after them unless they end the slice.
    fn window<T>(units: &[T], at: usize, count: usize) -> (&[T], Option<usize>) {
      let end = at.saturating_add(count).min(units.len());
      let taken = units.get(at..end).unwrap_or_default();
      (taken, (end < units.len()).then_some(end))
    }
    if at == 0 {
      self.form = match &source.form {
        Form::Runs(_) => Form::Runs(Vec::new()),
        Form::List(_) => Form::List(Vec::new()),
        Form::Bits { start, .. } => Form::Bits {
          start: *start,
          words: Vec::new(),
        },
      };
    }
    match (&source.form, &mut self.form) {
      (Form::Runs(theirs), Form::Runs(mine)) => {
        let (taken, next) = window(theirs, at, count);
        mine.extend_from_slice(taken);
        (next, taken.len())
      }
      (Form::List(theirs), Form::List(mine)) => {
        let (taken, next) = window(theirs, at, count);
        mine.extend_from_slice(taken);
        (next, taken.len())
      }
      (Form::Bits { words: theirs, .. }, Form::Bits { words: mine, .. }) => {
        let (taken, next) = window(theirs, at, count);
        mine.extend_from_slice(taken);
        (next, taken.len())
      }
      _ => (None, 0),
    }
  }

  /// The set kept as `runs`, or `None` unless each is non-empty and they ascend with a gap between each two: the one
  /// way a set is encoded, so a decoded set is equal to the set encoded and to no other.
  /// The set of `runs`, kept as runs as they are, with no pass over them: for runs a reader made ascending and apart,
  /// none empty, a unit at a time (`store::reach::SetReading`, the encoding's start; CLAUDE.md §3). Not settled into
  /// its cheapest form, which is a pass over them: a set read for an encoding's turns, given back when it ends.
  pub(crate) fn of_ascending_runs(runs: Vec<(u64, u64)>) -> Positions {
    Positions {
      form: Form::Runs(runs),
    }
  }

  pub(crate) fn from_runs(runs: Vec<(u64, u64)>) -> Option<Positions> {
    let each = runs.iter().all(|run| run.0 < run.1);
    let apart = runs
      .windows(2)
      .all(|pair| matches!(pair, [left, right] if left.1 < right.0));
    (each && apart).then(|| Positions::of_runs(runs))
  }

  /// Every position, ascending.
  pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
    let runs = match &self.form {
      Form::Runs(runs) => Some(runs.iter().flat_map(|&(start, end)| start..end)),
      _ => None,
    };
    let list = match &self.form {
      Form::List(list) => Some(list.iter().copied()),
      _ => None,
    };
    let bits = match &self.form {
      Form::Bits { start, words } => Some(bits_of(*start, words)),
      _ => None,
    };
    runs
      .into_iter()
      .flatten()
      .chain(list.into_iter().flatten())
      .chain(bits.into_iter().flatten())
  }

  /// The set's runs, ascending, whatever its form.
  fn runs_iter(&self) -> RunsIter<'_> {
    match &self.form {
      Form::Runs(runs) => RunsIter::Runs(runs.iter()),
      Form::List(list) => RunsIter::List { list, at: 0 },
      Form::Bits { start, words } => RunsIter::Bits(BitsRunsIter {
        start: *start,
        words,
        word_idx: 0,
        bit_idx: 0,
      }),
    }
  }

  /// The positions both this set and `other` hold (A-639): word-wise bitwise AND when either is a
  /// bit table, else each run of one met with the runs of the other it overlaps in one pass over both.
  pub fn intersection(&self, other: &Positions) -> Positions {
    if self.either_bits(other) {
      return self.intersection_with_bits(other);
    }
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let (mut mine, mut theirs) = (self.runs_iter().peekable(), other.runs_iter().peekable());
    while let (Some(&(start, end)), Some(&(from, to))) = (mine.peek(), theirs.peek()) {
      let (low, high) = (start.max(from), end.min(to));
      if low < high {
        runs.push((low, high));
      }
      if end <= to {
        mine.next();
      } else {
        theirs.next();
      }
    }
    Positions::of_runs(runs)
  }

  /// Word-wise intersection where at least one side is a bit table.
  fn intersection_with_bits(&self, other: &Positions) -> Positions {
    if let (
      Form::Bits {
        start: s1,
        words: w1,
      },
      Form::Bits {
        start: s2,
        words: w2,
      },
    ) = (&self.form, &other.form)
    {
      return bits_intersection((*s1, w1), (*s2, w2));
    }
    match (self.bounds(), other.bounds()) {
      (Some(mine), Some(theirs)) => self.combined(
        other,
        (mine.0.max(theirs.0), mine.1.min(theirs.1)),
        |mine, theirs| mine & theirs,
      ),
      _ => Positions::new(),
    }
  }

  /// The positions this set holds and `other` does not (A-639): word-wise bitwise AND-NOT when
  /// either is a bit table, else each run cut by the runs of `other` it overlaps in one pass.
  pub fn difference(&self, other: &Positions) -> Positions {
    if self.either_bits(other) {
      return self.difference_with_bits(other);
    }
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut cuts = other.runs_iter().peekable();
    for (start, end) in self.runs_iter() {
      while cuts.next_if(|cut| cut.1 <= start).is_some() {}
      let mut from = start;
      while let Some(&(cut_start, cut_end)) = cuts.peek() {
        if cut_start >= end {
          break;
        }
        if cut_start > from {
          runs.push((from, cut_start));
        }
        from = from.max(cut_end);
        if cut_end > end {
          break;
        }
        cuts.next();
      }
      if from < end {
        runs.push((from, end));
      }
    }
    Positions::of_runs(runs)
  }

  /// Word-wise difference `self \ other` where at least one side is a bit table.
  fn difference_with_bits(&self, other: &Positions) -> Positions {
    if let (
      Form::Bits {
        start: s1,
        words: w1,
      },
      Form::Bits {
        start: s2,
        words: w2,
      },
    ) = (&self.form, &other.form)
    {
      return bits_difference((*s1, w1), (*s2, w2));
    }
    match self.bounds() {
      Some(mine) => self.combined(other, mine, |mine, theirs| mine & !theirs),
      None => Positions::new(),
    }
  }

  /// Whether `other` holds every position this set holds (A-639), zero-allocation when both are
  /// bit tables.
  pub fn is_subset(&self, other: &Positions) -> bool {
    if let (
      Form::Bits {
        start: s1,
        words: w1,
      },
      Form::Bits {
        start: s2,
        words: w2,
      },
    ) = (&self.form, &other.form)
    {
      return bits_is_subset((*s1, w1), (*s2, w2));
    }
    self.difference(other).is_empty()
  }

  /// Adds `position` (A-639): in constant time at the end, as positions given in order arrive; anywhere else in place
  /// ([`Positions::insert_new`]).
  pub fn insert(&mut self, position: u64) {
    self.insert_new(position);
  }

  /// Adds `position` in place, wherever it falls, in the set's form (A-745: a walk meets positions in any order): whether
  /// the set did not hold it. A bit table that would grow past what the set's list costs becomes the list first.
  pub fn insert_new(&mut self, position: u64) -> bool {
    match &mut self.form {
      Form::Runs(runs) => insert_run(runs, position),
      Form::List(list) => match list.binary_search(&position) {
        Ok(_) => false,
        Err(at) => {
          list.insert(at, position);
          true
        }
      },
      Form::Bits { start, words } => {
        if bit(*start, words, position) {
          return false;
        }
        let low = (*start).min(position.saturating_sub(position % WORD_BITS));
        let high = start
          .saturating_add(crate::to_u64(words.len()).saturating_mul(WORD_BITS))
          .max(position.saturating_add(1));
        let grown = high.saturating_sub(low).div_ceil(WORD_BITS);
        let count = self.len();
        if WORD_BYTES.saturating_mul(grown) > WORD_BYTES.saturating_mul(count.saturating_add(1)) {
          let mut list: Vec<u64> = self.iter().collect();
          let at = list.partition_point(|held| *held < position);
          list.insert(at, position);
          self.form = Form::List(list);
          return true;
        }
        if let Form::Bits { start, words } = &mut self.form {
          set_bit(start, words, position);
        }
        true
      }
    }
  }

  /// The least position the set holds at `from` or after it (A-639): found by halving the runs or the list, and in a bit
  /// table from the word that holds `from` on, never its words before (main 01a20182's sample of 2026-11-22 05:38: a
  /// git/git clone's loose stage asking a table from its start for each object, quadratic in its span).
  pub fn next_from(&self, from: u64) -> Option<u64> {
    match &self.form {
      Form::Runs(runs) => runs_next_from(runs, from),
      Form::List(list) => list_next_from(list, from),
      Form::Bits { start, words } => bit_from(*start, words, from),
    }
  }
}

/// Derived: the most positions one window of a [`Sieve`] spans: Roaring's container, the 2^16 positions that share their
/// high bits [A: Lemire, Ssi-Yan-Kai and Kaser 2016, the module docs' citation], so a window reads 1,024 words of a bit
/// table (8 KiB) or 2^15 runs at most, whatever the set's size (CLAUDE.md §3: a unit's work is bounded, never the set's).
pub(crate) const WINDOW_POSITIONS: u64 = 1 << 16;

/// The position past the container `position` lies in ([`WINDOW_POSITIONS`]).
fn container_end(position: u64) -> u64 {
  position
    .saturating_sub(position % WINDOW_POSITIONS)
    .saturating_add(WINDOW_POSITIONS)
}

/// A set's positions kept a window at a time (A-639: a per-object filter decides a run of one type whole, and a landing
/// gives each type's objects one run): the set, owned, and what is kept of it so far, both in the set's own form, so a
/// window is read and kept a run, a listed position or a word at a time as the set keeps them. A window spans one
/// container at most ([`WINDOW_POSITIONS`]) and begins past every window kept before; [`Sieve::finish`] gives what was
/// kept, settled in its cheapest form, as every made set is.
#[derive(Debug, Default)]
pub(crate) struct Sieve {
  form: Sieving,
}

/// A [`Sieve`]'s set and what is kept of it: one form for both, so the two can never disagree.
#[derive(Debug)]
enum Sieving {
  /// Runs `[start, end)` of each.
  Runs {
    /// The set's runs.
    source: Vec<(u64, u64)>,
    /// The runs kept.
    kept: Vec<(u64, u64)>,
  },
  /// Positions of each, ascending.
  List {
    /// The set's positions.
    source: Vec<u64>,
    /// The positions kept.
    kept: Vec<u64>,
  },
  /// Bit tables from one `start`, a word's first position, so a word of one is the same word of the other.
  Bits {
    /// The position of both tables' first word's lowest bit.
    start: u64,
    /// The set's words.
    source: Vec<u64>,
    /// The words kept, as far as the last window kept reaches.
    kept: Vec<u64>,
  },
}

impl Default for Sieving {
  fn default() -> Sieving {
    Sieving::Runs {
      source: Vec::new(),
      kept: Vec::new(),
    }
  }
}

impl Sieve {
  /// The sieve of `source`, nothing kept yet.
  pub(crate) fn of(source: Positions) -> Sieve {
    let form = match source.form {
      Form::Runs(source) => Sieving::Runs {
        source,
        kept: Vec::new(),
      },
      Form::List(source) => Sieving::List {
        source,
        kept: Vec::new(),
      },
      Form::Bits { start, words } => Sieving::Bits {
        start,
        source: words,
        kept: Vec::new(),
      },
    };
    Sieve { form }
  }

  /// The least position of the set at `from` or after it.
  pub(crate) fn next_from(&self, from: u64) -> Option<u64> {
    match &self.form {
      Sieving::Runs { source, .. } => runs_next_from(source, from),
      Sieving::List { source, .. } => list_next_from(source, from),
      Sieving::Bits { start, source, .. } => bit_from(*start, source, from),
    }
  }

  /// Keeps the set's positions from `from` up to `to`, or up to the end of `from`'s container where that comes first;
  /// `from` is past every position kept before. The position the window ends at, where the next one begins.
  pub(crate) fn keep(&mut self, from: u64, to: u64) -> u64 {
    let end = to.min(container_end(from));
    match &mut self.form {
      Sieving::Runs { source, kept } => keep_runs(source, kept, (from, end)),
      Sieving::List { source, kept } => {
        let low = source.partition_point(|held| *held < from);
        let high = source.partition_point(|held| *held < end);
        kept.extend_from_slice(source.get(low..high).unwrap_or_default());
      }
      Sieving::Bits {
        start,
        source,
        kept,
      } => keep_words(*start, source, kept, (from, end)),
    }
    end
  }

  /// The bytes what is kept costs so far.
  pub(crate) fn kept_bytes(&self) -> u64 {
    match &self.form {
      Sieving::Runs { kept, .. } => RUN_BYTES.saturating_mul(crate::to_u64(kept.len())),
      Sieving::List { kept, .. } | Sieving::Bits { kept, .. } => {
        WORD_BYTES.saturating_mul(crate::to_u64(kept.len()))
      }
    }
  }

  /// What was kept, the set given up, settled in its cheapest form.
  pub(crate) fn finish(self) -> Positions {
    let form = match self.form {
      Sieving::Runs { kept, .. } => Form::Runs(kept),
      Sieving::List { kept, .. } => Form::List(kept),
      Sieving::Bits { start, kept, .. } => Form::Bits { start, words: kept },
    };
    let mut set = Positions { form };
    set.settle();
    set
  }
}

/// The least position at `from` or after it of the runs `runs`, found by halving them.
fn runs_next_from(runs: &[(u64, u64)], from: u64) -> Option<u64> {
  let at = runs.partition_point(|run| run.1 <= from);
  runs.get(at).map(|run| run.0.max(from))
}

/// The least position at `from` or after it of the ascending `list`, found by halving it.
fn list_next_from(list: &[u64], from: u64) -> Option<u64> {
  list.get(list.partition_point(|held| *held < from)).copied()
}

/// Appends to `kept` the runs `source` holds within `[from, to)`, clipped to it, a run at a time from the first that
/// ends past `from`; a run that begins where `kept`'s last ends extends it, so the runs stay apart.
fn keep_runs(source: &[(u64, u64)], kept: &mut Vec<(u64, u64)>, (from, to): (u64, u64)) {
  let first = source.partition_point(|run| run.1 <= from);
  let within = source.get(first..).unwrap_or_default();
  for &(start, end) in within.iter().take_while(|run| run.0 < to) {
    let (low, high) = (start.max(from), end.min(to));
    match kept.last_mut() {
      _ if high <= low => {}
      Some(last) if last.1 == low => last.1 = high,
      _ => kept.push((low, high)),
    }
  }
}

/// Ors into `kept` the words of the table `source` from `start` within `[from, to)`, masked at its two ends, a word at a
/// time; `kept` grows to the window's last word, the words it skipped left clear.
fn keep_words(start: u64, source: &[u64], kept: &mut Vec<u64>, (from, to): (u64, u64)) {
  let past = start.saturating_add(crate::to_u64(source.len()).saturating_mul(WORD_BITS));
  let (from, to) = (from.max(start), to.min(past));
  if to <= from {
    return;
  }
  let (first, last) = (
    from.saturating_sub(start),
    to.saturating_sub(1).saturating_sub(start),
  );
  let (Ok(word_low), Ok(word_high)) = (
    usize::try_from(first / WORD_BITS),
    usize::try_from(last / WORD_BITS),
  ) else {
    return;
  };
  if kept.len() <= word_high {
    kept.resize(word_high.saturating_add(1), 0);
  }
  let words = source.get(word_low..=word_high).unwrap_or_default();
  let slots = kept.get_mut(word_low..=word_high).unwrap_or_default();
  for (at, (slot, word)) in (word_low..).zip(slots.iter_mut().zip(words)) {
    let low = if at == word_low { first % WORD_BITS } else { 0 };
    let high = if at == word_high {
      last % WORD_BITS
    } else {
      WORD_BITS.saturating_sub(1)
    };
    *slot |= word & mask(low, high);
  }
}

/// The least position at `from` or after it whose bit is set in the table of `words` from `start` (a word's first
/// position), read from the word that holds `from` on.
fn bit_from(start: u64, words: &[u64], from: u64) -> Option<u64> {
  let offset = from.saturating_sub(start);
  let mut at = usize::try_from(offset / WORD_BITS).ok()?;
  let mut mask = u64::MAX << (offset % WORD_BITS);
  while let Some(word) = words.get(at) {
    let held = word & mask;
    if held != 0 {
      let word_start = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
      return Some(word_start.saturating_add(u64::from(held.trailing_zeros())));
    }
    mask = u64::MAX;
    at = at.saturating_add(1);
  }
  None
}

/// Adds `position` to the runs `runs` in place: whether they did not hold it. Halving finds the run it falls in or
/// beside; it extends that run or the next, joins the two, or begins a run of its own, moving no more than the runs
/// after it.
fn insert_run(runs: &mut Vec<(u64, u64)>, position: u64) -> bool {
  let end = position.saturating_add(1);
  let after = runs.partition_point(|run| run.0 <= position);
  let before = after.checked_sub(1);
  let previous = before.and_then(|at| runs.get(at)).copied();
  if previous.is_some_and(|run| position < run.1) {
    return false;
  }
  let joins_previous = previous.is_some_and(|run| run.1 == position);
  let next = runs.get(after).copied();
  let joins_next = next.is_some_and(|run| run.0 == end);
  match (joins_previous, joins_next, before) {
    (true, true, Some(at)) => {
      let next_end = next.map_or(end, |run| run.1);
      if let Some(run) = runs.get_mut(at) {
        run.1 = next_end;
      }
      runs.remove(after);
    }
    (true, false, Some(at)) => {
      if let Some(run) = runs.get_mut(at) {
        run.1 = end;
      }
    }
    (false, true, _) => {
      if let Some(run) = runs.get_mut(after) {
        run.0 = position;
      }
    }
    _ => runs.insert(after, (position, end)),
  }
  true
}

/// The bits `low..=high` of a word set, the rest clear (`high` at most the word's last bit).
fn mask(low: u64, high: u64) -> u64 {
  let below_high = u64::MAX
    .checked_shr(
      u32::try_from(WORD_BITS.saturating_sub(1).saturating_sub(high)).unwrap_or(u32::MAX),
    )
    .unwrap_or(0);
  let from_low = u64::MAX
    .checked_shl(u32::try_from(low).unwrap_or(u32::MAX))
    .unwrap_or(0);
  below_high & from_low
}

/// Sets the positions `[from, to)` in the bit table `words` from `start` (a word's first position), filling whole
/// middle words with `u64::MAX`; positions outside the table are left out.
fn fill(words: &mut [u64], start: u64, (from, to): (u64, u64)) {
  let past = start.saturating_add(crate::to_u64(words.len()).saturating_mul(WORD_BITS));
  let (from, to) = (from.max(start), to.min(past));
  if to <= from {
    return;
  }
  let (first, last) = (
    from.saturating_sub(start),
    to.saturating_sub(1).saturating_sub(start),
  );
  let (Ok(w_lo), Ok(w_hi)) = (
    usize::try_from(first / WORD_BITS),
    usize::try_from(last / WORD_BITS),
  ) else {
    return;
  };
  let (low, high) = (first % WORD_BITS, last % WORD_BITS);
  if w_lo == w_hi {
    if let Some(word) = words.get_mut(w_lo) {
      *word |= mask(low, high);
    }
    return;
  }
  if let Some(word) = words.get_mut(w_lo) {
    *word |= mask(low, WORD_BITS.saturating_sub(1));
  }
  if let Some(mid) = words.get_mut(w_lo.saturating_add(1)..w_hi) {
    mid.fill(u64::MAX);
  }
  if let Some(word) = words.get_mut(w_hi) {
    *word |= mask(0, high);
  }
}

/// The runs `[start, end)` of the bit table `words` from `start`, ascending, found a word at a time by counting each
/// stretch of ones and of zeros.
fn runs_of_bits(start: u64, words: &[u64]) -> Vec<(u64, u64)> {
  let mut runs: Vec<(u64, u64)> = Vec::new();
  let mut open: Option<u64> = None;
  for (at, word) in words.iter().enumerate() {
    let base = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
    let mut bit = 0_u64;
    while bit < WORD_BITS {
      let rest = word
        .checked_shr(u32::try_from(bit).unwrap_or(u32::MAX))
        .unwrap_or(0);
      match open {
        Some(from) => {
          bit = bit
            .saturating_add(u64::from(rest.trailing_ones()))
            .min(WORD_BITS);
          if bit < WORD_BITS {
            runs.push((from, base.saturating_add(bit)));
            open = None;
          }
        }
        None if rest == 0 => break,
        None => {
          bit = bit.saturating_add(u64::from(rest.trailing_zeros()));
          open = Some(base.saturating_add(bit));
        }
      }
    }
  }
  if let Some(from) = open {
    runs.push((
      from,
      start.saturating_add(crate::to_u64(words.len()).saturating_mul(WORD_BITS)),
    ));
  }
  runs
}

/// Whether the bit table of `words` from `start` holds `position`.
fn bit(start: u64, words: &[u64], position: u64) -> bool {
  let Some(offset) = position.checked_sub(start) else {
    return false;
  };
  let Ok(word_at) = usize::try_from(offset / WORD_BITS) else {
    return false;
  };
  words
    .get(word_at)
    .is_some_and(|word| word & (1u64 << (offset % WORD_BITS)) != 0)
}

/// Sets `position`'s bit in the table of `words` from `start`, growing it either way to hold it (`start` stays a word's
/// first position).
fn set_bit(start: &mut u64, words: &mut Vec<u64>, position: u64) {
  let word_start = position.saturating_sub(position % WORD_BITS);
  if word_start < *start {
    let more = usize::try_from(start.saturating_sub(word_start) / WORD_BITS).unwrap_or(0);
    words.splice(0..0, core::iter::repeat_n(0, more));
    *start = word_start;
  }
  let offset = position.saturating_sub(*start);
  let Ok(at) = usize::try_from(offset / WORD_BITS) else {
    return;
  };
  if words.len() <= at {
    words.resize(at.saturating_add(1), 0);
  }
  if let Some(word) = words.get_mut(at) {
    *word |= 1u64 << (offset % WORD_BITS);
  }
}

/// The positions the bit table of `words` from `start` holds, ascending.
fn bits_of(start: u64, words: &[u64]) -> impl Iterator<Item = u64> + '_ {
  words.iter().enumerate().flat_map(move |(at, &word)| {
    let base = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
    let mut left = word;
    core::iter::from_fn(move || {
      if left == 0 {
        return None;
      }
      let low = u64::from(left.trailing_zeros());
      left &= left.wrapping_sub(1);
      Some(base.saturating_add(low))
    })
  })
}

/// Ascending run iterator over any [`Form`] without per-bit combinator nesting.
enum RunsIter<'a> {
  Runs(core::slice::Iter<'a, (u64, u64)>),
  List { list: &'a [u64], at: usize },
  Bits(BitsRunsIter<'a>),
}

impl Iterator for RunsIter<'_> {
  type Item = (u64, u64);

  fn next(&mut self) -> Option<(u64, u64)> {
    match self {
      RunsIter::Runs(iter) => iter.next().copied(),
      RunsIter::List { list, at } => {
        let &start = list.get(*at)?;
        let mut end = start.saturating_add(1);
        *at = at.saturating_add(1);
        while list.get(*at).copied() == Some(end) {
          end = end.saturating_add(1);
          *at = at.saturating_add(1);
        }
        Some((start, end))
      }
      RunsIter::Bits(iter) => iter.next(),
    }
  }
}

/// Word-level ascending run iterator over `Form::Bits`: skips zero words and `u64::MAX` runs in
/// one instruction per 64 positions.
struct BitsRunsIter<'a> {
  start: u64,
  words: &'a [u64],
  word_idx: usize,
  bit_idx: u32,
}

impl Iterator for BitsRunsIter<'_> {
  type Item = (u64, u64);

  fn next(&mut self) -> Option<(u64, u64)> {
    while let Some(&raw) = self.words.get(self.word_idx) {
      let word = raw & (u64::MAX << self.bit_idx);
      if word == 0 {
        self.word_idx = self.word_idx.saturating_add(1);
        self.bit_idx = 0;
        continue;
      }
      let tz = word.trailing_zeros();
      let word_base = self
        .start
        .saturating_add(crate::to_u64(self.word_idx).saturating_mul(WORD_BITS));
      let run_start = word_base.saturating_add(u64::from(tz));
      let ones = (!(word >> tz)).trailing_zeros();
      let end_bit = tz.saturating_add(ones);
      if end_bit < u64::BITS {
        self.bit_idx = end_bit;
        return Some((run_start, word_base.saturating_add(u64::from(end_bit))));
      }
      self.word_idx = self.word_idx.saturating_add(1);
      while self.words.get(self.word_idx) == Some(&u64::MAX) {
        self.word_idx = self.word_idx.saturating_add(1);
      }
      let next_word = self.words.get(self.word_idx).copied().unwrap_or(0);
      let tail = next_word.trailing_ones();
      self.bit_idx = if self.word_idx < self.words.len() {
        tail
      } else {
        0
      };
      let end_base = self
        .start
        .saturating_add(crate::to_u64(self.word_idx).saturating_mul(WORD_BITS));
      return Some((run_start, end_base.saturating_add(u64::from(tail))));
    }
    None
  }
}

/// Computes `(runs, count, first, last, first_word, last_word_excl)` for a bit table in one
/// linear word pass using `w & !((w << 1) | prev_msb)` for exact run transitions.
fn bits_stats(start: u64, words: &[u64]) -> Option<(u64, u64, u64, u64, usize, usize)> {
  let first_word = words.iter().position(|&w| w != 0)?;
  let last_word = words.iter().rposition(|&w| w != 0)?;
  let first_bits = words.get(first_word).copied().unwrap_or(0);
  let last_bits = words.get(last_word).copied().unwrap_or(0);
  let first = start
    .saturating_add(crate::to_u64(first_word).saturating_mul(WORD_BITS))
    .saturating_add(u64::from(first_bits.trailing_zeros()));
  let last_offset = u64::BITS
    .saturating_sub(1)
    .saturating_sub(last_bits.leading_zeros());
  let last = start
    .saturating_add(crate::to_u64(last_word).saturating_mul(WORD_BITS))
    .saturating_add(u64::from(last_offset));
  let mut runs = 0_u64;
  let mut count = 0_u64;
  let mut prev_msb = 0_u64;
  let shift_msb = u64::BITS.saturating_sub(1);
  for &word in words.get(first_word..=last_word).unwrap_or_default() {
    count = count.saturating_add(u64::from(word.count_ones()));
    let starts = word & !((word << 1) | prev_msb);
    runs = runs.saturating_add(u64::from(starts.count_ones()));
    prev_msb = word >> shift_msb;
  }
  Some((
    runs,
    count,
    first,
    last,
    first_word,
    last_word.saturating_add(1),
  ))
}

/// Trims leading and trailing zero words from `(start, words)` in place without allocating.
fn trim_bits_in_place(
  start: &mut u64,
  words: &mut Vec<u64>,
  (first_word, last_word): (usize, usize),
) {
  if last_word < words.len() {
    words.truncate(last_word);
  }
  if first_word > 0 {
    words.drain(..first_word);
    *start = start.saturating_add(crate::to_u64(first_word).saturating_mul(WORD_BITS));
  }
}

/// Trims leading and trailing zero words from `(start, words)` without allocating.
fn trim_bits(start: u64, words: &[u64]) -> (u64, &[u64]) {
  let Some(first) = words.iter().position(|&w| w != 0) else {
    return (0, &[]);
  };
  let last = words.iter().rposition(|&w| w != 0).unwrap_or(first);
  let trimmed = words.get(first..=last).unwrap_or_default();
  let new_start = start.saturating_add(crate::to_u64(first).saturating_mul(WORD_BITS));
  (new_start, trimmed)
}

/// Word-wise equality of two bit tables.
fn bits_eq((s1, w1): (u64, &[u64]), (s2, w2): (u64, &[u64])) -> bool {
  trim_bits(s1, w1) == trim_bits(s2, w2)
}

/// Word-wise union of two bit tables.
fn bits_union((s1, w1): (u64, &[u64]), (s2, w2): (u64, &[u64])) -> Positions {
  let (s1, w1) = trim_bits(s1, w1);
  let (s2, w2) = trim_bits(s2, w2);
  if w1.is_empty() {
    return Positions::of_bits(s2, w2.to_vec());
  }
  if w2.is_empty() {
    return Positions::of_bits(s1, w1.to_vec());
  }
  let low = s1.min(s2);
  let off1 = usize::try_from(s1.saturating_sub(low) / WORD_BITS).unwrap_or(0);
  let off2 = usize::try_from(s2.saturating_sub(low) / WORD_BITS).unwrap_or(0);
  let len = off1
    .saturating_add(w1.len())
    .max(off2.saturating_add(w2.len()));
  let mut out = vec![0_u64; len];
  if let Some(dst) = out.get_mut(off1..off1.saturating_add(w1.len())) {
    dst.copy_from_slice(w1);
  }
  if let Some(dst) = out.get_mut(off2..off2.saturating_add(w2.len())) {
    for (d, &s) in dst.iter_mut().zip(w2) {
      *d |= s;
    }
  }
  Positions::of_bits(low, out)
}

/// Word-wise intersection of two bit tables.
fn bits_intersection((s1, w1): (u64, &[u64]), (s2, w2): (u64, &[u64])) -> Positions {
  let (s1, w1) = trim_bits(s1, w1);
  let (s2, w2) = trim_bits(s2, w2);
  if w1.is_empty() || w2.is_empty() {
    return Positions::new();
  }
  let w1_start = s1 / WORD_BITS;
  let w2_start = s2 / WORD_BITS;
  let w1_end = w1_start.saturating_add(crate::to_u64(w1.len()));
  let w2_end = w2_start.saturating_add(crate::to_u64(w2.len()));
  let ov_start = w1_start.max(w2_start);
  let ov_end = w1_end.min(w2_end);
  if ov_start >= ov_end {
    return Positions::new();
  }
  let len = usize::try_from(ov_end.saturating_sub(ov_start)).unwrap_or(0);
  let i1 = usize::try_from(ov_start.saturating_sub(w1_start)).unwrap_or(0);
  let i2 = usize::try_from(ov_start.saturating_sub(w2_start)).unwrap_or(0);
  let s1_slice = w1.get(i1..i1.saturating_add(len)).unwrap_or_default();
  let s2_slice = w2.get(i2..i2.saturating_add(len)).unwrap_or_default();
  let out: Vec<u64> = s1_slice
    .iter()
    .zip(s2_slice)
    .map(|(&a, &b)| a & b)
    .collect();
  Positions::of_bits(ov_start.saturating_mul(WORD_BITS), out)
}

/// Word-wise difference `a \ b` of two bit tables.
fn bits_difference((s1, w1): (u64, &[u64]), (s2, w2): (u64, &[u64])) -> Positions {
  let (s1, w1) = trim_bits(s1, w1);
  if w1.is_empty() {
    return Positions::new();
  }
  let (s2, w2) = trim_bits(s2, w2);
  let mut out = w1.to_vec();
  if w2.is_empty() {
    return Positions::of_bits(s1, out);
  }
  let w1_start = s1 / WORD_BITS;
  let w2_start = s2 / WORD_BITS;
  let w1_end = w1_start.saturating_add(crate::to_u64(w1.len()));
  let w2_end = w2_start.saturating_add(crate::to_u64(w2.len()));
  let ov_start = w1_start.max(w2_start);
  let ov_end = w1_end.min(w2_end);
  if ov_start < ov_end {
    let len = usize::try_from(ov_end.saturating_sub(ov_start)).unwrap_or(0);
    let i1 = usize::try_from(ov_start.saturating_sub(w1_start)).unwrap_or(0);
    let i2 = usize::try_from(ov_start.saturating_sub(w2_start)).unwrap_or(0);
    let dst = out.get_mut(i1..i1.saturating_add(len)).unwrap_or_default();
    let src = w2.get(i2..i2.saturating_add(len)).unwrap_or_default();
    for (d, &s) in dst.iter_mut().zip(src) {
      *d &= !s;
    }
  }
  Positions::of_bits(s1, out)
}

/// Zero-allocation word-wise subset test `a ⊆ b` for two bit tables.
fn bits_is_subset((s1, w1): (u64, &[u64]), (s2, w2): (u64, &[u64])) -> bool {
  let (s1, w1) = trim_bits(s1, w1);
  if w1.is_empty() {
    return true;
  }
  let (s2, w2) = trim_bits(s2, w2);
  if w2.is_empty() {
    return false;
  }
  let w1_start = s1 / WORD_BITS;
  let w2_start = s2 / WORD_BITS;
  let w1_end = w1_start.saturating_add(crate::to_u64(w1.len()));
  let w2_end = w2_start.saturating_add(crate::to_u64(w2.len()));
  if w1_start < w2_start || w1_end > w2_end {
    return false;
  }
  let off = usize::try_from(w1_start.saturating_sub(w2_start)).unwrap_or(0);
  let target = w2
    .get(off..off.saturating_add(w1.len()))
    .unwrap_or_default();
  w1.iter().zip(target).all(|(&a, &b)| (a & !b) == 0)
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;

  use proptest::prelude::*;

  use super::Positions;

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

    /// A-745 (a walk inserts positions in any order). Do: insert random positions, repeats among them, in the order
    /// drawn, into a set and into an ordered set beside it. Expect: after each insert, the same answer to "was it new",
    /// the same members, and runs kept in their one form (each non-empty, ascending, a gap between each two), so the
    /// set is equal to the set its members make.
    #[test]
    fn a745_positions_inserted_in_any_order_are_the_set_they_make(drawn in proptest::collection::vec(0u64..200, 0..300)) {
      let mut set = Positions::new();
      let mut model = BTreeSet::new();
      for position in drawn {
        prop_assert_eq!(set.insert_new(position), model.insert(position));
        prop_assert!(Positions::from_runs(set.run_pairs().to_vec()).is_some(), "{:?}", set);
      }
      prop_assert_eq!(set.iter().collect::<Vec<_>>(), model.iter().copied().collect::<Vec<_>>());
      prop_assert_eq!(set, Positions::of(model.into_iter().collect()));
    }

    /// A-859 (main 01a20182's sample of 2026-11-22 05:38: a bit table's `next_from` read from the table's start). Do:
    /// make a set of random positions whole, in whatever form costs least (a bit table among them), and ask it the least
    /// position at or after each `from` across and past its span. Expect: each the ordered set's answer.
    #[test]
    fn a859_the_least_position_from_any_point_is_the_sets_in_every_form(drawn in proptest::collection::vec(0u64..600, 0..300)) {
      let model: BTreeSet<u64> = drawn.iter().copied().collect();
      let set = Positions::of(model.iter().copied().collect());
      for from in 0..700 {
        prop_assert_eq!(set.next_from(from), model.range(from..).next().copied(), "from {}", from);
      }
    }

    /// Step 6a (A-639: a per-object filter keeps a run of one type whole, a window at a time). Do: sieve a set of
    /// scattered positions and dense runs across four containers, kept as runs, as a list and as a bit table, through
    /// windows cut at random points, some kept and some left out, each kept window taken up to its container's end at a
    /// time as the filter takes it. Expect: in every form, what is kept is the ordered set's positions within the kept
    /// windows and nothing else, every window ends within its container, and the sieve finds the set's next position
    /// from any point.
    #[test]
    fn step6a_a_sieve_keeps_exactly_the_kept_windows_in_every_form(
      drawn in proptest::collection::vec(0u64..200_000, 0..300),
      runs in proptest::collection::vec((0u64..200_000, 1u64..3_000), 0..12),
      cuts in proptest::collection::vec((0u64..200_100, any::<bool>()), 0..24),
    ) {
      let mut model: BTreeSet<u64> = drawn.into_iter().collect();
      for (start, length) in runs {
        model.extend(start..start + length);
      }
      let mut cuts = cuts;
      cuts.sort_unstable();
      cuts.dedup_by_key(|cut| cut.0);
      let windows: Vec<(u64, u64, bool)> = cuts
        .windows(2)
        .map(|pair| (pair[0].0, pair[1].0, pair[0].1))
        .collect();
      let expected: Vec<u64> = windows
        .iter()
        .filter(|window| window.2)
        .flat_map(|&(from, to, _)| model.range(from..to).copied())
        .collect();
      let forms = [
        Positions { form: super::Form::Runs(runs_of(&model)) },
        Positions { form: super::Form::List(model.iter().copied().collect()) },
        as_table(&model),
      ];
      for set in forms {
        let mut sieve = super::Sieve::of(set);
        for from in [0, 65_535, 65_536, 131_071, 199_999] {
          prop_assert_eq!(sieve.next_from(from), model.range(from..).next().copied());
        }
        for &(from, to, kept) in windows.iter().filter(|window| window.2) {
          let mut at = from;
          while at < to {
            let end = sieve.keep(at, to);
            prop_assert!(at < end && end <= to && end - at <= super::WINDOW_POSITIONS, "{} {} {}", at, end, to);
            if end < to {
              prop_assert_eq!(end % super::WINDOW_POSITIONS, 0);
            }
            at = end;
          }
          prop_assert!(kept);
        }
        prop_assert_eq!(sieve.finish().iter().collect::<Vec<_>>(), expected.clone());
      }
    }
  }

  /// `model` as a bit table from the word holding its first position to the word holding its last, kept a table
  /// whatever would cost least: what the word-wise paths read.
  fn as_table(model: &BTreeSet<u64>) -> Positions {
    let first = model.first().copied().unwrap_or(0);
    let start = first - first % super::WORD_BITS;
    let end = model.last().map_or(start, |last| last + 1);
    let mut words = vec![0_u64; usize::try_from((end - start).div_ceil(super::WORD_BITS)).unwrap()];
    for position in model {
      let offset = position - start;
      words[usize::try_from(offset / super::WORD_BITS).unwrap()] |=
        1u64 << (offset % super::WORD_BITS);
    }
    Positions {
      form: super::Form::Bits { start, words },
    }
  }

  /// The runs `[start, end)` an ordered set makes.
  fn runs_of(model: &BTreeSet<u64>) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for position in model {
      match runs.last_mut() {
        Some(last) if last.1 == *position => last.1 += 1,
        _ => runs.push((*position, position + 1)),
      }
    }
    runs
  }

  proptest! {
    #![proptest_config(slates_test_seeds::seeded(proptest::test_runner::Config::default(), include_str!("positions.proptest-regressions")).unwrap())]

    /// Gate r870 (main 01a20182, 2026-11-24: a clone of git/git spent about 100 s before its first pack byte in its
    /// derivation's set work, position by position). Do: draw two sets over a few hundred words, runs and scattered
    /// positions alike, each from a drawn offset (so neither begins at the other's word) and kept as a bit table, and the
    /// second also as its runs; take their union, intersection and difference (table with table, table with runs),
    /// settle each, and read the first's runs. Expect: everything the ordered sets beside them answer, each result's runs
    /// the model's runs, and each within its bound.
    #[test]
    fn r870_bit_tables_combined_a_word_at_a_time_are_the_sets_they_make(
      left in proptest::collection::vec((0u64..3, 1u64..200, 1u64..90), 0..80),
      right in proptest::collection::vec((0u64..3, 1u64..200, 1u64..90), 0..80),
      left_from in 0u64..300,
      right_from in 0u64..300,
    ) {
      let model = |steps: &[(u64, u64, u64)], from: u64| {
        let mut at = from;
        let mut set = BTreeSet::new();
        for (kind, gap, run) in steps {
          at += gap;
          let length = if *kind == 0 { *run } else { 1 };
          set.extend(at..at + length);
          at += length;
        }
        set
      };
      let (model_mine, model_theirs) = (model(&left, left_from), model(&right, right_from));
      let mine = as_table(&model_mine);
      let theirs_table = as_table(&model_theirs);
      let theirs_runs = Positions::of_runs(runs_of(&model_theirs));
      prop_assert_eq!(mine.run_pairs().into_owned(), runs_of(&model_mine));
      prop_assert_eq!(mine.len(), crate::to_u64(model_mine.len()));
      prop_assert_eq!(mine.runs(), runs_of(&model_mine).len());
      for theirs in [&theirs_table, &theirs_runs] {
        let checks = [
          (mine.union(theirs), model_mine.union(&model_theirs).copied().collect::<BTreeSet<_>>()),
          (mine.intersection(theirs), model_mine.intersection(&model_theirs).copied().collect()),
          (mine.difference(theirs), model_mine.difference(&model_theirs).copied().collect()),
          (theirs.difference(&mine), model_theirs.difference(&model_mine).copied().collect()),
        ];
        for (got, want) in checks {
          prop_assert_eq!(got.iter().collect::<BTreeSet<_>>(), want.clone());
          prop_assert_eq!(got.run_pairs().into_owned(), runs_of(&want));
          prop_assert!(within_bound(&got), "{:?}: {} bytes", got, got.bytes());
        }
      }
    }
  }

  /// The set `drawn` makes, built by inserts in the order drawn (a walk's way) or whole (`of`).
  fn built(drawn: &[u64], by_insert: bool) -> Positions {
    if !by_insert {
      return Positions::of(drawn.to_vec());
    }
    let mut set = Positions::new();
    for position in drawn {
      set.insert(*position);
    }
    set
  }

  /// A set's cost against the bound it is kept to: a set made whole costs no more than 8 bytes a position (the
  /// per-object handle it replaced) and no more than 16 a run.
  fn within_bound(set: &Positions) -> bool {
    set.bytes() <= 8 * set.len().max(1) && set.bytes() <= 16 * crate::to_u64(set.runs()).max(1)
  }

  /// r870's property test's minimal failure (found 2026-11-25): a set kept as a bit table of two positions three words
  /// apart (24 bytes, where their list is 16), combined with an empty set. Expect: the union and the difference, either
  /// way round, the two positions in their cheapest form, within the bound. Red before: the union kept the table as it
  /// came (`Bits { start: 0, words: [131072, 0, 1] }`, 24 bytes).
  #[test]
  fn r870_a_table_combined_with_nothing_comes_back_in_its_cheapest_form() {
    let table = as_table(&BTreeSet::from([17, 128]));
    let empty = Positions::new();
    for got in [
      table.union(&empty),
      empty.union(&table),
      table.difference(&empty),
    ] {
      assert_eq!(got.iter().collect::<Vec<_>>(), [17, 128]);
      assert!(within_bound(&got), "{got:?}: {} bytes", got.bytes());
    }
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

    /// A-745 item 4 (a set in its cheapest form). Do: draw two sets of positions, dense and scattered alike (gaps of
    /// one to a few hundred, so all three forms are met), each made by inserts in the order drawn or whole; take their
    /// union, intersection and difference, their encoded runs read back, and each position's membership and next
    /// position. Expect: everything the ordered sets beside them answer; equality whatever the forms; and every set made
    /// whole within its bound: no more than 8 bytes a position, nor 16 a run.
    #[test]
    fn a745_positions_in_any_form_are_the_set_they_make_within_8_bytes_a_position(
      left in proptest::collection::vec((0u64..4, 1u64..400), 0..200),
      right in proptest::collection::vec((0u64..4, 1u64..400), 0..200),
      left_inserted in any::<bool>(),
      right_inserted in any::<bool>(),
    ) {
      let walk = |steps: &[(u64, u64)]| {
        let mut at = 0u64;
        steps.iter().map(|(dense, gap)| { at += if *dense == 0 { 1 } else { *gap }; at }).collect::<Vec<u64>>()
      };
      let (left, right) = (walk(&left), walk(&right));
      let (mine, theirs) = (built(&left, left_inserted), built(&right, right_inserted));
      let (model_mine, model_theirs): (BTreeSet<u64>, BTreeSet<u64>) =
        (left.iter().copied().collect(), right.iter().copied().collect());
      let listed = |set: &Positions| set.iter().collect::<Vec<u64>>();
      prop_assert_eq!(listed(&mine), model_mine.iter().copied().collect::<Vec<_>>());
      prop_assert_eq!(&mine, &Positions::of(left.clone()));
      let union = mine.union(&theirs);
      let intersection = mine.intersection(&theirs);
      let difference = mine.difference(&theirs);
      prop_assert_eq!(listed(&union), model_mine.union(&model_theirs).copied().collect::<Vec<_>>());
      prop_assert_eq!(
        listed(&intersection),
        model_mine.intersection(&model_theirs).copied().collect::<Vec<_>>()
      );
      prop_assert_eq!(
        listed(&difference),
        model_mine.difference(&model_theirs).copied().collect::<Vec<_>>()
      );
      prop_assert_eq!(mine.is_subset(&theirs), model_mine.is_subset(&model_theirs));
      prop_assert_eq!(mine.len(), crate::to_u64(model_mine.len()));
      for set in [&union, &intersection, &difference, &Positions::of(left.clone())] {
        prop_assert!(within_bound(set), "{:?}: {} bytes", set, set.bytes());
        let read_back = Positions::from_runs(set.run_pairs().into_owned());
        prop_assert_eq!(read_back.as_ref(), Some(set));
      }
      for probe in 0..left.last().copied().unwrap_or(0).saturating_add(2) {
        prop_assert_eq!(mine.contains(probe), model_mine.contains(&probe));
        prop_assert_eq!(mine.next_from(probe), model_mine.range(probe..).next().copied());
      }
    }

    /// A-745 item 4 (a reader takes a plan a window a turn). Do: draw a set, dense or scattered (all three forms met),
    /// made whole or by inserts, and copy it a window of a drawn size at a time from unit 0, each window from where the
    /// last ended. Expect: each window reads at most its size; the copy, once the last window is read, equal to the set.
    #[test]
    fn a745_a_set_copied_a_window_at_a_time_is_the_set(
      steps in proptest::collection::vec((0u64..4, 1u64..400), 0..200),
      inserted in any::<bool>(),
      count in 1usize..40,
    ) {
      let mut at = 0u64;
      let positions: Vec<u64> = steps
        .iter()
        .flat_map(|&(run, gap)| {
          at += gap;
          let from = at;
          at += run;
          from..=from + run
        })
        .collect();
      let set = built(&positions, inserted);
      let mut copy = Positions::new();
      let mut next = Some(0);
      while let Some(from) = next {
        let (after, read) = copy.copy_window(&set, from, count);
        prop_assert!(read <= count);
        next = after;
      }
      prop_assert_eq!(copy, set);
    }
  }

  /// A-745 item 4 (found by use: a shallow clone's plan of a tip's tree, objects many pushes brought, had cost a run an
  /// object). Do: make the set of 3,000 positions every third one apart, as a push's commits, trees and blobs interleave,
  /// whole and by inserts. Expect: each costs at most 8 bytes a position, here its bit table's 1,128 bytes, where its
  /// 3,000 runs cost 48,000.
  #[test]
  fn a745_a_scattered_plan_costs_a_bit_table_not_a_run_a_position() {
    let scattered: Vec<u64> = (0..3_000u64).map(|at| at * 3).collect();
    let whole = Positions::of(scattered.clone());
    assert_eq!(whole.runs(), 3_000);
    assert_eq!(whole.bytes(), 1_128);
    assert!(within_bound(&whole));
    assert_eq!(whole, built(&scattered, true));
  }
}
