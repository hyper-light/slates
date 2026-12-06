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

  /// A bit table already trimmed and verified cheapest (from [`Sieve::finish`] or an unmodified
  /// settled holder): skips [`Self::settle`] so closing a filter or answer never scans all bitmap
  /// words in one unit.
  pub(crate) fn from_settled_bits(start: u64, words: Vec<u64>) -> Positions {
    Positions {
      form: Form::Bits {
        start: start.saturating_sub(start % WORD_BITS),
        words,
      },
    }
  }

  /// Unwraps a bit-table set without copying so a mutable holder can adopt its words directly;
  /// returns `Err(self)` for runs or a sorted list.
  pub(crate) fn into_bits(self) -> Result<(u64, Vec<u64>), Positions> {
    match self.form {
      Form::Bits { start, words } => Ok((start, words)),
      form => Err(Positions { form }),
    }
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
  pub(crate) fn bounds(&self) -> Option<(u64, u64)> {
    match &self.form {
      Form::Runs(runs) => Some((runs.first()?.0, runs.last()?.1)),
      Form::List(list) => Some((*list.first()?, list.last()?.saturating_add(1))),
      Form::Bits { start, words } => bits_bounds(*start, words),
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

/// Derived: bit-table words in one Roaring container (`WINDOW_POSITIONS / WORD_BITS` = 1,024 words, 8 KiB); bounds
/// every gap search and incremental representation conversion unit in [`Sieve`].
const WINDOW_WORDS: usize = 1 << 10;

/// The position past the container `position` lies in ([`WINDOW_POSITIONS`]).
fn container_end(position: u64) -> u64 {
  position
    .saturating_sub(position % WINDOW_POSITIONS)
    .saturating_add(WINDOW_POSITIONS)
}

/// Exact settlement measurements maintained incrementally across ascending [`Sieve`] keeps and
/// updated in O(1) for single-bit inserts into a settled bitmap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KeptStats {
  /// Contiguous runs `[start, end)` held.
  runs: u64,
  /// Distinct positions held.
  count: u64,
  /// Lowest position held (meaningful when `count > 0`).
  first: u64,
  /// Highest position held (meaningful when `count > 0`).
  last: u64,
}

/// Which representation minimizes bytes for a kept set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeptKind {
  Runs,
  List,
  Bits,
}

impl KeptStats {
  /// Words spanning `first..=last`, or `0` when empty.
  fn span_words(self) -> u64 {
    if self.count == 0 {
      return 0;
    }
    (self.last / WORD_BITS)
      .saturating_sub(self.first / WORD_BITS)
      .saturating_add(1)
  }

  /// Cheapest representation for these stats (prefers runs on tie with list/bits, and bits on
  /// tie with list so single-word sets never churn on adjacent inserts).
  fn cheapest(self) -> KeptKind {
    let runs_cost = RUN_BYTES.saturating_mul(self.runs);
    let list_cost = WORD_BYTES.saturating_mul(self.count);
    let bits_cost = WORD_BYTES.saturating_mul(self.span_words());
    if runs_cost <= list_cost && runs_cost <= bits_cost {
      KeptKind::Runs
    } else if bits_cost <= list_cost {
      KeptKind::Bits
    } else {
      KeptKind::List
    }
  }

  /// Whether a bit table remains at least as cheap as runs and list.
  pub(crate) fn cheapest_is_bits(self) -> bool {
    self.count > 0 && self.cheapest() == KeptKind::Bits
  }

  /// Combines `self` with a strictly higher non-empty ascending window `added`.
  fn merged(self, added: KeptStats) -> KeptStats {
    if self.count == 0 {
      return added;
    }
    let joins = added.first == self.last.saturating_add(1);
    KeptStats {
      runs: self
        .runs
        .saturating_add(added.runs)
        .saturating_sub(u64::from(joins)),
      count: self.count.saturating_add(added.count),
      first: self.first,
      last: added.last,
    }
  }

  /// Updates stats in O(1) after inserting a new `position` whose neighbor bits are `left` and
  /// `right`.
  pub(crate) fn record_insert_bit(&mut self, position: u64, left: bool, right: bool) {
    if self.count == 0 {
      *self = KeptStats {
        runs: 1,
        count: 1,
        first: position,
        last: position,
      };
      return;
    }
    self.count = self.count.saturating_add(1);
    self.first = self.first.min(position);
    self.last = self.last.max(position);
    self.runs = match (left, right) {
      (true, true) => self.runs.saturating_sub(1),
      (false, false) => self.runs.saturating_add(1),
      _ => self.runs,
    };
  }
}

/// Admission hook for [`Sieve`]: reserves exact backing `Vec` capacity before every allocation or
/// growth, and holds temporary conversion overlap until the old buffer drops.
pub(crate) trait SieveReserve {
  /// Refusal type returned when admission denies room.
  type Error;

  /// Reserves permanent capacity so the kept buffer can hold `capacity_bytes`.
  fn reserve_kept(&mut self, capacity_bytes: u64) -> Result<(), Self::Error>;

  /// Reserves temporary overlap while a conversion holds `old_bytes` alongside `new_bytes`.
  fn begin_convert(&mut self, old_bytes: u64, new_bytes: u64) -> Result<(), Self::Error>;

  /// Releases the temporary overlap held since [`Self::begin_convert`] once the old buffer drops.
  fn finish_convert(&mut self);
}

/// Outcome of one bounded step searching for the next source position at or after `from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NextStep {
  /// Found the least source position at or after `from`.
  Found(u64),
  /// Scanned one container of empty words without finding a bit; resume at the given position.
  Gap(u64),
  /// No source position exists at or after `from`.
  End,
}

/// Outcome of one bounded step keeping a window in [`Sieve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeepStep {
  /// Spent one bounded turn advancing a representation conversion; call again with the same window.
  More,
  /// Kept the window up to the returned exclusive end position.
  Done(u64),
}

/// Backing storage for the positions kept by a [`Sieve`], independent of the source's form.
#[derive(Debug, Default)]
enum KeptForm {
  #[default]
  Empty,
  Runs(Vec<(u64, u64)>),
  List(Vec<u64>),
  Bits {
    /// First kept word's lowest position (anchored at the first kept word, never the source's).
    start: u64,
    /// Words from `start` through the word holding `stats.last`.
    words: Vec<u64>,
  },
}

