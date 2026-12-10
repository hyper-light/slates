//! Streaming sorted-run builder for [`Index`] (§4.17.1 "Objects" item 3; A-722).
//!
//! Bulk staging (such as a git push whose fresh objects are already sorted by id and assigned
//! contiguous positions by kind) produces strictly ascending keys known to be absent from the
//! target index. Streaming those rows directly into window-sized immutable tables eliminates
//! per-row [`Index::get`] lookups, `BTreeMap` tail allocations, and repeated `split_off` splits
//! while producing tables, fences, key filters, content holds, and budget charges byte-for-byte
//! identical to [`Index::insert`] followed by [`Index::seal_all`].

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::mem::{size_of, take};
use std::task::{Context, Poll};

use crate::content::{ContentId, ContentRefused, ContentStore, Form, Stored};
use crate::filter::{FilterBuilder, FilterPlan, KeyFilter, KeyHash};
use crate::table::{TABLE_FRAME_BYTES, TABLE_MAGIC, TableRefused, body_len, compare_keys, row_len};

use super::{FENCE_SLOT_BYTES, Fence, Index, IndexRefused, NewRow, Run, note_all, release_table};

/// Format: bytes of one offset entry and of the row count in a table frame (`crate::table`).
const WORD_BYTES: usize = size_of::<u64>();

/// Format: bytes of a table header (magic plus row count, matching `crate::table`).
const HEADER_BYTES: usize = TABLE_MAGIC.len() + WORD_BYTES;

/// Validated metadata for one row entering [`SortedRunBuilder`].
struct ValidRow {
  count: u8,
  key_len: u32,
  row_bytes: usize,
  row_charge: u64,
}

/// Active-table write metadata prepared before acquiring store holds and charges.
struct RowPlacement {
  count: u8,
  key_len: u32,
  entry_start: u64,
  next_rows: u64,
  row_charge: u64,
}

/// What one fence charges the store: its first and last keys plus [`FENCE_SLOT_BYTES`].
fn fence_charge_of(first_len: usize, last_len: usize) -> Result<u64, IndexRefused> {
  first_len
    .checked_add(last_len)
    .and_then(|bytes| bytes.checked_add(FENCE_SLOT_BYTES))
    .and_then(|bytes| u64::try_from(bytes).ok())
    .ok_or(TableRefused::TooLarge.into())
}

/// Cooperative pre-warming state for table 0's [`KeyFilter`] before table 0 flushes and charges
/// `filter_bytes` to [`ContentStore`].
#[derive(Debug, Default)]
enum FilterPrep {
  /// No filter has been pre-warmed yet.
  #[default]
  None,
  /// Backing array reserved and partially zero-filled via [`SortedRunBuilder::prepare_filter_chunk`].
  Warming(FilterBuilder),
  /// Backing array fully zero-faulted and ready for O(1) move into `run_filter` when table 0 flushes.
  Ready(FilterPlan, KeyFilter),
}

/// One table of a sorted run built away from the store that will hold it
/// ([`SortedRunBuilder::build_tables_for_slice`]): its frame and identity, the span of its keys, their hashes for the
/// run's filter, and the contents its rows name. Every field is private, so a table's identity is always the hash of
/// its own bytes.
#[derive(Debug)]
pub struct PrebuiltTable {
  /// The table's whole frame.
  bytes: Vec<u8>,
  /// Its identity ([`Form::Table`]).
  identity: ContentId,
  /// Its rows.
  rows: u64,
  /// Its first row's key.
  first_key: Vec<u8>,
  /// Its last row's key.
  last_key: Vec<u8>,
  /// Each row's key hashed, in order.
  hashes: Vec<KeyHash>,
  /// The contents its rows name, a run of one a pair, with the rows naming it.
  runs: Vec<(ContentId, u64)>,
}

impl PrebuiltTable {
  /// The table's frame and the identity it was hashed to.
  pub(crate) fn hashed(&self) -> (ContentId, &[u8]) {
    (self.identity, &self.bytes)
  }
}

/// Where the parts of one row of [`TableRows`] end, and the contents it names there.
#[derive(Clone, Copy, Debug)]
struct GatheredRow {
  /// The end of its key.
  key: usize,
  /// The end of its payload.
  payload: usize,
  /// Its contents, from the first to past the last.
  contents: (usize, usize),
}

/// The rows of one table of a run, gathered in key order away from the store that will hold it, for any thread to build
/// the table of ([`TableRows::build`]): a run whose rows are of no one shape, where no row but the last tells where its
/// table ends. They are cut where [`SortedRunBuilder::push`] cuts, so the tables are the ones it would flush.
#[derive(Debug, Default)]
pub struct TableRows {
  /// The rows' keys, one after another.
  keys: Vec<u8>,
  /// The rows' payloads, one after another.
  payloads: Vec<u8>,
  /// The contents the rows name, those a row shares with the row before it once.
  contents: Vec<ContentId>,
  /// The rows, in key order.
  rows: Vec<GatheredRow>,
  /// The bytes the rows take in a table.
  bytes: usize,
}

impl TableRows {
  /// The rows gathered.
  pub fn len(&self) -> usize {
    self.rows.len()
  }

  /// Whether none is gathered.
  pub fn is_empty(&self) -> bool {
    self.rows.is_empty()
  }

  /// Lets every row go, its buffers kept for the next table's.
  pub fn clear(&mut self) {
    self.keys.clear();
    self.payloads.clear();
    self.contents.clear();
    self.rows.clear();
    self.bytes = 0;
  }

  /// Gathers `row`, the next in key order, where the table the rows make in a store of `window` bytes has room for it:
  /// whether it had. The first row always has, one too long for any table refused as its table is built.
  ///
  /// # Errors
  /// [`TableRefused::TooLarge`] for lengths past the integers.
  pub fn gather(&mut self, window: usize, row: NewRow<'_>) -> Result<bool, IndexRefused> {
    let row_bytes = body_len(row.contents.len(), row.payload.len())
      .and_then(|body| row_len(row.key.len(), body))
      .ok_or(TableRefused::TooLarge)?;
    let table_len = TABLE_FRAME_BYTES.saturating_add(self.bytes);
    if begins_table(window, (!self.rows.is_empty(), table_len), row_bytes) {
      return Ok(false);
    }
    self.keys.extend_from_slice(row.key);
    self.payloads.extend_from_slice(row.payload);
    let named = self.rows.last().map_or((0, 0), |last| last.contents);
    let contents = if self.contents.get(named.0..named.1) == Some(row.contents) {
      named
    } else {
      let first = self.contents.len();
      self.contents.extend_from_slice(row.contents);
      (first, self.contents.len())
    };
    self.rows.push(GatheredRow {
      key: self.keys.len(),
      payload: self.payloads.len(),
      contents,
    });
    self.bytes = self.bytes.saturating_add(row_bytes);
    Ok(true)
  }

