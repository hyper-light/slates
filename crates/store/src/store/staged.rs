//! The store's rows behind one seam (A-946 R19; design A-946 item 8). A landing, an apply, a
//! forget and an open's replay change rows through [`RowStore`], over one of two stores: the
//! engine itself (`ShardDb`), or [`StagedRows`], a write buffer over the engine that the
//! operation's own run fills and that reaches the engine only once the run finished without a
//! refusal. The replay stages each record as its landing did (A-946 R25): put a row at a time, it
//! was refused for want of extents where the landing was not. A refusal
//! anywhere in the run then leaves every row as it was with no second, read-only copy of the
//! run's rules to keep in step with it: three review rounds (R16, R17, R18: 6, 4 and 5 blockers)
//! each found rows such a copy missed.
//!
//! The buffer reaches the engine in two steps (A-946 R20): [`StagedRows::prepare`] runs every step
//! the engine may refuse (`ShardDb::prepare_batch`: a rotation, a flush, the pages of a batch
//! larger than a memtable), and [`PreparedStaged::commit`] then cannot be refused. A landing
//! prepares before it writes its log trailer, so an engine out of extents or metadata refuses the
//! landing with the log's end and every row unmoved; R19's write-then-take-back met the same
//! refusal in its take-back and left rows half written (the R19 review's p1a-p1c).
//!
//! The buffer counts every staged key and value byte and refuses `LimitExceeded` past its budget,
//! before the engine changes: the store passes the engine file's allowance (`Sizing::disk`), since
//! rows past it could not be stored at all. Its pages read exactly as the engine's do
//! (`ShardDb::scan`): live rows of `[from, end)` in key order, a staged value over the engine's, a
//! staged deletion hiding the engine's row.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::btree_map;
use std::iter::Peekable;
use std::ops::Bound;

use hyper_block::block::BlockFile;
use mantle_engine::error::Error;
use mantle_engine::rows::Rows;
use mantle_engine::shard_db::{PreparedBatch, ShardDb};

/// What names a staged buffer's refusal at its memory bound.
const STAGED_ROWS: &str = "staged store row overlay";

/// What every walk of the store's rows reads and writes them through.
pub(crate) trait RowStore {
  /// The value `key` holds, into `value`; false when it holds none.
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error>;

  /// Records `key` holding `value`.
  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error>;

  /// Records `key` deleted.
  fn delete(&mut self, key: &[u8]) -> Result<(), Error>;

  /// A page of `[from, end)` (to the end with no `end`), as `ShardDb::scan` pages it: up to
  /// `limit` live rows in key order appended to `out`; true when the page filled before the
  /// range ended, with the key to continue from in `next`.
  fn scan(
    &mut self,
    from: &[u8],
    end: Option<&[u8]>,
    limit: usize,
    out: &mut Rows,
    next: &mut Vec<u8>,
  ) -> Result<bool, Error>;

  /// `(preamble_len, end)`: where a log place the row under `key` names may start and must end
  /// within, when this store knows the log its rows index.
  fn payload_bounds_for(&self, key: &[u8]) -> Option<(u64, u64)>;
}

impl<F: BlockFile> RowStore for ShardDb<F> {
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
    ShardDb::get(self, key, value)
  }

  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
    ShardDb::put(self, key, value)
  }

  fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
    ShardDb::delete(self, key)
  }

  fn scan(
    &mut self,
    from: &[u8],
    end: Option<&[u8]>,
    limit: usize,
    out: &mut Rows,
    next: &mut Vec<u8>,
  ) -> Result<bool, Error> {
    ShardDb::scan(self, from, end, limit, out, next)
  }

  fn payload_bounds_for(&self, _key: &[u8]) -> Option<(u64, u64)> {
    None
  }
}

/// Where a staged run's log places may lie: from the end of the seal preamble (`preamble_len`)
/// to the log's committed end before the run (`pre_end`) for a row the run did not write, and to
/// the end of the run's own record (`new_end`) for a row it wrote. A row already in the engine
/// that names the incoming record's bytes is damaged, and is refused as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogBounds {
  pub(crate) preamble_len: u64,
  pub(crate) pre_end: u64,
  pub(crate) new_end: u64,
}

/// A write buffer over the engine: each key's staged value (`Some`) or deletion (`None`).
pub(crate) struct StagedRows<'a, F: BlockFile> {
  base: &'a mut ShardDb<F>,
  writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
  staged_bytes: usize,
  budget: usize,
  bounds: LogBounds,
}