impl KeptForm {
  /// Exact heap bytes currently retained by the backing `Vec`.
  fn capacity_bytes(&self) -> u64 {
    match self {
      KeptForm::Empty => 0,
      KeptForm::Runs(runs) => RUN_BYTES.saturating_mul(crate::to_u64(runs.capacity())),
      KeptForm::List(list) => WORD_BYTES.saturating_mul(crate::to_u64(list.capacity())),
      KeptForm::Bits { words, .. } => WORD_BYTES.saturating_mul(crate::to_u64(words.capacity())),
    }
  }

  /// Kind of a populated form; `None` when empty.
  fn kind(&self) -> Option<KeptKind> {
    match self {
      KeptForm::Empty => None,
      KeptForm::Runs(_) => Some(KeptKind::Runs),
      KeptForm::List(_) => Some(KeptKind::List),
      KeptForm::Bits { .. } => Some(KeptKind::Bits),
    }
  }
}

/// Incremental bounded conversion between two [`KeptForm`]s, advancing at most [`WINDOW_WORDS`]
/// words or entries per turn so no single turn scans an unbounded buffer.
#[derive(Debug)]
struct Converting {
  /// Previous representation being drained.
  from: KeptForm,
  /// Cursor in `from` (word index, run index, or list index).
  at: usize,
  /// Open run start for `Bits -> Runs`, or next position inside `runs[at]` for `Runs -> List`/`Bits`.
  cursor: Option<u64>,
  /// Final word count for `-> Bits` targets so zero-extension stays bounded per turn.
  target_words: usize,
  /// Pre-sized destination representation being filled.
  into: KeptForm,
}

impl Converting {
  /// Exact heap bytes retained by both buffers while the conversion is active.
  #[cfg(test)]
  fn capacity_bytes(&self) -> u64 {
    self
      .from
      .capacity_bytes()
      .saturating_add(self.into.capacity_bytes())
  }

  /// Advances the conversion by at most [`WINDOW_WORDS`] units; returns `true` once complete.
  fn step(&mut self) -> bool {
    match (&self.from, &mut self.into) {
      (KeptForm::Bits { start, words }, KeptForm::Runs(dst)) => {
        convert_bits_to_runs(*start, words, &mut self.at, &mut self.cursor, dst)
      }
      (KeptForm::Bits { start, words }, KeptForm::List(dst)) => {
        convert_bits_to_list(*start, words, &mut self.at, dst)
      }
      (KeptForm::Runs(src), KeptForm::Bits { start, words }) => convert_runs_to_bits(
        src,
        &mut self.at,
        &mut self.cursor,
        self.target_words,
        *start,
        words,
      ),
      (KeptForm::Runs(src), KeptForm::List(dst)) => {
        convert_runs_to_list(src, &mut self.at, &mut self.cursor, dst)
      }
      (KeptForm::List(src), KeptForm::Runs(dst)) => convert_list_to_runs(src, &mut self.at, dst),
      (KeptForm::List(src), KeptForm::Bits { start, words }) => {
        convert_list_to_bits(src, &mut self.at, self.target_words, *start, words)
      }
      _ => true,
    }
  }
}

/// Summary of the source positions falling inside one `[from, end)` container window.
#[derive(Clone, Copy)]
struct WindowSummary {
  /// Exact stats of the positions inside `[from, end)`.
  stats: KeptStats,
  /// Index slice bounds in `source` (first run index for `Runs`, `low..high` for `List`, or
  /// non-zero word range `first_nz..=last_nz` for `Bits`).
  lo: usize,
  hi: usize,
}

/// A set's positions kept a window at a time (A-639: a per-object filter decides a run of one type whole, and a landing
/// gives each type's objects one run): the set is owned in its original form while what is kept adapts dynamically to
/// output growth, anchored at the first kept word, reserving exact backing capacity before every allocation, and
/// tracking exact settlement statistics incrementally so closing never scans the whole table.
#[derive(Debug, Default)]
pub(crate) struct Sieve {
  /// Input set being sieved, never mutated.
  source: Form,
  /// Upper bound on the highest word index in `source` (O(1) at construction), clamping bitmap growth.
  source_max_word: Option<u64>,
  /// Upper bound on list length when `source` is a list.
  source_max_list: Option<usize>,
  /// Kept positions in their dynamically chosen form.
  kept: KeptForm,
  /// Exact incremental stats for `kept` (preserved across any in-progress conversion).
  stats: KeptStats,
  /// Active bounded conversion, if one is in flight.
  converting: Option<Converting>,
}

impl Sieve {
  /// The sieve of `source`, nothing kept yet.
  pub(crate) fn of(source: Positions) -> Sieve {
    let (source_max_word, source_max_list) = match &source.form {
      Form::Runs(runs) => (
        runs
          .last()
          .map(|&(_, end)| end.saturating_sub(1) / WORD_BITS),
        None,
      ),
      Form::List(list) => (list.last().map(|&last| last / WORD_BITS), Some(list.len())),
      Form::Bits { start, words } => (
        (!words.is_empty()).then(|| {
          (*start / WORD_BITS).saturating_add(crate::to_u64(words.len()).saturating_sub(1))
        }),
        None,
      ),
    };
    Sieve {
      source: source.form,
      source_max_word,
      source_max_list,
      kept: KeptForm::Empty,
      stats: KeptStats::default(),
      converting: None,
    }
  }

  /// Searches up to one container ([`WINDOW_WORDS`] bitmap words) for the least source position at
  /// or after `from`, returning [`NextStep::Gap`] so callers carry a cursor across turns.
  pub(crate) fn next_step(&self, from: u64) -> NextStep {
    match &self.source {
      Form::Runs(runs) => runs_next_from(runs, from).map_or(NextStep::End, NextStep::Found),
      Form::List(list) => list_next_from(list, from).map_or(NextStep::End, NextStep::Found),
      Form::Bits { start, words } => bit_from_bounded(*start, words, from),
    }
  }

  /// Whether a bounded representation conversion is currently in flight.
  pub(crate) fn is_converting(&self) -> bool {
    self.converting.is_some()
  }

  /// Whether closing the sieve requires a bounded settlement conversion before [`Self::finish`].
  pub(crate) fn needs_settle(&self) -> bool {
    self.converting.is_some()
      || self
        .kept
        .kind()
        .is_some_and(|kind| kind != self.stats.cheapest())
  }