  /// The row gathered at `at`, none past the last.
  pub fn row(&self, at: usize) -> Option<NewRow<'_>> {
    let row = self.rows.get(at)?;
    let before = at.checked_sub(1).and_then(|before| self.rows.get(before));
    let (key, payload) = before.map_or((0, 0), |before| (before.key, before.payload));
    Some(NewRow {
      key: self.keys.get(key..row.key)?,
      contents: self.contents.get(row.contents.0..row.contents.1)?,
      payload: self.payloads.get(payload..row.payload)?,
    })
  }

  /// Builds the table of the rows ([`SortedRunBuilder::build_tables_for_slice`]).
  ///
  /// # Errors
  /// [`SortedRunBuilder::push`]'s refusals of a row: its order, its length.
  pub fn build(&self, window: usize) -> Result<Vec<PrebuiltTable>, IndexRefused> {
    let rows = (0..self.len()).filter_map(|at| self.row(at));
    let tables = SortedRunBuilder::build_tables_for_slice(
      window,
      rows.map(|row| (row.key, row.contents, row.payload)),
    )?;
    let built = tables
      .iter()
      .fold(0_u64, |built, table| built.saturating_add(table.rows));
    if u64::try_from(self.len()).ok() != Some(built) {
      return Err(IndexRefused::LayerMissing);
    }
    Ok(tables)
  }
}

/// Whether a row of `row_bytes` is the first of a table of its own in a store of `window` bytes, behind a table
/// `table_len` bytes long that holds rows (`has_rows`): the one rule every run's tables are cut by.
fn begins_table(window: usize, (has_rows, table_len): (bool, usize), row_bytes: usize) -> bool {
  has_rows && table_len.saturating_add(row_bytes) > window
}

/// A piece of a bulk staging's work that owns everything it reads, so it runs on any thread.
pub type HelperJob = Box<dyn FnOnce() -> HelperAnswer + Send>;

/// What a [`HelperJob`] answers.
#[derive(Debug)]
pub enum HelperAnswer {
  /// The places of entries, in the order of their keys.
  Sorted(Vec<u32>),
  /// A stretch of a run's tables ([`SortedRunBuilder::build_tables_for_slice`]), and the rows they were built of where
  /// they were gathered ([`TableRows::build`]), let go, for their buffers to gather the next.
  Tables(Result<Vec<PrebuiltTable>, IndexRefused>, TableRows),
}

/// The oldest job [`Helpers`] hold, as it stands ([`Helpers::take`]).
#[derive(Debug)]
pub enum Taken {
  /// Done: its answer, the job let go.
  Answered(HelperAnswer),
  /// Not done yet, or none was handed.
  Running,
  /// Its answer will never come: the thread that ran it ended.
  Lost,
}

/// Threads beside a shard that run a bulk staging's jobs, as the shard's owner lends them: each job's answer comes back
/// in the order the jobs were handed, whichever ended first. Every job handed is answered or lost, whatever the width
/// is by then: one no thread takes runs as its answer is taken.
pub trait Helpers: std::fmt::Debug + Send {
  /// How many jobs are worth having out at once, as it stands: it may differ at every look, and fall to none as the
  /// threads go, when whoever hands the jobs still hands them one after another.
  fn width(&self) -> usize;
  /// Hands `job` over, its answer to be taken behind those of the jobs before it.
  fn hand(&mut self, job: HelperJob);
  /// The oldest job handed and not yet answered: never waits.
  fn take(&mut self) -> Taken;
  /// Ready once [`Helpers::take`] has more to say than that the oldest job runs, or none is out: what a staging's owner
  /// awaits between its turns, so it is woken by the job's end rather than asking again and again. Ready at once where
  /// nothing can wake it, the owner then asking at its next turn.
  fn poll_ended(&mut self, _waiting: &mut Context<'_>) -> Poll<()> {
    Poll::Ready(())
  }
}

/// Streaming builder for one fresh sorted [`Run`] (module docs).
///
/// Enforces strictly ascending key order (`prev_key < key`), single-row window bounds, content
/// existence, and budget accounting at every [`SortedRunBuilder::push`]. Flushes full tables
/// directly to [`ContentStore::put_tables`] using reusable buffers (zero per-row and zero
/// post-warmup per-table heap allocations) and attaches the finished run to an [`Index`] via
/// [`SortedRunBuilder::finish_into`]. Any mid-stream refusal leaves the builder consistent for
/// clean rollback via [`SortedRunBuilder::abort`].
#[derive(Debug)]
pub struct SortedRunBuilder {
  /// Row-count hint used to size the run's [`KeyFilter`] on the first table flush.
  expected_rows: u64,
  /// Little-endian entry offsets (`rows * 8` bytes) for the active table.
  offsets: Vec<u8>,
  /// Concatenated `key_len | key | body` entries for the active table.
  entries: Vec<u8>,
  /// Rows buffered in the active table.
  rows: u64,
  /// First key of the active table (reused across tables).
  first_key: Vec<u8>,
  /// Byte range `(start, end)` inside `entries` of the active table's last key.
  last_key_span: Option<(usize, usize)>,
  /// Last key of the previously flushed table, enforcing cross-table strict order.
  prev_flushed_key: Vec<u8>,
  /// Whether at least one table has been flushed (handles an empty `b""` previous key).
  has_flushed: bool,
  /// Budget bytes currently charged for the active table's buffered rows.
  buffered_charged: u64,
  /// Run-length encoded `(identity, count)` contents named by the active table's buffered rows.
  /// Each run acquires 1 pin in `store` when started (verifying existence and keeping the content
  /// alive) and settles any `count - 1` extra holds via [`ContentStore::hold_n`] on fresh flush.
  buffered_runs: Vec<(ContentId, u64)>,
  /// Precomputed key hashes of the active table's buffered rows.
  buffered_hashes: Vec<KeyHash>,
  /// Reusable frame buffer assembled before [`ContentStore::put_tables`].
  table_buf: Vec<u8>,
  /// Fences of tables already flushed into [`ContentStore`].
  run_fences: Vec<Fence>,
  /// L1-compact big-endian 8-byte prefixes of flushed tables' first keys.
  run_prefixes: Vec<u64>,
  /// Contiguous first- and last-key bytes backing `run_fences`.
  run_fence_keys: Vec<u8>,
  /// Total rows across flushed tables.
  run_rows: u64,
  /// Total encoded table bytes across flushed tables.
  run_bytes: u64,
  /// Total fence and key-filter bytes charged for flushed tables.
  run_charged: u64,
  /// Flushed tables found already stored in [`ContentStore`].
  run_deduplicated: u64,
  /// The run's key filter, allocated and charged with the first flushed table.
  run_filter: Option<KeyFilter>,
  /// Pre-warmed table-0 key filter (uncharged until table 0 flushes into `store`).
  filter_prep: FilterPrep,
}

