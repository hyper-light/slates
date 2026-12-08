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
//! **Flat contiguous overlay + zero-copy sorted batch.** Staged keys and values live in one
//! contiguous byte arena ([`StagedBuffer`]) indexed by an open-addressed hash table keyed by the
//! engine's own filter hash (`mantle_engine::shard_db::key_hash`), eliminating per-entry
//! `Vec<u8>` allocations, `BTreeMap` pointer-chasing, and double hashing on `get` misses
//! (`ShardDb::get_hashed`). A lazy prefix-accelerated index sorts entry descriptors once before
//! [`RowStore::scan`] or [`StagedRows::prepare`], then streams directly into
//! `ShardDb::prepare_sorted_batch` / `ShardDb::commit_sorted_batch` with zero copies.
//!
//! The buffer reaches the engine in two steps (A-946 R20): [`StagedRows::prepare`] runs every step
//! the engine may refuse (`ShardDb::prepare_sorted_batch`: a rotation, a flush, the pages of a
//! batch larger than a memtable), and [`PreparedStaged::commit`] then cannot be refused. A landing
//! prepares before it writes its log trailer, so an engine out of extents or metadata refuses the
//! landing with the log's end and every row unmoved; R19's write-then-take-back met the same
//! refusal in its take-back and left rows half written (the R19 review's p1a-p1c).
//!
//! The buffer counts every staged key and value byte and refuses `LimitExceeded` past its budget,
//! before the engine changes: the store passes the engine file's allowance (`Sizing::disk`), since
//! rows past it could not be stored at all. Overwrites reuse their arena slot in place when the
//! new value fits and compact dead bytes once half the arena is dead past `budget`, so arena RAM
//! stays strictly bounded even under repeated overwrites of one key. Its pages read exactly as the
//! engine's do (`ShardDb::scan`): live rows of `[from, end)` in key order, a staged value over the
//! engine's, a staged deletion hiding the engine's row.

use std::cmp::Ordering;
use std::iter::Peekable;
use std::num::NonZeroU32;

use hyper_block::block::BlockFile;
use mantle_engine::error::Error;
use mantle_engine::rows::Rows;
use mantle_engine::shard_db::{PreparedBatch, ShardDb, SortedBatch, key_hash};

/// What names a staged buffer's refusal at its memory bound.
const STAGED_ROWS: &str = "staged store row overlay";
/// Derived: initial open-addressed hash table size, fitting one 64-byte cache line of 4-byte
/// `Option<NonZeroU32>` slots (`64 / size_of::<Option<NonZeroU32>>() = 16`).
const INITIAL_BUCKETS: usize = 16;
/// Derived: numerator of the 3/4 linear-probing load ceiling (Knuth TAOCP Vol. 3 §6.4: expected
/// probe length <= 2.5 at load factor 0.75).
const LOAD_NUMERATOR: usize = 3;
/// Derived: denominator of the 3/4 linear-probing load ceiling.
const LOAD_DENOMINATOR: usize = 4;
/// Format: bytes packed into a big-endian `u64` sort prefix (`size_of::<u64>()`).
const PREFIX_BYTES: usize = size_of::<u64>();
/// Derived: dead-byte compaction ratio denominator (compact overwritten arena bytes once dead
/// bytes reach half the arena and the arena passes `budget`).
const COMPACT_DEAD_DIVISOR: usize = 2;

/// Packs up to the first [`PREFIX_BYTES`] bytes of `key` into a big-endian `u64` (zero-padded on
/// the right), preserving lexicographic order across distinct 8-byte prefixes in one register.
fn key_prefix(key: &[u8]) -> u64 {
  let mut bytes = [0u8; PREFIX_BYTES];
  let take = key.len().min(PREFIX_BYTES);
  if let (Some(dst), Some(src)) = (bytes.get_mut(..take), key.get(..take)) {
    dst.copy_from_slice(src);
  }
  u64::from_be_bytes(bytes)
}

/// Value state of one staged key inside [`StagedBuffer::arena`].
#[derive(Clone, Copy, Debug)]
enum StagedValue {
  Put {
    offset: usize,
    len: usize,
    cap: usize,
  },
  Delete,
}