  /// Keeps the set's positions from `from` up to `to`, or up to the end of `from`'s container
  /// where that comes first (`from` is past every position kept before), reserving exact capacity
  /// through `reserve` before allocating.
  pub(crate) fn keep_step<R: SieveReserve>(
    &mut self,
    from: u64,
    to: u64,
    reserve: &mut R,
  ) -> Result<KeepStep, R::Error> {
    if self.converting.is_some() {
      self.advance_converting(reserve);
      return Ok(KeepStep::More);
    }
    let end = to.min(container_end(from));
    let Some(summary) = summarize_window(&self.source, (from, end)) else {
      return Ok(KeepStep::Done(end));
    };
    let proj = self.stats.merged(summary.stats);
    if !self.prepare_form(proj, reserve)? {
      return Ok(KeepStep::More);
    }
    write_window(&self.source, summary, (from, end), &mut self.kept);
    self.stats = proj;
    Ok(KeepStep::Done(end))
  }

  /// Advances bounded post-filter settlement by at most one container; returns `Ok(true)` once
  /// [`Self::finish`] can hand over the kept set in O(1) without scanning.
  pub(crate) fn settle_step<R: SieveReserve>(&mut self, reserve: &mut R) -> Result<bool, R::Error> {
    if self.converting.is_some() {
      return Ok(self.advance_converting(reserve));
    }
    let Some(current) = self.kept.kind() else {
      return Ok(true);
    };
    let target = self.stats.cheapest();
    if current == target {
      return Ok(true);
    }
    let target_cap = self.exact_len_for(target, self.stats);
    self.begin_conversion(target, target_cap, self.stats, reserve)?;
    Ok(self.advance_converting(reserve))
  }

  /// Exact retained heap bytes of the kept storage (including any active conversion buffer).
  #[cfg(test)]
  pub(crate) fn kept_bytes(&self) -> u64 {
    self.kept.capacity_bytes().saturating_add(
      self
        .converting
        .as_ref()
        .map_or(0, Converting::capacity_bytes),
    )
  }

  /// Consumes the sieve and returns what was kept in O(1) (zero word visits), paired with exact
  /// [`KeptStats`] when the output is a trimmed cheapest bit table.
  pub(crate) fn finish(self) -> (Positions, Option<KeptStats>) {
    match self.kept {
      KeptForm::Empty => (Positions::new(), None),
      KeptForm::Runs(runs) => (
        Positions {
          form: Form::Runs(runs),
        },
        None,
      ),
      KeptForm::List(list) => (
        Positions {
          form: Form::List(list),
        },
        None,
      ),
      KeptForm::Bits { start, words } => {
        let tracked = self.stats.cheapest_is_bits().then_some(self.stats);
        (Positions::from_settled_bits(start, words), tracked)
      }
    }
  }

  /// Ensures `self.kept` has capacity in its chosen form for `proj`, returning `Ok(false)` when a
  /// multi-turn conversion was started and needs another unit before writing the window.
  fn prepare_form<R: SieveReserve>(
    &mut self,
    proj: KeptStats,
    reserve: &mut R,
  ) -> Result<bool, R::Error> {
    if matches!(self.kept, KeptForm::Empty) {
      let kind = proj.cheapest();
      let cap = self.exact_len_for(kind, proj);
      self.init_empty(kind, cap, proj.first, reserve)?;
      return Ok(true);
    }
    let (cur_kind, cur_cap, needed) = self.current_capacity_need(proj);
    if needed <= cur_cap {
      return Ok(true);
    }
    let cur_next_cap = grow_cap(cur_cap, needed, self.max_cap_for(cur_kind, proj));
    let cur_next_bytes = elem_bytes(cur_kind).saturating_mul(crate::to_u64(cur_next_cap));
    if let Some((alt_kind, alt_cap)) = self.cheaper_alternative(cur_kind, cur_next_bytes, proj) {
      return self.switch_for_growth(alt_kind, alt_cap, proj, reserve);
    }
    reserve.reserve_kept(cur_next_bytes)?;
    grow_kept_in_place(&mut self.kept, cur_next_cap);
    Ok(true)
  }

  /// Initializes an empty kept buffer into `kind` with exact capacity `cap`, reserving first.
  fn init_empty<R: SieveReserve>(
    &mut self,
    kind: KeptKind,
    cap: usize,
    first: u64,
    reserve: &mut R,
  ) -> Result<(), R::Error> {
    let bytes = elem_bytes(kind).saturating_mul(crate::to_u64(cap));
    reserve.reserve_kept(bytes)?;
    self.kept = allocate_kept(kind, cap, first);
    Ok(())
  }

  /// Current form's kind, retained capacity, and required length for `proj`.
  fn current_capacity_need(&self, proj: KeptStats) -> (KeptKind, usize, usize) {
    match &self.kept {
      KeptForm::Runs(runs) => (KeptKind::Runs, runs.capacity(), to_usize(proj.runs)),
      KeptForm::List(list) => (KeptKind::List, list.capacity(), to_usize(proj.count)),
      KeptForm::Bits { words, .. } => (
        KeptKind::Bits,
        words.capacity(),
        to_usize(proj.span_words()),
      ),
      KeptForm::Empty => (KeptKind::Runs, 0, 0),
    }
  }

  /// Strict capacity ceiling for `kind` given `proj.first` and `source`'s known bounds.
  fn max_cap_for(&self, kind: KeptKind, proj: KeptStats) -> usize {
    match kind {
      KeptKind::Runs => usize::MAX,
      KeptKind::List => self.source_max_list.unwrap_or(usize::MAX),
      KeptKind::Bits => self.source_max_word.map_or(usize::MAX, |max_w| {
        to_usize(
          max_w
            .saturating_sub(proj.first / WORD_BITS)
            .saturating_add(1),
        )
      }),
    }
  }

  /// Exact element or word count required for `kind` to represent `stats`.
  fn exact_len_for(&self, kind: KeptKind, stats: KeptStats) -> usize {
    match kind {
      KeptKind::Runs => to_usize(stats.runs),
      KeptKind::List => to_usize(stats.count),
      KeptKind::Bits => to_usize(stats.span_words()),
    }
  }