impl SortedRunBuilder {
  /// Starts an empty sorted-run builder sized for `expected_rows` keys (exact total row count
  /// when known, so the run's [`KeyFilter`] matches [`Index::seal_all`] bit-for-bit).
  pub fn new(expected_rows: u64) -> SortedRunBuilder {
    SortedRunBuilder {
      expected_rows,
      offsets: Vec::new(),
      entries: Vec::new(),
      rows: 0,
      first_key: Vec::new(),
      last_key_span: None,
      prev_flushed_key: Vec::new(),
      has_flushed: false,
      buffered_charged: 0,
      buffered_runs: Vec::new(),
      buffered_hashes: Vec::new(),
      table_buf: Vec::new(),
      run_fences: Vec::new(),
      run_prefixes: Vec::new(),
      run_fence_keys: Vec::new(),
      run_rows: 0,
      run_bytes: 0,
      run_charged: 0,
      run_deduplicated: 0,
      run_filter: None,
      filter_prep: FilterPrep::None,
    }
  }

  /// Number of immutable tables already flushed into [`ContentStore`] for the in-progress run.
  pub fn flushed_tables(&self) -> u64 {
    u64::try_from(self.run_fences.len()).unwrap_or(u64::MAX)
  }

  /// Whether pushing a row with `(key_len, contents_len, payload_len)` into a store of `window`
  /// bytes would flush the currently buffered active table before appending the row.
  pub fn will_flush_next(
    &self,
    window: usize,
    key_len: usize,
    contents_len: usize,
    payload_len: usize,
  ) -> bool {
    let Some(row_bytes) =
      body_len(contents_len, payload_len).and_then(|body| row_len(key_len, body))
    else {
      return false;
    };
    let Some(alone) = TABLE_FRAME_BYTES.checked_add(row_bytes) else {
      return false;
    };
    alone <= window && begins_table(window, self.active(), row_bytes)
  }

  /// Whether the active table holds rows, and its length if finalized now: what [`begins_table`] asks of it.
  fn active(&self) -> (bool, usize) {
    (self.rows > 0, self.table_len())
  }

  /// Whether table 0's planned [`KeyFilter`] exceeds one store window and has not yet finished
  /// cooperative chunked pre-warming via [`Self::prepare_filter_chunk`].
  pub fn needs_filter_prep(&self, store: &ContentStore) -> bool {
    if self.run_filter.is_some() {
      return false;
    }
    let rows = self.expected_rows.max(self.rows);
    if rows == 0 {
      return false;
    }
    let Some(plan) = KeyFilter::plan(rows, store.budget()) else {
      return false;
    };
    let Some(filter_bytes) = plan.bytes() else {
      return false;
    };
    let window = u64::try_from(store.window()).unwrap_or(u64::MAX);
    if filter_bytes <= window {
      return false;
    }
    !matches!(self.filter_prep, FilterPrep::Ready(ready_plan, _) if ready_plan == plan)
  }

  /// Pre-warms table 0's [`KeyFilter`] by reserving its backing array once and zero-filling up to
  /// `max_bytes` per call so multi-megabyte filters fault pages cooperatively within a shard's
  /// step quantum. Checks [`ContentStore::admit`] before any allocation and leaves `run_filter`
  /// unset (and `store` uncharged) until table 0 flushes, preserving [`Self::abort`] and
  /// [`Self::finish_into`] accounting.
  ///
  /// Returns `Ok(true)` while more chunks remain and `Ok(false)` once ready (or if table 0 has
  /// already flushed).
  pub fn prepare_filter_chunk(
    &mut self,
    store: &ContentStore,
    max_bytes: usize,
  ) -> Result<bool, IndexRefused> {
    if self.run_filter.is_some() {
      return Ok(false);
    }
    let plan = KeyFilter::plan(self.expected_rows.max(self.rows), store.budget())
      .ok_or(TableRefused::TooLarge)?;
    let filter_bytes = plan.bytes().ok_or(TableRefused::TooLarge)?;
    if filter_bytes == 0 {
      return Ok(false);
    }
    store.admit(filter_bytes, self.buffered_charged)?;
    if matches!(self.filter_prep, FilterPrep::Ready(ready_plan, _) if ready_plan == plan) {
      return Ok(false);
    }
    if !matches!(&self.filter_prep, FilterPrep::Warming(builder) if builder.plan() == plan) {
      self.filter_prep = FilterPrep::None;
      let builder = plan.begin().ok_or(TableRefused::TooLarge)?;
      self.filter_prep = FilterPrep::Warming(builder);
    }
    let FilterPrep::Warming(builder) = &mut self.filter_prep else {
      return Ok(false);
    };
    if builder.zero_chunk(max_bytes) {
      return Ok(true);
    }
    if let FilterPrep::Warming(done) = take(&mut self.filter_prep) {
      self.filter_prep = FilterPrep::Ready(plan, done.finish());
    }
    Ok(false)
  }

  /// Appends one fresh row whose key strictly follows every previous key pushed to this builder,
  /// flushing the active table first when adding this row would pass `store.window()`.
  ///
  /// The caller must guarantee `row.key` is absent from the target [`Index`] to which this run
  /// will be attached. A refusal leaves `row` unapplied; call [`SortedRunBuilder::abort`] to
  /// release any earlier flushed tables and buffered rows.
  pub fn push(&mut self, store: &mut ContentStore, row: NewRow<'_>) -> Result<(), IndexRefused> {
    let window = store.window();
    let valid = self.validate_row(window, row)?;
    if begins_table(window, self.active(), valid.row_bytes) {
      if !row.contents.iter().all(|content| store.contains(content)) {
        return Err(ContentRefused::NotHeld.into());
      }
      self.flush_table(store)?;
    }
    let entry_start = u64::try_from(self.entries.len()).map_err(|_| TableRefused::TooLarge)?;
    let next_rows = self.rows.checked_add(1).ok_or(TableRefused::TooLarge)?;
    acquire_row_runs(
      store,
      &mut self.buffered_runs,
      row.contents,
      valid.row_charge,
    )?;
    self.append_row(
      row,
      RowPlacement {
        count: valid.count,
        key_len: valid.key_len,
        entry_start,
        next_rows,
        row_charge: valid.row_charge,
      },
    );
    Ok(())
  }

