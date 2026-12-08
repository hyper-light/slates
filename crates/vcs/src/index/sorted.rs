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

use crate::content::{ContentId, ContentRefused, ContentStore, Stored};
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
    if self.rows == 0 {
      return false;
    }
    let Some(row_bytes) =
      body_len(contents_len, payload_len).and_then(|body| row_len(key_len, body))
    else {
      return false;
    };
    let Some(alone) = TABLE_FRAME_BYTES.checked_add(row_bytes) else {
      return false;
    };
    alone <= window && self.table_len().saturating_add(row_bytes) > window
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
    if self.rows > 0 && self.table_len().saturating_add(valid.row_bytes) > window {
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
    let new_filter = match (filter_plan, take(&mut self.filter_prep)) {
      (Some(_), FilterPrep::Ready(_, filter)) => Some(filter),
      _ => None,
    };
    self.record_flushed(store, put, new_filter, charge, last_span)
  }

  /// Commits a flushed table's metadata into the run accumulator and resets the active table.
  fn record_flushed(
    &mut self,
    store: &mut ContentStore,
    put: Stored,
    new_filter: Option<KeyFilter>,
    charge: u64,
    (last_start, last_end): (usize, usize),
  ) -> Result<(), IndexRefused> {
    let settled = settle_flushed_runs(store, &self.buffered_runs, put.fresh);
    if let Some(filter) = new_filter {
      self.run_filter = Some(filter);
    }
    if let Some(filter) = self.run_filter.as_mut() {
      note_all(filter, &self.buffered_hashes);
    }
    let last_key = self.entries.get(last_start..last_end).unwrap_or_default();
    Run::push_fence(
      &mut self.run_fences,
      &mut self.run_prefixes,
      &mut self.run_fence_keys,
      put.identity,
      (&self.first_key, last_key),
      self.rows,
    );
    self.prev_flushed_key.clear();
    self.prev_flushed_key.extend_from_slice(last_key);
    self.has_flushed = true;
    self.run_rows = self.run_rows.saturating_add(self.rows);
    self.run_bytes = self
      .run_bytes
      .saturating_add(u64::try_from(self.table_buf.len()).unwrap_or(u64::MAX));
    self.run_charged = self.run_charged.saturating_add(charge);
    self.run_deduplicated = self.run_deduplicated.saturating_add(u64::from(!put.fresh));
    self.reset_active_table();
    settled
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