  /// Finds the strictly cheapest alternative form whose allocated capacity bytes beat
  /// `cur_next_bytes`, ensuring geometric headroom so repeated growth never thrashes.
  fn cheaper_alternative(
    &self,
    cur_kind: KeptKind,
    cur_next_bytes: u64,
    proj: KeptStats,
  ) -> Option<(KeptKind, usize)> {
    let mut best: Option<(KeptKind, usize, u64)> = None;
    for kind in [KeptKind::Runs, KeptKind::List, KeptKind::Bits] {
      if kind == cur_kind {
        continue;
      }
      let existing = self.exact_len_for(kind, self.stats);
      let needed = self.exact_len_for(kind, proj);
      let cap = grow_cap(existing, needed, self.max_cap_for(kind, proj));
      let bytes = elem_bytes(kind).saturating_mul(crate::to_u64(cap));
      if bytes < cur_next_bytes && best.is_none_or(|(_, _, prev)| bytes < prev) {
        best = Some((kind, cap, bytes));
      }
    }
    best.map(|(kind, cap, _)| (kind, cap))
  }

  /// Switches from `self.kept` into `alt_kind` with capacity `alt_cap`, reusing a single-word
  /// bitmap's `Vec<u64>` in place when converting to `List` and bounding larger conversions.
  fn switch_for_growth<R: SieveReserve>(
    &mut self,
    alt_kind: KeptKind,
    alt_cap: usize,
    proj: KeptStats,
    reserve: &mut R,
  ) -> Result<bool, R::Error> {
    if alt_kind == KeptKind::List
      && let KeptForm::Bits { start, words } = &self.kept
      && words.len() == 1
    {
      let start = *start;
      return self.reuse_single_word_as_list(start, alt_cap, reserve);
    }
    self.begin_conversion(alt_kind, alt_cap, proj, reserve)?;
    self.advance_converting(reserve);
    Ok(false)
  }

  /// Reuses a 1-word bitmap buffer in place as a sorted list with zero temporary double allocation.
  fn reuse_single_word_as_list<R: SieveReserve>(
    &mut self,
    start: u64,
    alt_cap: usize,
    reserve: &mut R,
  ) -> Result<bool, R::Error> {
    let KeptForm::Bits { words, .. } = &mut self.kept else {
      return Ok(true);
    };
    let word = words.first().copied().unwrap_or(0);
    if alt_cap > words.capacity() {
      let bytes = WORD_BYTES.saturating_mul(crate::to_u64(alt_cap));
      reserve.reserve_kept(bytes)?;
      words.reserve_exact(alt_cap.saturating_sub(words.len()));
    }
    let mut list = core::mem::take(words);
    list.clear();
    push_word_bits(start, word, &mut list);
    self.kept = KeptForm::List(list);
    Ok(true)
  }

  /// Reserves conversion overlap and installs a [`Converting`] state without mutating `self.kept`
  /// on refusal.
  fn begin_conversion<R: SieveReserve>(
    &mut self,
    target: KeptKind,
    target_cap: usize,
    target_stats: KeptStats,
    reserve: &mut R,
  ) -> Result<(), R::Error> {
    let old_bytes = self.kept.capacity_bytes();
    let new_bytes = elem_bytes(target).saturating_mul(crate::to_u64(target_cap));
    reserve.begin_convert(old_bytes, new_bytes)?;
    let into = allocate_kept(target, target_cap, target_stats.first);
    let from = core::mem::take(&mut self.kept);
    self.converting = Some(Converting {
      from,
      at: 0,
      cursor: None,
      target_words: to_usize(self.stats.span_words()),
      into,
    });
    Ok(())
  }

  /// Steps an active conversion once, installing the new buffer and releasing overlap if finished.
  fn advance_converting<R: SieveReserve>(&mut self, reserve: &mut R) -> bool {
    let Some(conv) = &mut self.converting else {
      return true;
    };
    if !conv.step() {
      return false;
    }
    if let Some(finished) = self.converting.take() {
      let Converting { from, into, .. } = finished;
      drop(from);
      reserve.finish_convert();
      self.kept = into;
    }
    true
  }
}

/// Bytes per entry for `kind`.
fn elem_bytes(kind: KeptKind) -> u64 {
  match kind {
    KeptKind::Runs => RUN_BYTES,
    KeptKind::List | KeptKind::Bits => WORD_BYTES,
  }
}

/// Saturating `u64 -> usize` conversion for buffer sizes.
fn to_usize(value: u64) -> usize {
  usize::try_from(value).unwrap_or(usize::MAX)
}

/// Geometric growth capacity for `needed`, clamped at `max_cap` once `current` is non-zero.
fn grow_cap(current: usize, needed: usize, max_cap: usize) -> usize {
  if needed <= current {
    return current;
  }
  if current == 0 {
    return needed;
  }
  let ceiling = max_cap.max(needed);
  current.saturating_mul(2).max(needed).min(ceiling)
}

/// Allocates an empty [`KeptForm`] of `kind` with exact capacity `cap`, anchored at `first`'s word.
fn allocate_kept(kind: KeptKind, cap: usize, first: u64) -> KeptForm {
  match kind {
    KeptKind::Runs => KeptForm::Runs(Vec::with_capacity(cap)),
    KeptKind::List => KeptForm::List(Vec::with_capacity(cap)),
    KeptKind::Bits => KeptForm::Bits {
      start: first.saturating_sub(first % WORD_BITS),
      words: Vec::with_capacity(cap),
    },
  }
}

/// Reserves exact capacity `target_cap` on `kept`'s backing `Vec` after admission approved it.
fn grow_kept_in_place(kept: &mut KeptForm, target_cap: usize) {
  match kept {
    KeptForm::Runs(runs) => runs.reserve_exact(target_cap.saturating_sub(runs.len())),
    KeptForm::List(list) => list.reserve_exact(target_cap.saturating_sub(list.len())),
    KeptForm::Bits { words, .. } => words.reserve_exact(target_cap.saturating_sub(words.len())),
    KeptForm::Empty => {}
  }
}

/// Summarizes `source`'s positions inside `[from, to)` without allocating.
fn summarize_window(source: &Form, (from, to): (u64, u64)) -> Option<WindowSummary> {
  if to <= from {
    return None;
  }
  match source {
    Form::Runs(runs) => summarize_runs_window(runs, (from, to)),
    Form::List(list) => summarize_list_window(list, (from, to)),
    Form::Bits { start, words } => summarize_bits_window(*start, words, (from, to)),
  }
}

/// Summarizes clipped runs of `source` inside `[from, to)`.
fn summarize_runs_window(source: &[(u64, u64)], (from, to): (u64, u64)) -> Option<WindowSummary> {
  let lo = source.partition_point(|run| run.1 <= from);
  let mut stats = KeptStats::default();
  let mut hi = lo;
  for &(start, end) in source.get(lo..).unwrap_or_default() {
    if start >= to {
      break;
    }
    let (low, high) = (start.max(from), end.min(to));
    if low < high {
      let run_stats = KeptStats {
        runs: 1,
        count: high.saturating_sub(low),
        first: low,
        last: high.saturating_sub(1),
      };
      stats = stats.merged(run_stats);
    }
    hi = hi.saturating_add(1);
  }
  (stats.count > 0).then_some(WindowSummary { stats, lo, hi })
}