  /// The rows one table of a store of `window` bytes holds where every row's key, contents and payload are of these
  /// lengths: how many rows of one shape make a table, so a stretch of them can be cut where this builder would cut it.
  /// None where a row does not fit a table alone.
  pub fn rows_per_table(
    window: usize,
    (key_len, contents_len, payload_len): (usize, usize, usize),
  ) -> Option<usize> {
    let row = row_len(key_len, body_len(contents_len, payload_len)?)?;
    window
      .checked_sub(TABLE_FRAME_BYTES)?
      .checked_div(row)
      .filter(|&rows| rows > 0)
  }

  /// Builds the tables of `rows`, a stretch of one run's rows in key order (each its key, contents and payload), away
  /// from the store: framed, hashed and cut at `window` bytes as [`SortedRunBuilder::push`] cuts them, holding and
  /// charging nothing until [`SortedRunBuilder::adopt_prebuilt_tables`] takes them. A pure function of its rows, so a
  /// run's stretches are built anywhere and in any order; they make the tables one builder would where each stretch
  /// but the last ends at one of its cuts.
  ///
  /// # Errors
  /// [`SortedRunBuilder::push`]'s refusals of a row: its order, its length.
  pub fn build_tables_for_slice<'r, K, P>(
    window: usize,
    rows: impl IntoIterator<Item = (K, &'r [ContentId], P)>,
  ) -> Result<Vec<PrebuiltTable>, IndexRefused>
  where
    K: AsRef<[u8]>,
    P: AsRef<[u8]>,
  {
    let mut active = SortedRunBuilder::new(0);
    let mut tables = Vec::new();
    for (key, contents, payload) in rows {
      let row = NewRow {
        key: key.as_ref(),
        contents,
        payload: payload.as_ref(),
      };
      let valid = active.validate_row(window, row)?;
      if begins_table(window, active.active(), valid.row_bytes) {
        tables.push(active.take_table()?);
      }
      let entry_start = u64::try_from(active.entries.len()).map_err(|_| TableRefused::TooLarge)?;
      let next_rows = active.rows.checked_add(1).ok_or(TableRefused::TooLarge)?;
      note_runs(&mut active.buffered_runs, contents)?;
      active.append_row(
        row,
        RowPlacement {
          count: valid.count,
          key_len: valid.key_len,
          entry_start,
          next_rows,
          row_charge: valid.row_charge,
        },
      );
    }
    if active.rows > 0 {
      tables.push(active.take_table()?);
    }
    Ok(tables)
  }

  /// Ends the active table of a builder that holds nothing of a store: framed, hashed and taken out.
  fn take_table(&mut self) -> Result<PrebuiltTable, IndexRefused> {
    let (start, end) = self.last_key_span.ok_or(IndexRefused::LayerMissing)?;
    self.encode_table_buf()?;
    let bytes = take(&mut self.table_buf);
    let last_key = self.entries.get(start..end).unwrap_or_default().to_vec();
    self.prev_flushed_key.clear();
    self.prev_flushed_key.extend_from_slice(&last_key);
    self.has_flushed = true;
    let table = PrebuiltTable {
      identity: ContentId::named(Form::Table, &bytes),
      bytes,
      rows: self.rows,
      first_key: take(&mut self.first_key),
      last_key,
      hashes: take(&mut self.buffered_hashes),
      runs: take(&mut self.buffered_runs),
    };
    self.reset_active_table();
    Ok(table)
  }

  /// Adopts `tables`, built of the rows that follow every row of this run so far
  /// ([`SortedRunBuilder::build_tables_for_slice`]), in order: each put under the identity it was built with, its
  /// rows' contents held, its fence and filter bits kept as a table flushed here is. The rows pushed and not yet
  /// flushed make a table of their own first. A table whose keys do not follow the run's is refused before anything of
  /// it is held; refused, the builder keeps what it adopted before, for [`SortedRunBuilder::abort`].
  ///
  /// # Errors
  /// [`IndexRefused::Unsorted`] for keys out of order; [`SortedRunBuilder::push`]'s refusals by the store.
  pub fn adopt_prebuilt_tables(
    &mut self,
    store: &mut ContentStore,
    tables: &[PrebuiltTable],
  ) -> Result<(), IndexRefused> {
    for table in tables {
      self.check_order(&table.first_key)?;
      if self.rows > 0 {
        self.flush_table(store)?;
      }
      pin_runs(store, &table.runs)?;
      let adopted = self.put_prebuilt(store, table);
      if adopted.is_err() {
        release_run_pins(store, &table.runs)?;
      }
      let (put, charge) = adopted?;
      self.record_table(
        put,
        charge,
        (&table.first_key, &table.last_key),
        (table.rows, table.bytes.len()),
        &table.hashes,
      );
      settle_flushed_runs(store, &table.runs, put.fresh)?;
    }
    Ok(())
  }

  /// Puts `table`, its contents pinned, with its fence's charge, and the run's filter with the first table of the run.
  fn put_prebuilt(
    &mut self,
    store: &mut ContentStore,
    table: &PrebuiltTable,
  ) -> Result<(Stored, u64), IndexRefused> {
    let fence = fence_charge_of(table.first_key.len(), table.last_key.len())?;
    check_deferred_holds(store, &table.runs)?;
    let (filter_plan, charge) = self.plan_flush_filter(store, fence)?;
    if let Some(plan) = filter_plan {
      self.ensure_prepared_filter(plan)?;
    }
    let put = store.put_prehashed_table(table, 0, charge)?;
    self.take_prepared_filter(filter_plan.is_some());
    Ok((put, charge))
  }

  /// Makes the filter prepared for the run's first table the run's, once that table is put (`first`).
  fn take_prepared_filter(&mut self, first: bool) {
    if let (true, FilterPrep::Ready(_, filter)) = (first, take(&mut self.filter_prep)) {
      self.run_filter = Some(filter);
    }
  }