impl StagedValue {
  /// Live byte length counted against [`StagedRows`]'s budget.
  fn len(self) -> usize {
    match self {
      Self::Put { len, .. } => len,
      Self::Delete => 0,
    }
  }

  /// Arena bytes owned by this value slot (reclaimed into `dead_bytes` when replaced or deleted).
  fn cap(self) -> usize {
    match self {
      Self::Put { cap, .. } => cap,
      Self::Delete => 0,
    }
  }
}

/// One distinct staged key's descriptor inside [`StagedBuffer`].
#[derive(Clone, Copy, Debug)]
struct StagedEntry {
  hash: u64,
  key_offset: usize,
  key_len: usize,
  value: StagedValue,
}

/// Reusable contiguous storage for [`StagedRows`]: holds all staged key/value bytes in one
/// `arena`, an open-addressed hash table for O(1) point lookups/overwrites, and a lazy
/// prefix-sorted index for scans and zero-copy [`SortedBatch`] engine commits.
#[derive(Debug, Default)]
pub(crate) struct StagedBuffer {
  arena: Vec<u8>,
  entries: Vec<StagedEntry>,
  buckets: Vec<Option<NonZeroU32>>,
  sorted: Vec<(u64, u32)>,
  staged_bytes: usize,
  dead_bytes: usize,
  sorted_dirty: bool,
}

impl StagedBuffer {
  /// Empties all staged entries, keeping buffer capacities below the mapped-allocation floor
  /// (`slates_mem::large::floor()`) for reuse across landings and dropping large buffers so peak
  /// RSS returns to the OS immediately.
  pub(crate) fn clear_for_reuse(&mut self) {
    let floor = slates_mem::large::floor();
    self.arena.clear();
    if self.arena.capacity() >= floor {
      self.arena = Vec::new();
    }
    self.entries.clear();
    if self
      .entries
      .capacity()
      .saturating_mul(size_of::<StagedEntry>())
      >= floor
    {
      self.entries = Vec::new();
    }
    self.buckets.clear();
    if self
      .buckets
      .capacity()
      .saturating_mul(size_of::<Option<NonZeroU32>>())
      >= floor
    {
      self.buckets = Vec::new();
    }
    self.sorted.clear();
    if self
      .sorted
      .capacity()
      .saturating_mul(size_of::<(u64, u32)>())
      >= floor
    {
      self.sorted = Vec::new();
    }
    self.staged_bytes = 0;
    self.dead_bytes = 0;
    self.sorted_dirty = false;
  }

  /// Borrowed key slice of `entry` inside `self.arena`.
  fn entry_key(&self, entry: &StagedEntry) -> &[u8] {
    self
      .arena
      .get(entry.key_offset..entry.key_offset.saturating_add(entry.key_len))
      .unwrap_or(&[])
  }

  /// Borrowed value slice (`None` for a deletion) of `entry` inside `self.arena`.
  fn entry_value(&self, entry: &StagedEntry) -> Option<&[u8]> {
    match entry.value {
      StagedValue::Put { offset, len, .. } => Some(
        self
          .arena
          .get(offset..offset.saturating_add(len))
          .unwrap_or(&[]),
      ),
      StagedValue::Delete => None,
    }
  }

  /// Borrowed `(key, value)` for entry index `idx`.
  fn kv_at(&self, idx: u32) -> Option<(&[u8], Option<&[u8]>)> {
    let entry = self.entries.get(usize::try_from(idx).ok()?)?;
    Some((self.entry_key(entry), self.entry_value(entry)))
  }

  /// Initial probe slot for `hash` in a power-of-two `buckets` table of length `len`.
  fn bucket_slot(hash: u64, len: usize) -> usize {
    let mask = u64::try_from(len.saturating_sub(1)).unwrap_or(0);
    usize::try_from(hash & mask).unwrap_or(0)
  }