impl<'a, F: BlockFile> StagedRows<'a, F> {
  /// An empty buffer over `base`, holding at most `budget` staged key and value bytes.
  pub(crate) fn new(base: &'a mut ShardDb<F>, bounds: LogBounds, budget: usize) -> Self {
    Self {
      base,
      writes: BTreeMap::new(),
      staged_bytes: 0,
      budget,
      bounds,
    }
  }

  /// Stages `value` (a deletion when `None`) under `key`, refusing `LimitExceeded` with nothing
  /// staged when the buffer would pass its budget. Takes one `BTreeMap` lookup whenever the
  /// addition fits within `budget`, checking the prior entry only at the budget edge.
  fn stage(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<(), Error> {
    let added = key.len().saturating_add(value.map_or(0, <[u8]>::len));
    if self
      .staged_bytes
      .checked_add(added)
      .is_some_and(|sum| sum <= self.budget)
    {
      let old = self.writes.insert(key.to_vec(), value.map(<[u8]>::to_vec));
      let released = old.map_or(0, |prev| {
        key.len().saturating_add(prev.as_ref().map_or(0, Vec::len))
      });
      self.staged_bytes = self
        .staged_bytes
        .saturating_sub(released)
        .saturating_add(added);
      return Ok(());
    }
    self.stage_at_budget(key, value, added)
  }

  /// Boundary path of [`Self::stage`] when `staged_bytes + added` would pass `budget`: updates an
  /// existing staged key in place when releasing its prior bytes keeps total bytes within `budget`,
  /// else refuses `LimitExceeded` without mutating `self.writes`.
  fn stage_at_budget(
    &mut self,
    key: &[u8],
    value: Option<&[u8]>,
    added: usize,
  ) -> Result<(), Error> {
    let limit = u64::try_from(self.budget).unwrap_or(u64::MAX);
    let Some(existing) = self.writes.get_mut(key) else {
      return Err(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      });
    };
    let released = key
      .len()
      .saturating_add(existing.as_ref().map_or(0, Vec::len));
    let total = self
      .staged_bytes
      .saturating_sub(released)
      .checked_add(added)
      .filter(|total| *total <= self.budget)
      .ok_or(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      })?;
    *existing = value.map(<[u8]>::to_vec);
    self.staged_bytes = total;
    Ok(())
  }

  /// Makes the staged rows ready to reach the engine at once (`ShardDb::prepare_batch`): every
  /// step the engine may refuse (a rotation, a flush, a batch's own pages) runs here, so a
  /// refusal leaves every row as it was and the [`PreparedStaged::commit`] that follows cannot
  /// be refused. A landing prepares before its log trailer is written.
  pub(crate) fn prepare(self) -> Result<PreparedStaged<'a, F>, Error> {
    let StagedRows { base, writes, .. } = self;
    let prepared = base.prepare_batch(&writes)?;
    Ok(PreparedStaged {
      base,
      writes,
      prepared,
    })
  }

  /// Writes the staged rows into the engine at once: prepared, then committed, with no row
  /// written when the preparation is refused.
  pub(crate) fn commit_to_base(self) -> Result<(), Error> {
    self.prepare()?.commit()
  }

  /// Writes the staged rows into the engine at once, calling `fold` once and retrying when
  /// preparation is refused for want of extents (used by [`super::Store::sync`] when applying a
  /// buffered batch onto a tight store).
  pub(crate) fn commit_to_base_with_fold(
    self,
    fold: impl FnOnce(&mut ShardDb<F>) -> Result<bool, Error>,
  ) -> Result<(), Error> {
    let StagedRows { base, writes, .. } = self;
    let prepared = match base.prepare_batch(&writes) {
      Ok(prepared) => prepared,
      Err(error) if error.wants_extents() => {
        if !fold(base)? {
          return Err(error);
        }
        base.prepare_batch(&writes)?
      }
      Err(error) => return Err(error),
    };
    base.commit_batch(prepared, &writes)
  }
}

/// Staged rows the engine made ready to take ([`StagedRows::prepare`]): committed, or given back
/// with whatever the engine set aside for them released.
#[must_use]
pub(crate) struct PreparedStaged<'a, F: BlockFile> {
  base: &'a mut ShardDb<F>,
  writes: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
  prepared: PreparedBatch,
}