/// Summarizes listed positions of `source` inside `[from, to)`.
fn summarize_list_window(source: &[u64], (from, to): (u64, u64)) -> Option<WindowSummary> {
  let lo = source.partition_point(|held| *held < from);
  let hi = source.partition_point(|held| *held < to);
  let slice = source.get(lo..hi)?;
  let (&first, &last) = (slice.first()?, slice.last()?);
  let breaks = slice
    .windows(2)
    .filter(|pair| matches!(pair, [left, right] if right.saturating_sub(*left) > 1))
    .count();
  let stats = KeptStats {
    runs: crate::to_u64(breaks).saturating_add(1),
    count: crate::to_u64(slice.len()),
    first,
    last,
  };
  Some(WindowSummary { stats, lo, hi })
}

/// Masked word slice parameters for `[from, to)` within a bit table starting at `start`.
fn bits_window_range(
  start: u64,
  len: usize,
  (from, to): (u64, u64),
) -> Option<(usize, usize, u64, u64)> {
  let past = start.saturating_add(crate::to_u64(len).saturating_mul(WORD_BITS));
  let (from, to) = (from.max(start), to.min(past));
  if to <= from {
    return None;
  }
  let (first, last) = (
    from.saturating_sub(start),
    to.saturating_sub(1).saturating_sub(start),
  );
  let (w_lo, w_hi) = (
    usize::try_from(first / WORD_BITS).ok()?,
    usize::try_from(last / WORD_BITS).ok()?,
  );
  Some((w_lo, w_hi, first % WORD_BITS, last % WORD_BITS))
}

/// Mask for word `at` inside `[w_lo, w_hi]` with low/high bit offsets `(low_bit, high_bit)`.
fn window_word_mask(at: usize, w_lo: usize, w_hi: usize, low_bit: u64, high_bit: u64) -> u64 {
  let low = if at == w_lo { low_bit } else { 0 };
  let high = if at == w_hi {
    high_bit
  } else {
    WORD_BITS.saturating_sub(1)
  };
  mask(low, high)
}

/// Summarizes masked bit-table words of `source` inside `[from, to)` (at most one container).
fn summarize_bits_window(start: u64, source: &[u64], bounds: (u64, u64)) -> Option<WindowSummary> {
  let (w_lo, w_hi, low_bit, high_bit) = bits_window_range(start, source.len(), bounds)?;
  let slice = source.get(w_lo..=w_hi)?;
  let mut stats = KeptStats::default();
  let mut first_nz: Option<usize> = None;
  let mut last_nz = w_lo;
  for (off, &raw) in slice.iter().enumerate() {
    let at = w_lo.saturating_add(off);
    let masked = raw & window_word_mask(at, w_lo, w_hi, low_bit, high_bit);
    if masked == 0 {
      continue;
    }
    first_nz.get_or_insert(at);
    last_nz = at;
    let base = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
    stats = stats.merged(word_stats(base, masked));
  }
  let lo = first_nz?;
  Some(WindowSummary {
    stats,
    lo,
    hi: last_nz,
  })
}

/// Exact [`KeptStats`] for a single non-zero `word` whose bit 0 sits at `base`.
fn word_stats(base: u64, word: u64) -> KeptStats {
  let last_bit = u64::BITS
    .saturating_sub(1)
    .saturating_sub(word.leading_zeros());
  let starts = word & !(word << 1);
  KeptStats {
    runs: u64::from(starts.count_ones()),
    count: u64::from(word.count_ones()),
    first: base.saturating_add(u64::from(word.trailing_zeros())),
    last: base.saturating_add(u64::from(last_bit)),
  }
}

/// Writes `source`'s positions in `summary` (`[from, to)`) into pre-sized `kept`.
fn write_window(source: &Form, summary: WindowSummary, bounds: (u64, u64), kept: &mut KeptForm) {
  match kept {
    KeptForm::Runs(dst) => write_into_runs(source, summary, bounds, dst),
    KeptForm::List(dst) => write_into_list(source, summary, bounds, dst),
    KeptForm::Bits { start, words } => write_into_bits(source, summary, bounds, *start, words),
    KeptForm::Empty => {}
  }
}

/// Appends one clipped run `(low, high)` into `dst`, coalescing with the previous run when adjacent.
fn push_run(dst: &mut Vec<(u64, u64)>, low: u64, high: u64) {
  match dst.last_mut() {
    _ if high <= low => {}
    Some(last) if last.1 == low => last.1 = high,
    _ => dst.push((low, high)),
  }
}

/// Appends `summary`'s positions from `source` into `KeptForm::Runs`.
fn write_into_runs(
  source: &Form,
  summary: WindowSummary,
  (from, to): (u64, u64),
  dst: &mut Vec<(u64, u64)>,
) {
  match source {
    Form::Runs(runs) => {
      for &(start, end) in runs.get(summary.lo..summary.hi).unwrap_or_default() {
        push_run(dst, start.max(from), end.min(to));
      }
    }
    Form::List(list) => {
      for &pos in list.get(summary.lo..summary.hi).unwrap_or_default() {
        push_run(dst, pos, pos.saturating_add(1));
      }
    }
    Form::Bits { start, words } => {
      let Some((w_lo, w_hi, low_bit, high_bit)) =
        bits_window_range(*start, words.len(), (from, to))
      else {
        return;
      };
      let mut open: Option<u64> = None;
      for at in summary.lo..=summary.hi {
        let raw = words.get(at).copied().unwrap_or(0);
        let masked = raw & window_word_mask(at, w_lo, w_hi, low_bit, high_bit);
        let base = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
        extract_word_runs(base, masked, &mut open, dst);
      }
      if let Some(run_start) = open {
        let end_pos = start.saturating_add(
          crate::to_u64(summary.hi)
            .saturating_add(1)
            .saturating_mul(WORD_BITS),
        );
        push_run(dst, run_start, end_pos);
      }
    }
  }
}