  /// Looks up `key` (whose engine hash is `hash`), returning its entry index if staged.
  fn find_index(&self, key: &[u8], hash: u64) -> Option<usize> {
    let len = self.buckets.len();
    if len == 0 {
      return None;
    }
    let mask = len.saturating_sub(1);
    let mut slot = Self::bucket_slot(hash, len);
    for _ in 0..len {
      let nonzero = (*self.buckets.get(slot)?)?;
      let idx = usize::try_from(nonzero.get().saturating_sub(1)).ok()?;
      let entry = self.entries.get(idx)?;
      if entry.hash == hash && self.entry_key(entry) == key {
        return Some(idx);
      }
      slot = slot.wrapping_add(1) & mask;
    }
    None
  }

  /// Inserts a brand-new `idx` (with `hash`) into `buckets`, assuming free load headroom.
  fn put_bucket(buckets: &mut [Option<NonZeroU32>], idx: usize, hash: u64) {
    let len = buckets.len();
    if len == 0 {
      return;
    }
    let Some(nonzero) = u32::try_from(idx.saturating_add(1))
      .ok()
      .and_then(NonZeroU32::new)
    else {
      return;
    };
    let mask = len.saturating_sub(1);
    let mut slot = Self::bucket_slot(hash, len);
    for _ in 0..len {
      let Some(cell) = buckets.get_mut(slot) else {
        return;
      };
      if cell.is_none() {
        *cell = Some(nonzero);
        return;
      }
      slot = slot.wrapping_add(1) & mask;
    }
  }

  /// Ensures `self.buckets` can hold one additional key within the 3/4 load ceiling.
  fn ensure_bucket_room(&mut self, budget: usize) -> Result<(), Error> {
    let next_count = self.entries.len().saturating_add(1);
    let needed = next_count.saturating_mul(LOAD_DENOMINATOR);
    let cap = self.buckets.len().saturating_mul(LOAD_NUMERATOR);
    if needed <= cap && !self.buckets.is_empty() {
      return Ok(());
    }
    let new_len = self.buckets.len().saturating_mul(2).max(INITIAL_BUCKETS);
    let mut grown = Vec::new();
    grown
      .try_reserve_exact(new_len)
      .map_err(|_| Error::LimitExceeded {
        what: STAGED_ROWS,
        limit: u64::try_from(budget).unwrap_or(u64::MAX),
      })?;
    grown.resize(new_len, None);
    for (idx, entry) in self.entries.iter().enumerate() {
      Self::put_bucket(&mut grown, idx, entry.hash);
    }
    self.buckets = grown;
    Ok(())
  }

  /// Compacts dead overwritten bytes out of `self.arena` when dead bytes pass half the arena past
  /// `budget`, keeping arena memory strictly bounded under repeated overwrites.
  fn maybe_compact_arena(&mut self, budget: usize) {
    if self.dead_bytes == 0
      || self.arena.len() <= budget
      || self.dead_bytes.saturating_mul(COMPACT_DEAD_DIVISOR) < self.arena.len()
    {
      return;
    }
    let mut fresh = Vec::with_capacity(self.staged_bytes);
    for entry in &mut self.entries {
      let key_end = entry.key_offset.saturating_add(entry.key_len);
      let new_key_offset = fresh.len();
      if let Some(key_bytes) = self.arena.get(entry.key_offset..key_end) {
        fresh.extend_from_slice(key_bytes);
      }
      entry.key_offset = new_key_offset;
      if let StagedValue::Put { offset, len, .. } = entry.value {
        let new_val_offset = fresh.len();
        if let Some(val_bytes) = self.arena.get(offset..offset.saturating_add(len)) {
          fresh.extend_from_slice(val_bytes);
        }
        entry.value = StagedValue::Put {
          offset: new_val_offset,
          len,
          cap: len,
        };
      }
    }
    self.arena = fresh;
    self.dead_bytes = 0;
  }