  /// Flushes any remaining buffered table and appends the completed run to `index`, returning
  /// the number of rows written (`0` when no rows were pushed).
  ///
  /// Flushes `self`'s final partial table before sealing any unsealed tail on `index`, so a
  /// refusal while flushing `self` (for example `OverBudget` on the final table) leaves `index`
  /// completely unchanged and `self` retaining its flushed tables and buffered rows for retry or
  /// [`SortedRunBuilder::abort`]. If sealing a pre-existing tail on `index` subsequently refuses,
  /// `self` retains all of its flushed tables for retry or [`SortedRunBuilder::abort`] while
  /// `index`'s existing rows remain intact.
  pub fn finish_into(
    &mut self,
    index: &mut Index,
    store: &mut ContentStore,
  ) -> Result<u64, IndexRefused> {
    if self.rows == 0 && self.run_fences.is_empty() {
      return Ok(0);
    }
    if self.rows > 0 {
      self.flush_table(store)?;
    }
    if !index.tail.is_empty() || index.sealing.is_some() {
      index.seal_all(store)?;
    }
    let tables = u64::try_from(self.run_fences.len()).unwrap_or(u64::MAX);
    let deduplicated = take(&mut self.run_deduplicated);
    let run = Run {
      fences: take(&mut self.run_fences),
      prefixes: take(&mut self.run_prefixes),
      fence_keys: take(&mut self.run_fence_keys),
      rows: take(&mut self.run_rows),
      bytes: take(&mut self.run_bytes),
      charged: take(&mut self.run_charged),
      shared: deduplicated > 0,
      filter: self.run_filter.take().unwrap_or_default(),
    };
    self.prev_flushed_key.clear();
    self.has_flushed = false;
    let rows = index.admit_run(run, tables, deduplicated);
    index.inserted = index.inserted.saturating_add(rows);
    index.keys_added = index.keys_added.saturating_add(rows);
    index.counters.seals = index.counters.seals.saturating_add(1);
    index.counters.streamed_rows = index.counters.streamed_rows.saturating_add(rows);
    Ok(rows)
  }

  /// Releases every buffered content hold, buffered charge, flushed table, and fence/filter charge
  /// held by this builder. Goes on past a refusal and answers the first.
  pub fn abort(mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    let mut first = release_run_pins(store, &self.buffered_runs);
    self.buffered_runs.clear();
    let buffered = take(&mut self.buffered_charged);
    if buffered > 0 {
      first = first.and(store.discharge(buffered).map_err(IndexRefused::from));
    }
    for fence in &self.run_fences {
      first = first.and(release_table(store, &fence.table));
    }
    self.run_fences.clear();
    let run_charged = take(&mut self.run_charged);
    if run_charged > 0 {
      first = first.and(store.discharge(run_charged).map_err(IndexRefused::from));
    }
    first
  }

  /// Encoded length of the active table if finalized now.
  fn table_len(&self) -> usize {
    TABLE_FRAME_BYTES
      .saturating_add(self.offsets.len())
      .saturating_add(self.entries.len())
  }

  /// Validates strict key order, body/entry widths, and single-table window fit.
  fn validate_row(&self, window: usize, row: NewRow<'_>) -> Result<ValidRow, IndexRefused> {
    self.check_order(row.key)?;
    let count = u8::try_from(row.contents.len()).map_err(|_| TableRefused::TooManyContents)?;
    let key_len = u32::try_from(row.key.len()).map_err(|_| TableRefused::TooLarge)?;
    let body_bytes =
      body_len(row.contents.len(), row.payload.len()).ok_or(TableRefused::TooLarge)?;
    let row_bytes = row_len(row.key.len(), body_bytes).ok_or(TableRefused::TooLarge)?;
    let alone = TABLE_FRAME_BYTES
      .checked_add(row_bytes)
      .ok_or(TableRefused::TooLarge)?;
    if alone > window {
      return Err(IndexRefused::RowPastWindow);
    }
    let row_charge = u64::try_from(row_bytes).map_err(|_| TableRefused::TooLarge)?;
    Ok(ValidRow {
      count,
      key_len,
      row_bytes,
      row_charge,
    })
  }

  /// Refuses `key` unless it strictly follows the last key pushed to this builder.
  fn check_order(&self, key: &[u8]) -> Result<(), IndexRefused> {
    let prev = match self.last_key_span {
      Some((start, end)) => self.entries.get(start..end),
      None if self.has_flushed => Some(self.prev_flushed_key.as_slice()),
      None => None,
    };
    if prev.is_some_and(|last| compare_keys(last, key) != Ordering::Less) {
      return Err(IndexRefused::Unsorted);
    }
    Ok(())
  }

  /// Appends a validated, held, and charged row into the active table buffers.
  fn append_row(&mut self, row: NewRow<'_>, place: RowPlacement) {
    self
      .offsets
      .extend_from_slice(&place.entry_start.to_le_bytes());
    self.entries.extend_from_slice(&place.key_len.to_le_bytes());
    let key_start = self.entries.len();
    self.entries.extend_from_slice(row.key);
    let key_end = self.entries.len();
    self.entries.push(place.count);
    for content in row.contents {
      self.entries.extend_from_slice(&content.0);
    }
    self.entries.extend_from_slice(row.payload);
    if self.rows == 0 {
      self.first_key.clear();
      self.first_key.extend_from_slice(row.key);
    }
    self.last_key_span = Some((key_start, key_end));
    self.rows = place.next_rows;
    self.buffered_charged = self.buffered_charged.saturating_add(place.row_charge);
    self.buffered_hashes.push(KeyHash::of(row.key));
  }

  /// Assembles the active table's complete wire frame into `self.table_buf`.
  fn encode_table_buf(&mut self) -> Result<(), IndexRefused> {
    let end = u64::try_from(self.entries.len()).map_err(|_| TableRefused::TooLarge)?;
    let len = HEADER_BYTES
      .checked_add(self.offsets.len())
      .and_then(|len| len.checked_add(WORD_BYTES))
      .and_then(|len| len.checked_add(self.entries.len()))
      .ok_or(TableRefused::TooLarge)?;
    self.table_buf.clear();
    self.table_buf.reserve(len);
    self.table_buf.extend_from_slice(&TABLE_MAGIC);
    self.table_buf.extend_from_slice(&self.rows.to_le_bytes());
    self.table_buf.extend_from_slice(&self.offsets);
    self.table_buf.extend_from_slice(&end.to_le_bytes());
    self.table_buf.extend_from_slice(&self.entries);
    Ok(())
  }

  /// Plans the first-table [`KeyFilter`] (if not yet allocated) and enforces `store`'s budget and
  /// out-of-reach guard via [`ContentStore::admit`] before any filter heap allocation occurs.
  fn plan_flush_filter(
    &self,
    store: &ContentStore,
    fence: u64,
  ) -> Result<(Option<FilterPlan>, u64), IndexRefused> {
    if self.run_filter.is_some() {
      return Ok((None, fence));
    }
    let plan = KeyFilter::plan(self.expected_rows.max(self.rows), store.budget())
      .ok_or(TableRefused::TooLarge)?;
    let filter_bytes = plan.bytes().ok_or(TableRefused::TooLarge)?;
    let charge = fence
      .checked_add(filter_bytes)
      .ok_or(TableRefused::TooLarge)?;
    store.admit(charge, self.buffered_charged)?;
    Ok((Some(plan), charge))
  }