/// Appends `summary`'s positions from `source` into `KeptForm::List`.
fn write_into_list(
  source: &Form,
  summary: WindowSummary,
  (from, to): (u64, u64),
  dst: &mut Vec<u64>,
) {
  match source {
    Form::Runs(runs) => {
      for &(start, end) in runs.get(summary.lo..summary.hi).unwrap_or_default() {
        dst.extend(start.max(from)..end.min(to));
      }
    }
    Form::List(list) => dst.extend_from_slice(list.get(summary.lo..summary.hi).unwrap_or_default()),
    Form::Bits { start, words } => {
      let Some((w_lo, w_hi, low_bit, high_bit)) =
        bits_window_range(*start, words.len(), (from, to))
      else {
        return;
      };
      for at in summary.lo..=summary.hi {
        let raw = words.get(at).copied().unwrap_or(0);
        let masked = raw & window_word_mask(at, w_lo, w_hi, low_bit, high_bit);
        let base = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
        push_word_bits(base, masked, dst);
      }
    }
  }
}

/// Appends `summary`'s positions from `source` into `KeptForm::Bits` anchored at `kept_start`.
fn write_into_bits(
  source: &Form,
  summary: WindowSummary,
  (from, to): (u64, u64),
  kept_start: u64,
  dst: &mut Vec<u64>,
) {
  let needed = to_usize(
    (summary.stats.last / WORD_BITS)
      .saturating_sub(kept_start / WORD_BITS)
      .saturating_add(1),
  );
  if dst.len() < needed {
    dst.resize(needed, 0);
  }
  match source {
    Form::Runs(runs) => {
      for &(start, end) in runs.get(summary.lo..summary.hi).unwrap_or_default() {
        fill(dst, kept_start, (start.max(from), end.min(to)));
      }
    }
    Form::List(list) => {
      for &pos in list.get(summary.lo..summary.hi).unwrap_or_default() {
        set_existing_bit(dst, kept_start, pos);
      }
    }
    Form::Bits { start, words } => {
      or_bits_window(*start, words, summary, (from, to), kept_start, dst);
    }
  }
}

/// ORs masked source words `summary.lo..=summary.hi` into `dst` shifted to `kept_start`.
fn or_bits_window(
  src_start: u64,
  src_words: &[u64],
  summary: WindowSummary,
  bounds: (u64, u64),
  kept_start: u64,
  dst: &mut [u64],
) {
  let Some((w_lo, w_hi, low_bit, high_bit)) = bits_window_range(src_start, src_words.len(), bounds)
  else {
    return;
  };
  let Ok(shift) = usize::try_from(kept_start.saturating_sub(src_start) / WORD_BITS) else {
    return;
  };
  for at in summary.lo..=summary.hi {
    let raw = src_words.get(at).copied().unwrap_or(0);
    let masked = raw & window_word_mask(at, w_lo, w_hi, low_bit, high_bit);
    if let Some(slot) = at.checked_sub(shift).and_then(|idx| dst.get_mut(idx)) {
      *slot |= masked;
    }
  }
}

/// Sets `position`'s bit inside pre-sized `words` starting at `start`.
fn set_existing_bit(words: &mut [u64], start: u64, position: u64) {
  let offset = position.saturating_sub(start);
  if let Ok(idx) = usize::try_from(offset / WORD_BITS)
    && let Some(slot) = words.get_mut(idx)
  {
    *slot |= 1u64 << (offset % WORD_BITS);
  }
}

/// Appends every set bit position of `word` (whose bit 0 sits at `base`) to `dst`.
fn push_word_bits(base: u64, mut word: u64, dst: &mut Vec<u64>) {
  while word != 0 {
    let bit = u64::from(word.trailing_zeros());
    word &= word.wrapping_sub(1);
    dst.push(base.saturating_add(bit));
  }
}

/// Feeds one `word` at `base` into `open` and `dst`, coalescing with the previous run when adjacent.
fn extract_word_runs(base: u64, word: u64, open: &mut Option<u64>, dst: &mut Vec<(u64, u64)>) {
  let mut bit = 0_u64;
  while bit < WORD_BITS {
    let rest = word
      .checked_shr(u32::try_from(bit).unwrap_or(u32::MAX))
      .unwrap_or(0);
    match *open {
      Some(from) => {
        bit = bit
          .saturating_add(u64::from(rest.trailing_ones()))
          .min(WORD_BITS);
        if bit < WORD_BITS {
          push_run(dst, from, base.saturating_add(bit));
          *open = None;
        }
      }
      None if rest == 0 => break,
      None => {
        bit = bit.saturating_add(u64::from(rest.trailing_zeros()));
        *open = Some(base.saturating_add(bit));
      }
    }
  }
}

/// Converts at most [`WINDOW_WORDS`] words of `Bits` into `Runs`.
fn convert_bits_to_runs(
  start: u64,
  src: &[u64],
  at: &mut usize,
  open: &mut Option<u64>,
  dst: &mut Vec<(u64, u64)>,
) -> bool {
  let end = (*at).saturating_add(WINDOW_WORDS).min(src.len());
  for (off, &word) in src.get(*at..end).unwrap_or_default().iter().enumerate() {
    let idx = (*at).saturating_add(off);
    let base = start.saturating_add(crate::to_u64(idx).saturating_mul(WORD_BITS));
    extract_word_runs(base, word, open, dst);
  }
  *at = end;
  if *at >= src.len() {
    if let Some(from) = open.take() {
      let limit = start.saturating_add(crate::to_u64(src.len()).saturating_mul(WORD_BITS));
      push_run(dst, from, limit);
    }
    return true;
  }
  false
}

/// Converts at most [`WINDOW_WORDS`] words of `Bits` into `List`.
fn convert_bits_to_list(start: u64, src: &[u64], at: &mut usize, dst: &mut Vec<u64>) -> bool {
  let end = (*at).saturating_add(WINDOW_WORDS).min(src.len());
  for (off, &word) in src.get(*at..end).unwrap_or_default().iter().enumerate() {
    let idx = (*at).saturating_add(off);
    let base = start.saturating_add(crate::to_u64(idx).saturating_mul(WORD_BITS));
    push_word_bits(base, word, dst);
  }
  *at = end;
  *at >= src.len()
}