  /// Updates an already-staged entry at `idx`, refusing `LimitExceeded` without mutating when the
  /// net byte change would exceed `budget`.
  fn update_existing(
    &mut self,
    idx: usize,
    value: Option<&[u8]>,
    added: usize,
    budget: usize,
  ) -> Result<(), Error> {
    let limit = u64::try_from(budget).unwrap_or(u64::MAX);
    let Some(entry) = self.entries.get(idx).copied() else {
      return Err(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      });
    };
    let released = entry.key_len.saturating_add(entry.value.len());
    let total = self
      .staged_bytes
      .saturating_sub(released)
      .checked_add(added)
      .filter(|&sum| sum <= budget)
      .ok_or(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      })?;
    let next_value = match (entry.value, value) {
      (StagedValue::Put { offset, cap, .. }, Some(new_bytes)) if new_bytes.len() <= cap => {
        if let Some(dst) = self
          .arena
          .get_mut(offset..offset.saturating_add(new_bytes.len()))
        {
          dst.copy_from_slice(new_bytes);
        }
        StagedValue::Put {
          offset,
          len: new_bytes.len(),
          cap,
        }
      }
      (old, Some(new_bytes)) => {
        self.dead_bytes = self.dead_bytes.saturating_add(old.cap());
        let offset = self.arena.len();
        self.arena.extend_from_slice(new_bytes);
        StagedValue::Put {
          offset,
          len: new_bytes.len(),
          cap: new_bytes.len(),
        }
      }
      (old, None) => {
        self.dead_bytes = self.dead_bytes.saturating_add(old.cap());
        StagedValue::Delete
      }
    };
    if let Some(slot) = self.entries.get_mut(idx) {
      slot.value = next_value;
    }
    self.staged_bytes = total;
    self.maybe_compact_arena(budget);
    Ok(())
  }

  /// Stages `value` (a deletion when `None`) under `key` within `budget`, refusing
  /// `LimitExceeded` without mutating when the addition would exceed `budget`.
  fn stage(&mut self, key: &[u8], value: Option<&[u8]>, budget: usize) -> Result<(), Error> {
    let hash = key_hash(key);
    let added = key.len().saturating_add(value.map_or(0, <[u8]>::len));
    if let Some(idx) = self.find_index(key, hash) {
      return self.update_existing(idx, value, added, budget);
    }
    let limit = u64::try_from(budget).unwrap_or(u64::MAX);
    let total = self
      .staged_bytes
      .checked_add(added)
      .filter(|&sum| sum <= budget)
      .ok_or(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      })?;
    let idx = self.entries.len();
    if u32::try_from(idx.saturating_add(1)).is_err() {
      return Err(Error::LimitExceeded {
        what: STAGED_ROWS,
        limit,
      });
    }
    self.ensure_bucket_room(budget)?;
    let key_offset = self.arena.len();
    self.arena.extend_from_slice(key);
    let staged_value = match value {
      Some(bytes) => {
        let offset = self.arena.len();
        self.arena.extend_from_slice(bytes);
        StagedValue::Put {
          offset,
          len: bytes.len(),
          cap: bytes.len(),
        }
      }
      None => StagedValue::Delete,
    };
    self.entries.push(StagedEntry {
      hash,
      key_offset,
      key_len: key.len(),
      value: staged_value,
    });
    Self::put_bucket(&mut self.buckets, idx, hash);
    self.staged_bytes = total;
    self.sorted_dirty = true;
    Ok(())
  }

  /// Builds or refreshes the prefix-sorted entry index once when new keys were staged since the
  /// last sort.
  fn ensure_sorted(&mut self) {
    if !self.sorted_dirty {
      return;
    }
    self.sorted.clear();
    self.sorted.reserve(self.entries.len());
    for (idx, entry) in self.entries.iter().enumerate() {
      if let Ok(idx_u32) = u32::try_from(idx) {
        let key = self
          .arena
          .get(entry.key_offset..entry.key_offset.saturating_add(entry.key_len))
          .unwrap_or(&[]);
        self.sorted.push((key_prefix(key), idx_u32));
      }
    }
    let arena = &self.arena;
    let entries = &self.entries;
    self.sorted.sort_unstable_by(|a, b| {
      a.0.cmp(&b.0).then_with(|| {
        let ka = entries
          .get(usize::try_from(a.1).unwrap_or(usize::MAX))
          .and_then(|e| arena.get(e.key_offset..e.key_offset.saturating_add(e.key_len)))
          .unwrap_or(&[]);
        let kb = entries
          .get(usize::try_from(b.1).unwrap_or(usize::MAX))
          .and_then(|e| arena.get(e.key_offset..e.key_offset.saturating_add(e.key_len)))
          .unwrap_or(&[]);
        ka.get(PREFIX_BYTES..)
          .unwrap_or(&[])
          .cmp(kb.get(PREFIX_BYTES..).unwrap_or(&[]))
      })
    });
    self.sorted_dirty = false;
  }

  /// First index in `self.sorted` whose key is `>= target` (precondition: `ensure_sorted`).
  fn partition_point_ge(&self, target: &[u8]) -> usize {
    let target_prefix = key_prefix(target);
    self.sorted.partition_point(|&(prefix, idx)| {
      prefix < target_prefix
        || (prefix == target_prefix
          && self
            .entries
            .get(usize::try_from(idx).unwrap_or(usize::MAX))
            .is_some_and(|e| self.entry_key(e) < target))
    })
  }
}