  /// Ensures `self.filter_prep` holds a finalized [`KeyFilter`] matching `plan`, reusing any
  /// pre-warmed or partially warmed buffer in place.
  fn ensure_prepared_filter(&mut self, plan: FilterPlan) -> Result<(), IndexRefused> {
    match take(&mut self.filter_prep) {
      FilterPrep::Ready(ready_plan, filter) if ready_plan == plan => {
        self.filter_prep = FilterPrep::Ready(ready_plan, filter);
      }
      FilterPrep::Warming(builder) if builder.plan() == plan => {
        self.filter_prep = FilterPrep::Ready(plan, builder.finish());
      }
      _ => {
        let filter = plan.allocate().ok_or(TableRefused::TooLarge)?;
        self.filter_prep = FilterPrep::Ready(plan, filter);
      }
    }
    Ok(())
  }

  /// Flushes the non-empty active table to `store` and records its fence and key-filter bits.
  fn flush_table(&mut self, store: &mut ContentStore) -> Result<(), IndexRefused> {
    let last_span = self.last_key_span.ok_or(IndexRefused::LayerMissing)?;
    let last_len = last_span.1.saturating_sub(last_span.0);
    let fence = fence_charge_of(self.first_key.len(), last_len)?;
    check_deferred_holds(store, &self.buffered_runs)?;
    let (filter_plan, charge) = self.plan_flush_filter(store, fence)?;
    self.encode_table_buf()?;
    if let Some(plan) = filter_plan {
      self.ensure_prepared_filter(plan)?;
    }
    let stored = store.put_tables(&[self.table_buf.as_slice()], self.buffered_charged, charge)?;
    let put = *stored.first().ok_or(IndexRefused::LayerMissing)?;
    self.take_prepared_filter(filter_plan.is_some());
    self.record_flushed(store, put, charge, last_span)
  }

  /// Commits a flushed table's metadata into the run accumulator and resets the active table, its
  /// buffers kept for the next.
  fn record_flushed(
    &mut self,
    store: &mut ContentStore,
    put: Stored,
    charge: u64,
    (last_start, last_end): (usize, usize),
  ) -> Result<(), IndexRefused> {
    let settled = settle_flushed_runs(store, &self.buffered_runs, put.fresh);
    let entries = take(&mut self.entries);
    let first_key = take(&mut self.first_key);
    let hashes = take(&mut self.buffered_hashes);
    let last_key = entries.get(last_start..last_end).unwrap_or_default();
    self.record_table(
      put,
      charge,
      (&first_key, last_key),
      (self.rows, self.table_buf.len()),
      &hashes,
    );
    self.entries = entries;
    self.first_key = first_key;
    self.buffered_hashes = hashes;
    self.reset_active_table();
    settled
  }

  /// Adds a table put under `put` to the run: its fence over `first` and `last`, its keys' bits in the run's filter,
  /// its rows, bytes and charge.
  fn record_table(
    &mut self,
    put: Stored,
    charge: u64,
    (first, last): (&[u8], &[u8]),
    (rows, bytes): (u64, usize),
    hashes: &[KeyHash],
  ) {
    if let Some(filter) = self.run_filter.as_mut() {
      note_all(filter, hashes);
    }
    Run::push_fence(
      &mut self.run_fences,
      &mut self.run_prefixes,
      &mut self.run_fence_keys,
      put.identity,
      (first, last),
      rows,
    );
    self.prev_flushed_key.clear();
    self.prev_flushed_key.extend_from_slice(last);
    self.has_flushed = true;
    self.run_rows = self.run_rows.saturating_add(rows);
    self.run_bytes = self
      .run_bytes
      .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    self.run_charged = self.run_charged.saturating_add(charge);
    self.run_deduplicated = self.run_deduplicated.saturating_add(u64::from(!put.fresh));
  }

  /// Clears active-table buffers while retaining their heap capacity for subsequent tables.
  fn reset_active_table(&mut self) {
    self.offsets.clear();
    self.entries.clear();
    self.rows = 0;
    self.first_key.clear();
    self.last_key_span = None;
    self.buffered_charged = 0;
    self.buffered_runs.clear();
    self.buffered_hashes.clear();
  }
}

/// Acquires holds for `contents` (pinning each newly started run once in `store` and batching
/// consecutive repeats into `buffered_runs` for [`ContentStore::hold_n`] at flush) and charges
/// `row_charge`, rolling back cleanly on any refusal.
fn acquire_row_runs(
  store: &mut ContentStore,
  buffered_runs: &mut Vec<(ContentId, u64)>,
  contents: &[ContentId],
  row_charge: u64,
) -> Result<(), IndexRefused> {
  if contents.is_empty() {
    return store.charge(row_charge).map_err(IndexRefused::from);
  }
  if let [single] = contents
    && let Some((last_id, count)) = buffered_runs.last_mut()
    && *last_id == *single
  {
    let next = count.checked_add(1).ok_or(ContentRefused::CountExhausted)?;
    store.charge(row_charge)?;
    *count = next;
    return Ok(());
  }
  acquire_row_runs_general(store, buffered_runs, contents, row_charge)
}

/// General multi-content run-length hold and charge acquisition with strict rollback.
fn acquire_row_runs_general(
  store: &mut ContentStore,
  buffered_runs: &mut Vec<(ContentId, u64)>,
  contents: &[ContentId],
  row_charge: u64,
) -> Result<(), IndexRefused> {
  let saved_len = buffered_runs.len();
  let saved_tail = buffered_runs.last().map(|&(_, count)| count);
  for &id in contents {
    if let Some((last_id, count)) = buffered_runs.last_mut()
      && *last_id == id
    {
      let Some(next) = count.checked_add(1) else {
        rollback_runs(store, buffered_runs, saved_len, saved_tail);
        return Err(ContentRefused::CountExhausted.into());
      };
      *count = next;
      continue;
    }
    if let Err(refused) = store.hold(&id) {
      rollback_runs(store, buffered_runs, saved_len, saved_tail);
      return Err(refused.into());
    }
    buffered_runs.push((id, 1));
  }
  if let Err(refused) = store.charge(row_charge) {
    rollback_runs(store, buffered_runs, saved_len, saved_tail);
    return Err(refused.into());
  }
  Ok(())
}

/// Adds `contents`, the contents one row names, to `runs`, holding nothing.
fn note_runs(runs: &mut Vec<(ContentId, u64)>, contents: &[ContentId]) -> Result<(), IndexRefused> {
  for &id in contents {
    match runs.last_mut() {
      Some((last, count)) if *last == id => {
        *count = count.checked_add(1).ok_or(ContentRefused::CountExhausted)?;
      }
      _ => runs.push((id, 1)),
    }
  }
  Ok(())
}