/// Converts at most [`WINDOW_WORDS`] runs or target words of `Runs` into `Bits`.
fn convert_runs_to_bits(
  src: &[(u64, u64)],
  at: &mut usize,
  cursor: &mut Option<u64>,
  target_words: usize,
  dst_start: u64,
  dst: &mut Vec<u64>,
) -> bool {
  let mut cur_end = dst_start.saturating_add(crate::to_u64(dst.len()).saturating_mul(WORD_BITS));
  let needs_words = src
    .get(*at)
    .is_none_or(|run| cursor.unwrap_or(run.0) >= cur_end);
  if needs_words && dst.len() < target_words {
    let next_len = dst.len().saturating_add(WINDOW_WORDS).min(target_words);
    dst.resize(next_len, 0);
    cur_end = dst_start.saturating_add(crate::to_u64(next_len).saturating_mul(WORD_BITS));
  }
  let mut budget = WINDOW_WORDS;
  while budget > 0
    && let Some(&(start, end)) = src.get(*at)
  {
    let low = cursor.unwrap_or(start);
    if low >= cur_end {
      break;
    }
    let high = end.min(cur_end);
    fill(dst, dst_start, (low, high));
    budget = budget.saturating_sub(1);
    if high >= end {
      *at = at.saturating_add(1);
      *cursor = None;
    } else {
      *cursor = Some(high);
      break;
    }
  }
  *at >= src.len() && dst.len() >= target_words
}

/// Converts at most [`WINDOW_WORDS`] positions of `Runs` into `List`.
fn convert_runs_to_list(
  src: &[(u64, u64)],
  at: &mut usize,
  cursor: &mut Option<u64>,
  dst: &mut Vec<u64>,
) -> bool {
  let mut left = WINDOW_WORDS;
  while left > 0
    && let Some(&(start, end)) = src.get(*at)
  {
    let pos = cursor.unwrap_or(start);
    let take = end.saturating_sub(pos).min(crate::to_u64(left));
    let next = pos.saturating_add(take);
    dst.extend(pos..next);
    left = left.saturating_sub(to_usize(take));
    if next >= end {
      *at = at.saturating_add(1);
      *cursor = None;
    } else {
      *cursor = Some(next);
    }
  }
  *at >= src.len()
}

/// Converts at most [`WINDOW_WORDS`] entries of `List` into `Runs`.
fn convert_list_to_runs(src: &[u64], at: &mut usize, dst: &mut Vec<(u64, u64)>) -> bool {
  let end = (*at).saturating_add(WINDOW_WORDS).min(src.len());
  for &pos in src.get(*at..end).unwrap_or_default() {
    push_run(dst, pos, pos.saturating_add(1));
  }
  *at = end;
  *at >= src.len()
}