impl<F: BlockFile> PreparedStaged<'_, F> {
  /// Every staged row into the engine.
  pub(crate) fn commit(self) -> Result<(), Error> {
    self.base.commit_batch(self.prepared, &self.writes)
  }

  /// Gives the preparation back, no row written.
  pub(crate) fn abort(self) -> Result<(), Error> {
    self.base.abort_batch(self.prepared)
  }
}

impl<F: BlockFile> RowStore for StagedRows<'_, F> {
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
    match self.writes.get(key) {
      Some(Some(staged)) => {
        value.clear();
        value.extend_from_slice(staged);
        Ok(true)
      }
      Some(None) => Ok(false),
      None => self.base.get(key, value),
    }
  }

  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
    self.stage(key, Some(value))
  }

  fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
    self.stage(key, None)
  }

  /// Pages the engine at least `limit` and at most `limit + 1` live rows at a time and merges each
  /// page with the staged keys it covers (up to the engine's continuation key, or `end` once the
  /// engine's range ended), so a run of staged deletions over the engine's rows costs a page per
  /// `limit` of them, never a page per row once the page is nearly taken.
  fn scan(
    &mut self,
    from: &[u8],
    end: Option<&[u8]>,
    limit: usize,
    out: &mut Rows,
    next: &mut Vec<u8>,
  ) -> Result<bool, Error> {
    next.clear();
    if limit == 0 {
      next.extend_from_slice(from);
      return Ok(true);
    }
    if end.is_some_and(|hi| from >= hi) {
      return Ok(false);
    }
    let mut cursor = from.to_vec();
    let mut taken = 0usize;
    let mut page = Rows::new();
    let mut base_next = Vec::new();
    loop {
      page.clear();
      let want = limit.saturating_sub(taken).saturating_add(1).max(limit);
      let base_more = self
        .base
        .scan(&cursor, end, want, &mut page, &mut base_next)?;
      let covered_to = if base_more {
        Some(base_next.as_slice())
      } else {
        end
      };
      let filled = merge_page(
        &self.writes,
        (&cursor, covered_to),
        &page,
        (limit, &mut taken),
        (out, next),
      );
      if filled {
        return Ok(true);
      }
      if !base_more {
        return Ok(false);
      }
      cursor.clear();
      cursor.extend_from_slice(&base_next);
    }
  }

  fn payload_bounds_for(&self, key: &[u8]) -> Option<(u64, u64)> {
    let end = if matches!(self.writes.get(key), Some(Some(_))) {
      self.bounds.new_end
    } else {
      self.bounds.pre_end
    };
    Some((self.bounds.preamble_len, end))
  }
}

/// Appends, in key order, the live rows of the engine's `page` merged with the staged keys of
/// `[from, to)` until `limit` rows are taken; true, with `next` set, when one more live row
/// follows them in that span.
fn merge_page(
  writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
  (from, to): (&[u8], Option<&[u8]>),
  page: &Rows,
  (limit, taken): (usize, &mut usize),
  (out, next): (&mut Rows, &mut Vec<u8>),
) -> bool {
  if to.is_some_and(|hi| from >= hi) {
    return false;
  }
  let upper = to.map_or(Bound::Unbounded, Bound::Excluded);
  let mut staged = writes
    .range::<[u8], _>((Bound::Included(from), upper))
    .peekable();
  let mut based = page.iter().peekable();
  while let Some((key, value)) = next_merged(&mut staged, &mut based) {
    let Some(value) = value else {
      continue;
    };
    if *taken == limit {
      next.extend_from_slice(key);
      return true;
    }
    out.push(key, value);
    *taken = taken.saturating_add(1);
  }
  false
}

/// The next key of either source in key order with the value that decides it: a staged value or
/// deletion over the engine's row of the same key.
fn next_merged<'r>(
  staged: &mut Peekable<btree_map::Range<'r, Vec<u8>, Option<Vec<u8>>>>,
  based: &mut Peekable<impl Iterator<Item = (&'r [u8], &'r [u8])>>,
) -> Option<(&'r [u8], Option<&'r [u8]>)> {
  let order = match (staged.peek(), based.peek()) {
    (None, None) => return None,
    (Some(_), None) => Ordering::Less,
    (None, Some(_)) => Ordering::Greater,
    (Some((staged_key, _)), Some((base_key, _))) => staged_key.as_slice().cmp(base_key),
  };
  if order == Ordering::Greater {
    return based.next().map(|(key, value)| (key, Some(value)));
  }
  if order == Ordering::Equal {
    based.next();
  }
  staged
    .next()
    .map(|(key, value)| (key.as_slice(), value.as_deref()))
}

#[cfg(test)]
mod tests;