/// Takes one hold of each run's content, as [`acquire_row_runs`] does as a run begins: refused at the first content the
/// store does not hold, those taken given back.
fn pin_runs(store: &mut ContentStore, runs: &[(ContentId, u64)]) -> Result<(), IndexRefused> {
  for (at, (id, _)) in runs.iter().enumerate() {
    if let Err(refused) = store.hold(id) {
      release_run_pins(store, runs.get(..at).unwrap_or_default())?;
      return Err(refused.into());
    }
  }
  Ok(())
}

/// Releases every run newly pushed at or past `saved_len` and restores the previous tail count.
fn rollback_runs(
  store: &mut ContentStore,
  buffered_runs: &mut Vec<(ContentId, u64)>,
  saved_len: usize,
  saved_tail: Option<u64>,
) {
  for (id, _) in buffered_runs.drain(saved_len..) {
    let _ = store.release(&id);
  }
  if let (Some(tail), Some(count)) = (buffered_runs.last_mut(), saved_tail) {
    tail.1 = count;
  }
}

/// Pre-checks that settling all deferred `count - 1` holds in `buffered_runs` cannot overflow any
/// content's `u64` holder count before [`ContentStore::put_tables`] mutates `store`.
fn check_deferred_holds(
  store: &ContentStore,
  buffered_runs: &[(ContentId, u64)],
) -> Result<(), IndexRefused> {
  if let [(id, count)] = buffered_runs {
    let extra = count.saturating_sub(1);
    if extra > 0 {
      store
        .holders(id)
        .checked_add(extra)
        .ok_or(ContentRefused::CountExhausted)?;
    }
    return Ok(());
  }
  let mut totals: BTreeMap<ContentId, u64> = BTreeMap::new();
  for &(id, count) in buffered_runs {
    let extra = count.saturating_sub(1);
    if extra == 0 {
      continue;
    }
    let root = store.root_of(&id);
    let slot = totals.entry(root).or_insert(0);
    *slot = slot
      .checked_add(extra)
      .ok_or(ContentRefused::CountExhausted)?;
  }
  for (root, extra) in totals {
    store
      .holders(&root)
      .checked_add(extra)
      .ok_or(ContentRefused::CountExhausted)?;
  }
  Ok(())
}

/// Settles `buffered_runs` once a table flushes: fresh tables acquire the deferred `count - 1`
/// holds in one [`ContentStore::hold_n`] call per run; deduplicated tables release the single pin
/// taken per run.
fn settle_flushed_runs(
  store: &mut ContentStore,
  buffered_runs: &[(ContentId, u64)],
  fresh: bool,
) -> Result<(), IndexRefused> {
  if !fresh {
    return release_run_pins(store, buffered_runs);
  }
  let mut first = Ok(());
  for &(id, count) in buffered_runs {
    let extra = count.saturating_sub(1);
    if extra > 0 {
      first = first.and(store.hold_n(&id, extra).map_err(IndexRefused::from));
    }
  }
  first
}