/// Converts at most [`WINDOW_WORDS`] entries or target words of `List` into `Bits`.
fn convert_list_to_bits(
  src: &[u64],
  at: &mut usize,
  target_words: usize,
  dst_start: u64,
  dst: &mut Vec<u64>,
) -> bool {
  let mut cur_end = dst_start.saturating_add(crate::to_u64(dst.len()).saturating_mul(WORD_BITS));
  if src.get(*at).is_none_or(|&pos| pos >= cur_end) && dst.len() < target_words {
    let next_len = dst.len().saturating_add(WINDOW_WORDS).min(target_words);
    dst.resize(next_len, 0);
    cur_end = dst_start.saturating_add(crate::to_u64(next_len).saturating_mul(WORD_BITS));
  }
  let mut budget = WINDOW_WORDS;
  while budget > 0
    && let Some(&pos) = src.get(*at)
  {
    if pos >= cur_end {
      break;
    }
    set_existing_bit(dst, dst_start, pos);
    *at = at.saturating_add(1);
    budget = budget.saturating_sub(1);
  }
  *at >= src.len() && dst.len() >= target_words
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

/// Bounded bit-table scan for the least set bit at or after `from`, inspecting at most
/// [`WINDOW_WORDS`] words before returning [`NextStep::Gap`] with the resume cursor.
fn bit_from_bounded(start: u64, words: &[u64], from: u64) -> NextStep {
  let offset = from.saturating_sub(start);
  let Ok(mut at) = usize::try_from(offset / WORD_BITS) else {
    return NextStep::End;
  };
  let limit = at.saturating_add(WINDOW_WORDS).min(words.len());
  let mut bit_mask = u64::MAX << (offset % WORD_BITS);
  while at < limit {
    let word = words.get(at).copied().unwrap_or(0);
    let held = word & bit_mask;
    if held != 0 {
      let word_start = start.saturating_add(crate::to_u64(at).saturating_mul(WORD_BITS));
      return NextStep::Found(word_start.saturating_add(u64::from(held.trailing_zeros())));
    }
    bit_mask = u64::MAX;
    at = at.saturating_add(1);
  }
  if limit >= words.len() {
    return NextStep::End;
  }
  match start.checked_add(crate::to_u64(limit).saturating_mul(WORD_BITS)) {
    Some(resume) => NextStep::Gap(resume),
    None => NextStep::End,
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

/// First position and exclusive end of a bit table without scanning interior words.
fn bits_bounds(start: u64, words: &[u64]) -> Option<(u64, u64)> {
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
  Some((first, last.saturating_add(1)))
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
        let mut reserve = TestReserve::new(u64::MAX);
        for from in [0, 65_535, 65_536, 131_071, 199_999] {
          prop_assert_eq!(next_all(&sieve, from), model.range(from..).next().copied());
        }
        for &(from, to, kept) in windows.iter().filter(|window| window.2) {
          let mut at = from;
          while at < to {
            let end = keep_window(&mut sieve, at, to, &mut reserve).unwrap();
            prop_assert!(at < end && end <= to && end - at <= super::WINDOW_POSITIONS, "{} {} {}", at, end, to);
            if end < to {
              prop_assert_eq!(end % super::WINDOW_POSITIONS, 0);
            }
            prop_assert!(sieve.kept_bytes() <= reserve.live_reserved());
            at = end;
          }
          prop_assert!(kept);
        }
        while !sieve.settle_step(&mut reserve).unwrap() {
          prop_assert!(sieve.kept_bytes() <= reserve.live_reserved());
        }
        prop_assert_eq!(reserve.temp_held, 0);
        let (out, _) = sieve.finish();
        prop_assert_eq!(out.iter().collect::<Vec<_>>(), expected.clone());
        prop_assert!(within_bound(&out), "{:?}: {} bytes", out, out.bytes());
      }
    }
  }

  /// Admission-tracking test harness for [`super::Sieve`].
  struct TestReserve {
    left: u64,
    kept_charged: u64,
    temp_held: u64,
  }

  impl TestReserve {
    fn new(budget: u64) -> TestReserve {
      TestReserve {
        left: budget,
        kept_charged: 0,
        temp_held: 0,
      }
    }

    fn live_reserved(&self) -> u64 {
      self.kept_charged.saturating_add(self.temp_held)
    }
  }

  impl super::SieveReserve for TestReserve {
    type Error = u64;

    fn reserve_kept(&mut self, capacity_bytes: u64) -> Result<(), u64> {
      if capacity_bytes <= self.kept_charged {
        return Ok(());
      }
      let delta = capacity_bytes.saturating_sub(self.kept_charged);
      if self.left < delta {
        return Err(delta);
      }
      self.left -= delta;
      self.kept_charged = capacity_bytes;
      Ok(())
    }

    fn begin_convert(&mut self, old_bytes: u64, new_bytes: u64) -> Result<(), u64> {
      let perm_delta = new_bytes.saturating_sub(self.kept_charged);
      let after_perm = self.kept_charged.saturating_add(perm_delta);
      let temp_overlap = old_bytes
        .saturating_add(new_bytes)
        .saturating_sub(after_perm);
      let total = perm_delta.saturating_add(temp_overlap);
      if self.left < total {
        return Err(total);
      }
      self.left -= total;
      self.kept_charged = after_perm;
      self.temp_held = temp_overlap;
      Ok(())
    }

    fn finish_convert(&mut self) {
      self.left = self.left.saturating_add(self.temp_held);
      self.temp_held = 0;
    }
  }

  /// Drives bounded [`super::Sieve::next_step`] across gaps to find the next position at or after `from`.
  fn next_all(sieve: &super::Sieve, mut from: u64) -> Option<u64> {
    loop {
      match sieve.next_step(from) {
        super::NextStep::Found(pos) => return Some(pos),
        super::NextStep::Gap(resume) => {
          assert!(resume > from);
          from = resume;
        }
        super::NextStep::End => return None,
      }
    }
  }

  /// Drives bounded [`super::Sieve::keep_step`] across any in-flight conversion until one window completes.
  fn keep_window(
    sieve: &mut super::Sieve,
    from: u64,
    to: u64,
    reserve: &mut TestReserve,
  ) -> Result<u64, u64> {
    loop {
      match sieve.keep_step(from, to, reserve)? {
        super::KeepStep::More => {}
        super::KeepStep::Done(end) => return Ok(end),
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

  /// Step 6a (P2 #1): do keep one position at the end of a four-container bitmap. Expect: the
  /// kept bitmap anchors at the first kept word (8 B, not 32 KiB) and yields the exact position.
  #[test]
  fn step6a_sieve_anchors_late_keep_at_first_kept_word() {
    let words = vec![0x5555_5555_5555_5555_u64; 4 * super::WINDOW_WORDS];
    let end = u64::try_from(words.len()).unwrap() * super::WORD_BITS;
    let mut late = super::Sieve::of(Positions::of_bits(0, words));
    let mut reserve = TestReserve::new(u64::MAX);
    assert_eq!(
      keep_window(&mut late, end - 2, end - 1, &mut reserve),
      Ok(end - 1)
    );
    assert_eq!(late.kept_bytes(), 8);
    assert_eq!(reserve.kept_charged, 8);
    let (out, _) = late.finish();
    assert_eq!(out.iter().collect::<Vec<_>>(), vec![end - 2]);
  }

  /// Step 6a (P2 #2): do keep five scattered list positions checking exact capacity accounting on
  /// every step, then refuse a keep past a tight budget before allocating. Expect: list capacity
  /// stays fully accounted (64 B for 5 items), and refusal allocates 0 bytes with budget intact.
  #[test]
  fn step6a_sieve_accounts_capacity_and_refuses_before_alloc() {
    let source = Positions::of((0..9_u64).map(|p| p * 1_024).collect());
    let mut scattered = super::Sieve::of(source.clone());
    let mut acct = TestReserve::new(u64::MAX);
    for p in [0_u64, 1_024, 2_048, 3_072, 4_096] {
      assert_eq!(keep_window(&mut scattered, p, p + 1, &mut acct), Ok(p + 1));
      assert!(acct.live_reserved() >= scattered.kept_bytes());
    }
    assert_eq!((scattered.kept_bytes(), acct.kept_charged), (64, 64));

    let mut tight = super::Sieve::of(source);
    let mut small = TestReserve::new(4);
    assert_eq!(keep_window(&mut tight, 0, 1, &mut small), Err(8));
    assert_eq!((tight.kept_bytes(), small.left), (0, 4));
  }

  /// Step 6a (P2 #4): do seek across a two-container empty gap in a four-container bitmap and
  /// convert a multi-container bitmap to runs when trailing solid containers make runs cheaper.
  /// Expect: `next_step` yields bounded container-sized gaps before finding the target, and
  /// multi-container settlement completes across bounded turns with exact output and 0 temp hold.
  #[test]
  fn step6a_sieve_bounds_gap_search_and_multi_container_conversions() {
    let count = 4 * super::WINDOW_WORDS;
    let end = u64::try_from(count).unwrap() * super::WORD_BITS;
    let mut words = vec![0x5555_5555_5555_5555_u64; count];
    words[count / 4..count * 3 / 4].fill(0);
    let gap_sieve = super::Sieve::of(Positions::of_bits(0, words));
    let (mut cursor, mut turns) = (end / 4, 0_usize);
    let found = loop {
      turns += 1;
      match gap_sieve.next_step(cursor) {
        super::NextStep::Found(pos) => break pos,
        super::NextStep::Gap(resume) => {
          assert!(resume > cursor && resume - cursor <= super::WINDOW_POSITIONS);
          cursor = resume;
        }
        super::NextStep::End => panic!("expected bit after empty gap"),
      }
    };
    assert_eq!((found, turns), (end * 3 / 4, 3));

    let mut mixed = vec![u64::MAX; count];
    mixed[..super::WINDOW_WORDS].fill(0x5555_5555_5555_5555);
    let expected = Positions::of_bits(0, mixed.clone());
    let mut conv = super::Sieve::of(expected.clone());
    let mut reserve = TestReserve::new(u64::MAX);
    let mut at = 0_u64;
    while at < end {
      at = keep_window(&mut conv, at, end, &mut reserve).unwrap();
    }
    while !conv.settle_step(&mut reserve).unwrap() {}
    assert_eq!(reserve.temp_held, 0);
    let (out, _) = conv.finish();
    assert_eq!(out, expected);
    assert!(within_bound(&out));
  }
}