impl SortedBatch for StagedBuffer {
  fn len(&self) -> usize {
    self.sorted.len()
  }

  fn bounds(&self) -> Option<(&[u8], &[u8])> {
    let &(_, first_idx) = self.sorted.first()?;
    let &(_, last_idx) = self.sorted.last()?;
    let first = self
      .entries
      .get(usize::try_from(first_idx).ok()?)
      .map(|e| self.entry_key(e))?;
    let last = self
      .entries
      .get(usize::try_from(last_idx).ok()?)
      .map(|e| self.entry_key(e))?;
    Some((first, last))
  }

  fn visit<'a>(
    &'a self,
    mut f: impl FnMut(&'a [u8], Option<&'a [u8]>, u64) -> Result<(), Error>,
  ) -> Result<(), Error> {
    for &(_, idx) in &self.sorted {
      if let Some(entry) = self.entries.get(usize::try_from(idx).unwrap_or(usize::MAX)) {
        f(self.entry_key(entry), self.entry_value(entry), entry.hash)?;
      }
    }
    Ok(())
  }
}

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

/// A write buffer over the engine: each key's staged value (`Some`) or deletion (`None`) stored in
/// a flat contiguous [`StagedBuffer`].
pub(crate) struct StagedRows<'a, F: BlockFile> {
  base: &'a mut ShardDb<F>,
  writes: StagedBuffer,
  budget: usize,
  bounds: LogBounds,
}

impl<'a, F: BlockFile> StagedRows<'a, F> {
  /// An empty buffer over `base`, holding at most `budget` staged key and value bytes.
  pub(crate) fn new(base: &'a mut ShardDb<F>, bounds: LogBounds, budget: usize) -> Self {
    Self::with_buffer(base, StagedBuffer::default(), bounds, budget)
  }

  /// An empty buffer over `base`, reusing the backing allocations of `writes`.
  pub(crate) fn with_buffer(
    base: &'a mut ShardDb<F>,
    mut writes: StagedBuffer,
    bounds: LogBounds,
    budget: usize,
  ) -> Self {
    writes.clear_for_reuse();
    Self {
      base,
      writes,
      budget,
      bounds,
    }
  }

  /// Makes the staged rows ready to reach the engine at once (`ShardDb::prepare_sorted_batch`):
  /// every step the engine may refuse (a rotation, a flush, a batch's own pages) runs here, so a
  /// refusal leaves every row as it was and the [`PreparedStaged::commit`] that follows cannot
  /// be refused. A landing prepares before its log trailer is written.
  pub(crate) fn prepare(self) -> Result<PreparedStaged<'a, F>, Error> {
    let StagedRows {
      base, mut writes, ..
    } = self;
    writes.ensure_sorted();
    let prepared = base.prepare_sorted_batch(&writes)?;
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
  /// buffered batch onto a tight store), and returns the emptied [`StagedBuffer`] for reuse.
  pub(crate) fn commit_to_base_with_fold_reuse(
    self,
    fold: impl FnOnce(&mut ShardDb<F>) -> Result<bool, Error>,
  ) -> (StagedBuffer, Result<(), Error>) {
    let StagedRows {
      base, mut writes, ..
    } = self;
    writes.ensure_sorted();
    let prepared = match base.prepare_sorted_batch(&writes) {
      Ok(prepared) => prepared,
      Err(error) if error.wants_extents() => match fold(base) {
        Ok(true) => match base.prepare_sorted_batch(&writes) {
          Ok(prepared) => prepared,
          Err(err) => {
            writes.clear_for_reuse();
            return (writes, Err(err));
          }
        },
        Ok(false) => {
          writes.clear_for_reuse();
          return (writes, Err(error));
        }
        Err(err) => {
          writes.clear_for_reuse();
          return (writes, Err(err));
        }
      },
      Err(error) => {
        writes.clear_for_reuse();
        return (writes, Err(error));
      }
    };
    let committed = base.commit_sorted_batch(prepared, &writes);
    writes.clear_for_reuse();
    (writes, committed)
  }
}