/// Releases the single initial hold taken per run in `buffered_runs`, continuing past any refusal.
fn release_run_pins(
  store: &mut ContentStore,
  buffered_runs: &[(ContentId, u64)],
) -> Result<(), IndexRefused> {
  let mut first = Ok(());
  for &(id, _) in buffered_runs {
    first = first.and(store.release(&id).map(drop).map_err(IndexRefused::from));
  }
  first
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Shape: a window a handful of rows fill, so a few hundred rows make dozens of tables.
  const WINDOW: usize = 512;

  /// Shape: a store's room for both runs of a case.
  const BUDGET: u64 = 1 << 22;

  /// One row of a run: its key, whether it names the pack, and its payload.
  type Row = (Vec<u8>, bool, Vec<u8>);

  /// `count` objects' rows as a git push stages them, in key order: each object's row under its id, naming the pack,
  /// its payload of a length its id gives; then each object's id under its position, of one shape.
  fn git_shaped(count: u32) -> (Vec<Row>, Vec<Row>) {
    let mut ids: Vec<[u8; 32]> = (0..count)
      .map(|at| *blake3::hash(&at.to_le_bytes()).as_bytes())
      .collect();
    ids.sort_unstable();
    let objects = ids
      .iter()
      .map(|id| {
        let payload = vec![id[1]; usize::from(id[0] % 40)];
        ([b"o".as_slice(), id].concat(), true, payload)
      })
      .collect();
    let positions = (0_u64..)
      .zip(&ids)
      .map(|(at, id)| {
        (
          [b"p".as_slice(), &at.to_be_bytes()].concat(),
          false,
          id.to_vec(),
        )
      })
      .collect();
    (objects, positions)
  }

  /// `rows` as [`SortedRunBuilder::build_tables_for_slice`] takes them, those that name it naming `pack`.
  fn stretch<'r>(
    rows: &'r [Row],
    pack: &'r [ContentId; 1],
  ) -> impl Iterator<Item = (&'r [u8], &'r [ContentId], &'r [u8])> {
    rows.iter().map(|(key, names, payload)| {
      let contents: &[ContentId] = if *names { pack } else { &[] };
      (key.as_slice(), contents, payload.as_slice())
    })
  }

  /// Pushes `rows` one at a time.
  fn push_rows(
    builder: &mut SortedRunBuilder,
    store: &mut ContentStore,
    rows: &[Row],
    pack: &[ContentId; 1],
  ) {
    for (key, contents, payload) in stretch(rows, pack) {
      builder
        .push(
          store,
          NewRow {
            key,
            contents,
            payload,
          },
        )
        .unwrap();
    }
  }

  /// A store holding a pack the rows name.
  fn store_of_a_pack() -> (ContentStore, [ContentId; 1]) {
    let mut store = ContentStore::new(BUDGET, WINDOW).unwrap();
    let pack = store.put(b"the pack every object's row names").unwrap();
    (store, [pack])
  }

  /// How many of `rows` the serial builder puts in its active table, `taken` bytes of it filled, before it flushes it.
  fn until_a_cut(rows: &[Row], taken: usize) -> usize {
    let mut len = TABLE_FRAME_BYTES + taken;
    rows
      .iter()
      .take_while(|(key, names, payload)| {
        let body = body_len(usize::from(*names), payload.len()).unwrap();
        len += row_len(key.len(), body).unwrap();
        len <= WINDOW
      })
      .count()
  }

  /// The run of `objects` then `positions` with each pass's tables built away from the store, `width` tables' rows a
  /// stretch, and adopted in order: the index, and the tables it adopted. The rows short of a cut between the passes
  /// are pushed, as the push's staging pushes them.
  fn built_apart(
    store: &mut ContentStore,
    (objects, positions): (&[Row], &[Row]),
    (pack, width): (&[ContentId; 1], usize),
  ) -> (Index, u64) {
    let expected = u64::try_from(objects.len() + positions.len()).unwrap();
    let mut builder = SortedRunBuilder::new(expected);
    let mut adopted = 0_u64;
    let mut rest = objects;
    loop {
      let mut cut = 0;
      for _ in 0..width {
        cut += until_a_cut(&rest[cut..], 0);
      }
      if cut == rest.len() {
        break;
      }
      let (whole, left) = rest.split_at(cut);
      let tables = SortedRunBuilder::build_tables_for_slice(WINDOW, stretch(whole, pack)).unwrap();
      adopted += u64::try_from(tables.len()).unwrap();
      builder.adopt_prebuilt_tables(store, &tables).unwrap();
      rest = left;
    }
    push_rows(&mut builder, store, rest, pack);
    let lead = until_a_cut(positions, builder.table_len() - TABLE_FRAME_BYTES);
    let (lead, whole) = positions.split_at(lead);
    push_rows(&mut builder, store, lead, pack);
    let (key, _, payload) = &positions[0];
    let rows = SortedRunBuilder::rows_per_table(WINDOW, (key.len(), 0, payload.len())).unwrap();
    for stretched in whole.chunks(rows * width) {
      let tables =
        SortedRunBuilder::build_tables_for_slice(WINDOW, stretch(stretched, pack)).unwrap();
      adopted += u64::try_from(tables.len()).unwrap();
      builder.adopt_prebuilt_tables(store, &tables).unwrap();
    }
    let mut index = Index::new();
    assert_eq!(builder.finish_into(&mut index, store).unwrap(), expected);
    (index, adopted)
  }

  /// The run of `objects` then `positions` pushed a row at a time through one builder.
  fn built_serially(
    (objects, positions): (&[Row], &[Row]),
  ) -> (ContentStore, [ContentId; 1], Index) {
    let (mut store, pack) = store_of_a_pack();
    let rows = u64::try_from(objects.len() + positions.len()).unwrap();
    let mut builder = SortedRunBuilder::new(rows);
    push_rows(&mut builder, &mut store, objects, &pack);
    push_rows(&mut builder, &mut store, positions, &pack);
    let mut index = Index::new();
    assert_eq!(builder.finish_into(&mut index, &mut store).unwrap(), rows);
    (store, pack, index)
  }

  /// Asserts the run of `rows` built apart in stretches of `width` tables is the serial one bit for bit, its rows found
  /// by their keys, and leaves nothing held once released.
  fn assert_built_apart_is_serial(rows: (&[Row], &[Row]), width: usize) {
    let (serial_store, _, serial) = built_serially(rows);
    let (mut store, pack) = store_of_a_pack();
    let (index, adopted) = built_apart(&mut store, rows, (&pack, width));
    let label = format!("{} objects, {width} tables a stretch", rows.0.len());
    assert_eq!(index.runs, serial.runs, "{label}");
    assert_eq!(store.census(), serial_store.census(), "{label}");
    let held = |store: &ContentStore| (store.used(), store.charged(), store.holders(&pack[0]));
    assert_eq!(held(&store), held(&serial_store), "{label}");
    assert_eq!(store.counters().prehashed_tables, adopted, "{label}");
    assert_eq!(adopted > 0, rows.0.len() > 1, "{label}: tables built apart");
    let found = rows.0.iter().chain(rows.1).all(|(key, _, payload)| {
      let row = index.get(&store, key);
      row.is_some_and(|row| row.body().ends_with(payload))
    });
    assert!(found, "{label}: every row by its key");
    index.release(&mut store).unwrap();
    store.release(&pack[0]).unwrap();
    assert_eq!(
      (store.len(), store.used(), store.charged()),
      (0, 0, 0),
      "{label}"
    );
  }

  /// W13.2-E item 3 (A-722, §4.17.1). Do: write a push's rows of four sizes through one builder a row at a time, and
  /// with its tables built away from the store in stretches of one table and of sixteen, adopted in order. Expect: the
  /// same run whatever the stretch, its tables' identities, fences, prefixes, key filter and charges, and the same
  /// contents held by the same counts, the pack's one hold a row; every row found by its key; every adopted table
  /// counted put under the identity it was built with; and nothing left held once each index is released.
  #[test]
  fn radix_sort_and_parallel_sorted_run_match_serial_metadata_and_filter_oracle() {
    for count in [1, 40, 300, 1_500] {
      let (objects, positions) = git_shaped(count);
      for width in [1, 16] {
        assert_built_apart_is_serial((&objects, &positions), width);
      }
    }
  }

  /// W13.2-E item 3's refusals. Do: adopt a table whose keys do not follow the run's, one whose rows name a content the
  /// store does not hold, and one past the store's budget; then abort. Expect: each refused typed, what was adopted
  /// before it kept, and nothing of any held or charged after the abort.
  #[test]
  fn a_prebuilt_table_out_of_order_unheld_or_past_the_budget_is_refused_whole() {
    let (_, positions) = git_shaped(60);
    let none = [ContentId::of(b"never put")];
    let tables =
      SortedRunBuilder::build_tables_for_slice(WINDOW, stretch(&positions, &none)).unwrap();
    assert!(tables.len() > 2);
    let (mut store, pack) = store_of_a_pack();
    let before = (store.len(), store.used());
    let mut builder = SortedRunBuilder::new(60);
    builder
      .adopt_prebuilt_tables(&mut store, &tables[1..2])
      .unwrap();
    assert_eq!(
      builder.adopt_prebuilt_tables(&mut store, &tables[..1]),
      Err(IndexRefused::Unsorted)
    );
    assert_eq!(
      builder.adopt_prebuilt_tables(&mut store, &tables[1..2]),
      Err(IndexRefused::Unsorted),
      "nor may a table follow itself"
    );
    let unheld = [(b"q".to_vec(), true, Vec::new())];
    let unheld = SortedRunBuilder::build_tables_for_slice(WINDOW, stretch(&unheld, &none)).unwrap();
    assert_eq!(
      builder.adopt_prebuilt_tables(&mut store, &unheld),
      Err(IndexRefused::Content(ContentRefused::NotHeld))
    );
    let held = store.used();
    store.set_budget(held);
    assert!(matches!(
      builder.adopt_prebuilt_tables(&mut store, &tables[2..3]),
      Err(IndexRefused::Content(ContentRefused::OverBudget { .. }))
    ));
    assert_eq!((builder.flushed_tables(), store.used()), (1, held));
    builder.abort(&mut store).unwrap();
    assert_eq!((store.len(), store.used()), before);
    assert_eq!((store.charged(), store.holders(&pack[0])), (0, 1));
  }
}