/// Staged rows the engine made ready to take ([`StagedRows::prepare`]): committed, or given back
/// with whatever the engine set aside for them released.
#[must_use]
pub(crate) struct PreparedStaged<'a, F: BlockFile> {
  base: &'a mut ShardDb<F>,
  writes: StagedBuffer,
  prepared: PreparedBatch,
}

impl<F: BlockFile> PreparedStaged<'_, F> {
  /// Every staged row into the engine.
  pub(crate) fn commit(self) -> Result<(), Error> {
    self.base.commit_sorted_batch(self.prepared, &self.writes)
  }

  /// Gives the preparation back, no row written.
  pub(crate) fn abort(self) -> Result<(), Error> {
    self.base.abort_batch(self.prepared)
  }
}

impl<F: BlockFile> RowStore for StagedRows<'_, F> {
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, Error> {
    let hash = key_hash(key);
    if let Some(idx) = self.writes.find_index(key, hash) {
      return match self
        .writes
        .entries
        .get(idx)
        .and_then(|e| self.writes.entry_value(e))
      {
        Some(staged) => {
          value.clear();
          value.extend_from_slice(staged);
          Ok(true)
        }
        None => Ok(false),
      };
    }
    self.base.get_hashed(key, hash, value)
  }

  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
    self.writes.stage(key, Some(value), self.budget)
  }

  fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
    self.writes.stage(key, None, self.budget)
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
    self.writes.ensure_sorted();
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
    let hash = key_hash(key);
    let is_staged_put = self
      .writes
      .find_index(key, hash)
      .and_then(|idx| self.writes.entries.get(idx))
      .is_some_and(|e| matches!(e.value, StagedValue::Put { .. }));
    let end = if is_staged_put {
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
  writes: &StagedBuffer,
  (from, to): (&[u8], Option<&[u8]>),
  page: &Rows,
  (limit, taken): (usize, &mut usize),
  (out, next): (&mut Rows, &mut Vec<u8>),
) -> bool {
  if to.is_some_and(|hi| from >= hi) {
    return false;
  }
  let start = writes.partition_point_ge(from);
  let stop = to.map_or(writes.sorted.len(), |hi| writes.partition_point_ge(hi));
  let mut staged = writes
    .sorted
    .get(start..stop)
    .unwrap_or(&[])
    .iter()
    .filter_map(|&(_, idx)| writes.kv_at(idx))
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
  staged: &mut Peekable<impl Iterator<Item = (&'r [u8], Option<&'r [u8]>)>>,
  based: &mut Peekable<impl Iterator<Item = (&'r [u8], &'r [u8])>>,
) -> Option<(&'r [u8], Option<&'r [u8]>)> {
  let order = match (staged.peek(), based.peek()) {
    (None, None) => return None,
    (Some(_), None) => Ordering::Less,
    (None, Some(_)) => Ordering::Greater,
    (Some((staged_key, _)), Some((base_key, _))) => staged_key.cmp(base_key),
  };
  if order == Ordering::Greater {
    return based.next().map(|(key, value)| (key, Some(value)));
  }
  if order == Ordering::Equal {
    based.next();
  }
  staged.next()
}

#[cfg(test)]
mod tests;
