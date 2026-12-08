//! Oracle tests of [`super::StagedRows`] against a serial reference map (A-946 R19): every page,
//! read and flush of the buffer over a real engine must equal the map's.

use std::collections::BTreeMap;

use hyper_block::sim::SimFile;
use mantle_engine::error::Error;
use mantle_engine::rows::Rows;
use mantle_engine::shard_db::ShardDb;

use super::{LogBounds, RowStore, StagedRows};

/// Log bounds no test row reaches: only `payload_bounds_for` reads them.
const BOUNDS: LogBounds = LogBounds {
  preamble_len: 48,
  pre_end: 1000,
  new_end: 2000,
};

/// An in-memory engine small enough that a few hundred rows pack into its trunk, so pages merge
/// the memtable with packed leaves and a deletion hides a packed row.
fn sim_rows_db(seed: u64) -> ShardDb<SimFile> {
  let sim = SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    seed,
  )
  .unwrap();
  ShardDb::create(
    sim,
    mantle_engine::store::Config {
      page_size: 4096,
      extent_pages: 32,
      max_extents: 8,
    },
    1024,
    mantle_engine::trunk::TrunkConfig {
      fanout: 4,
      leaf_entries: 64,
    },
  )
  .unwrap()
}

/// The next step of a seeded xorshift history.
fn next_random(state: &mut u64) -> u64 {
  *state ^= *state << 13;
  *state ^= *state >> 7;
  *state ^= *state << 17;
  *state
}

fn key_of(index: u64) -> Vec<u8> {
  format!("k{index:04}").into_bytes()
}

/// Every live row of `[from, end)` read page by page through `rows`, each page checked: at most
/// `limit` rows, a page that continues full, and its continuation past its last row.
fn paged(
  rows: &mut impl RowStore,
  (from, end): (&[u8], Option<&[u8]>),
  limit: usize,
) -> Vec<(Vec<u8>, Vec<u8>)> {
  let mut found: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
  let mut cursor = from.to_vec();
  let (mut out, mut next) = (Rows::new(), Vec::new());
  loop {
    out.clear();
    let more = rows.scan(&cursor, end, limit, &mut out, &mut next).unwrap();
    assert!(out.len() <= limit);
    found.extend(
      out
        .iter()
        .map(|(key, value)| (key.to_vec(), value.to_vec())),
    );
    if !more {
      return found;
    }
    assert_eq!(out.len(), limit, "a page that continues is full");
    assert!(found.last().is_none_or(|(last, _)| next > *last));
    cursor.clone_from(&next);
  }
}

fn model_range(
  model: &BTreeMap<Vec<u8>, Vec<u8>>,
  (from, end): (&[u8], Option<&[u8]>),
) -> Vec<(Vec<u8>, Vec<u8>)> {
  model
    .iter()
    .filter(|(key, _)| key.as_slice() >= from && end.is_none_or(|end| key.as_slice() < end))
    .map(|(key, value)| (key.clone(), value.clone()))
    .collect()
}

/// Applies one generated step to both the buffer and the model: a put of a new or existing key,
/// a deletion, or a run of five deletions over consecutive keys.
fn generated_step(
  staged: &mut impl RowStore,
  model: &mut BTreeMap<Vec<u8>, Vec<u8>>,
  (step, state): (u64, &mut u64),
) {
  let index = next_random(state) % 262;
  match next_random(state) % 4 {
    0 | 1 => {
      let value = format!("s{step}").into_bytes();
      staged.put(&key_of(index), &value).unwrap();
      model.insert(key_of(index), value);
    }
    2 => {
      staged.delete(&key_of(index)).unwrap();
      model.remove(&key_of(index));
    }
    _ => {
      for run in index..index + 5 {
        staged.delete(&key_of(run)).unwrap();
        model.remove(&key_of(run));
      }
    }
  }
}

fn seed_base_and_model(seed: u64) -> (ShardDb<SimFile>, BTreeMap<Vec<u8>, Vec<u8>>) {
  let mut base = sim_rows_db(seed);
  let mut model = BTreeMap::new();
  for index in (0..240u64).step_by(2) {
    let value = format!("base{index}").into_bytes();
    base.put(&key_of(index), &value).unwrap();
    model.insert(key_of(index), value);
  }
  for index in (0..240u64).step_by(14) {
    base.delete(&key_of(index)).unwrap();
    model.remove(&key_of(index));
  }
  (base, model)
}

fn assert_staged_ranges(staged: &mut impl RowStore, model: &BTreeMap<Vec<u8>, Vec<u8>>, seed: u64) {
  let (k50, k150, k100) = (key_of(50), key_of(150), key_of(100));
  let ranges: [(&[u8], Option<&[u8]>); 5] = [
    (b"", None),
    (&k50, Some(&k150)),
    (&k100, Some(&k100)),
    (b"k0260", None),
    (b"k0", Some(b"k1")),
  ];
  for limit in [1usize, 2, 3, 7, 64] {
    for range in ranges {
      assert_eq!(
        paged(staged, range, limit),
        model_range(model, range),
        "seed {seed} limit {limit} range {range:?}"
      );
    }
  }
  let (mut out, mut next) = (Rows::new(), Vec::new());
  assert!(staged.scan(&k50, None, 0, &mut out, &mut next).unwrap());
  assert!(out.is_empty());
  assert_eq!(next, k50);
}

fn assert_staged_gets(staged: &mut impl RowStore, model: &BTreeMap<Vec<u8>, Vec<u8>>, seed: u64) {
  let mut value = Vec::new();
  for index in 0..270u64 {
    let found = staged.get(&key_of(index), &mut value).unwrap();
    assert_eq!(
      found.then(|| value.clone()),
      model.get(&key_of(index)).cloned(),
      "seed {seed} key {index}"
    );
  }
}

/// A-946 R19 (`StagedRows` oracle): Do: fill an engine with every even key (some deleted again
/// in the engine, so its continuations can name a deletion), stage a seeded history of puts,
/// overwrites, deletions and runs of deletions over it, then page several ranges at limits 1, 2,
/// 3, 7 and 64, read every key, flush, and page the engine.
///
/// Expect: every page sequence, read and the flushed engine equal the reference map; a limit of 0
/// answers `true` with `next` the range's start and no rows.
#[test]
fn staged_rows_page_read_and_flush_as_the_reference_map() {
  for seed in [1u64, 7, 42] {
    let (mut base, mut model) = seed_base_and_model(seed);
    let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for step in 0..400 {
      generated_step(&mut staged, &mut model, (step, &mut state));
    }
    assert_staged_ranges(&mut staged, &model, seed);
    assert_staged_gets(&mut staged, &model, seed);
    staged.commit_to_base().unwrap();
    assert_eq!(
      paged(&mut base, (b"", None), 7),
      model_range(&model, (b"", None))
    );
  }
}

/// A-946 R19 (`StagedRows` memory bound): Do: over a buffer of 10 staged bytes, stage a 10-byte
/// row, a 3-byte one, shrink the first to 6 bytes, stage the 3-byte one again, stage a deletion,
/// then one more row.
///
/// Expect: the second and last stagings refuse `LimitExceeded` naming the 10-byte bound with
/// nothing staged (their keys read as before); an overwrite frees what it replaced, so the
/// shrunk buffer takes the second row.
#[test]
fn staged_rows_refuse_past_their_budget_with_nothing_staged() {
  let mut base = sim_rows_db(3);
  base.put(b"a", b"base").unwrap();
  let mut staged = StagedRows::new(&mut base, BOUNDS, 10);
  staged.put(b"k1", b"12345678").unwrap();
  let refused = staged.put(b"k2", b"x");
  assert!(
    matches!(refused, Err(Error::LimitExceeded { limit: 10, .. })),
    "{refused:?}"
  );
  let mut value = Vec::new();
  assert!(!staged.get(b"k2", &mut value).unwrap());
  staged.put(b"k1", b"1234").unwrap();
  staged.put(b"k2", b"x").unwrap();
  staged.delete(b"a").unwrap();
  let refused = staged.put(b"b", b"");
  assert!(
    matches!(refused, Err(Error::LimitExceeded { limit: 10, .. })),
    "{refused:?}"
  );
  assert!(!staged.get(b"a", &mut value).unwrap());
  assert!(!staged.get(b"b", &mut value).unwrap());
  staged.commit_to_base().unwrap();
  assert_eq!(
    paged(&mut base, (b"", None), 3),
    vec![
      (b"k1".to_vec(), b"1234".to_vec()),
      (b"k2".to_vec(), b"x".to_vec())
    ]
  );
}

/// A-946 R19 (split log bounds): Do: over an engine holding one row, stage a value under a
/// second key and a deletion under a third, and ask each key's place bounds of the buffer and of
/// the engine.
///
/// Expect: only the key the buffer holds a value for may name the incoming record's bytes
/// (`new_end`); the engine's own row, the deleted key, and an unknown key are held to `pre_end`;
/// the engine alone knows no log.
#[test]
fn staged_rows_bound_only_their_own_rows_by_the_incoming_record() {
  let mut base = sim_rows_db(5);
  base.put(b"engine", b"row").unwrap();
  assert_eq!(RowStore::payload_bounds_for(&base, b"engine"), None);
  let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
  staged.put(b"staged", b"row").unwrap();
  staged.delete(b"deleted").unwrap();
  let pre = Some((BOUNDS.preamble_len, BOUNDS.pre_end));
  assert_eq!(staged.payload_bounds_for(b"engine"), pre);
  assert_eq!(staged.payload_bounds_for(b"deleted"), pre);
  assert_eq!(staged.payload_bounds_for(b"unknown"), pre);
  assert_eq!(
    staged.payload_bounds_for(b"staged"),
    Some((BOUNDS.preamble_len, BOUNDS.new_end))
  );
}

/// A-946 R19b (an empty or inverted range pages nothing): Do: stage a value and a deletion over
/// an engine row, then page `[k, k)` and `[k0003, k0001)` through the buffer.
///
/// Expect: each page is the last (`false`) with no row and no continuation key; neither panics,
/// as an ordered map's range over a start past its end would.
#[test]
fn staged_rows_page_an_empty_or_inverted_range_as_nothing() {
  let mut base = sim_rows_db(9);
  base.put(&key_of(1), b"engine").unwrap();
  let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
  staged.put(&key_of(2), b"staged").unwrap();
  staged.delete(&key_of(1)).unwrap();
  for (from, end) in [(key_of(2), key_of(2)), (key_of(3), key_of(1))] {
    let (mut out, mut next) = (Rows::new(), b"stale".to_vec());
    let more = staged
      .scan(&from, Some(&end), 4, &mut out, &mut next)
      .unwrap();
    assert!(!more, "an empty range has no further page");
    assert!(out.is_empty(), "an empty range holds no row");
    assert!(next.is_empty(), "an empty range names no continuation");
  }
}

/// A-946 R20 (`commit_to_base` prepares the whole batch before it writes a row): Do: learn how
/// many same-sized rows one engine takes under a zero metadata limit, fill a fresh engine to one
/// row short of that, then flush a buffer staging two new rows.
///
/// Expect: the flush returns the engine's `LimitExceeded` and the engine holds exactly the
/// filler rows: neither staged row was written, though the first alone would have fit.
#[test]
fn staged_rows_flush_refused_past_the_engines_room_writes_no_row() {
  let filler = |index: u64| {
    let mut key = b"z".to_vec();
    key.extend_from_slice(&index.to_be_bytes());
    key
  };
  let capacity = {
    let mut probe = sim_rows_db(11);
    probe.set_metadata_limit(Some(0));
    (0..(1u64 << 20))
      .find(|&index| probe.put(&filler(index), &[]).is_err())
      .unwrap()
  };
  let mut base = sim_rows_db(11);
  base.set_metadata_limit(Some(0));
  for index in 0..capacity - 1 {
    base.put(&filler(index), &[]).unwrap();
  }
  let before = paged(&mut base, (b"", None), 64);
  let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
  staged.put(&filler(capacity + 10), &[]).unwrap();
  staged.put(&filler(capacity + 11), &[]).unwrap();
  let refused = staged.commit_to_base();
  assert!(
    matches!(refused, Err(Error::LimitExceeded { .. })),
    "{refused:?}"
  );
  assert_eq!(paged(&mut base, (b"", None), 64), before);
}

/// A-946 R20 (an overwritten key under a full engine, as the R19 review's `p1b` overwrote row
/// `A`): Do: fill an engine under a zero metadata limit to one row short of what it takes, its
/// first row `A` holding `old`, then flush a buffer overwriting `A` and adding three more rows
/// (past the room left, which is under three rows less `A`'s).
///
/// Expect: the engine's `LimitExceeded`, `A` still holding `old`, and every row as it was: R19
/// wrote `A` first and could not take it back.
#[test]
fn staged_rows_flush_refused_leaves_an_overwritten_key_as_it_was() {
  let filler = |index: u64| {
    let mut key = b"z".to_vec();
    key.extend_from_slice(&index.to_be_bytes());
    key
  };
  let capacity = {
    let mut probe = sim_rows_db(11);
    probe.set_metadata_limit(Some(0));
    (0..(1u64 << 20))
      .find(|&index| probe.put(&filler(index), &[]).is_err())
      .unwrap()
  };
  let mut base = sim_rows_db(11);
  base.set_metadata_limit(Some(0));
  base.put(b"A", b"old").unwrap();
  for index in 0..capacity - 2 {
    base.put(&filler(index), &[]).unwrap();
  }
  let before = paged(&mut base, (b"", None), 64);
  let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
  staged.put(b"A", b"new").unwrap();
  for index in capacity + 10..capacity + 13 {
    staged.put(&filler(index), &[]).unwrap();
  }
  let refused = staged.commit_to_base();
  assert!(
    matches!(refused, Err(Error::LimitExceeded { .. })),
    "{refused:?}"
  );
  let mut value = Vec::new();
  assert!(base.get(b"A", &mut value).unwrap());
  assert_eq!(value, b"old");
  assert_eq!(paged(&mut base, (b"", None), 64), before);
}

/// Asserts deleting a staged key at exact budget frees its value bytes, re-deleting succeeds,
/// growing a deleted key past budget refuses without mutating, and shrinking frees room to regrow.
fn assert_budget_delete_and_regrow(staged: &mut StagedRows<'_, SimFile>) {
  let mut val = Vec::new();
  staged.delete(b"k1").unwrap();
  assert!(!staged.get(b"k1", &mut val).unwrap());
  staged.put(b"k2", b"123456").unwrap();
  staged.delete(b"k1").unwrap();
  let err = staged.put(b"k1", b"z").unwrap_err();
  assert!(matches!(err, Error::LimitExceeded { limit: 10, .. }));
  assert!(!staged.get(b"k1", &mut val).unwrap());
  staged.put(b"k2", b"123").unwrap();
  staged.put(b"k1", b"xyz").unwrap();
  staged.put(b"", b"").unwrap();
}

/// Asserts a zero-byte staged budget allows only `(b"", b"")` and refuses non-empty puts/deletes.
fn assert_zero_budget_refusals(base: &mut ShardDb<SimFile>) {
  let mut zero = StagedRows::new(base, BOUNDS, 0);
  zero.put(b"", b"").unwrap();
  assert!(matches!(
    zero.put(b"a", b""),
    Err(Error::LimitExceeded { limit: 0, .. })
  ));
  assert!(matches!(
    zero.delete(b"k1"),
    Err(Error::LimitExceeded { limit: 0, .. })
  ));
}

/// W10-A R1 P4 (`StagedRows::stage_at_budget` boundary semantics): Do: fill a 10-byte buffer with
/// `k1` (2+8 = 10 B), attempt a larger overwrite (`2+9 = 11 B`), apply an equal-size overwrite
/// (`2+8 = 10 B`), exercise delete/re-delete/regrow at exact budget, and exercise a `budget == 0`
/// buffer.
///
/// Expect: larger overwrites at exact budget refuse `LimitExceeded { limit: 10, .. }` without
/// mutating `k1`; equal-size overwrites and re-deletes succeed in place; deletes free replaced
/// value bytes; `budget == 0` accepts only `(b"", b"")` and refuses non-empty puts or deletes.
#[test]
fn staged_rows_stage_at_budget_handles_overwrites_deletes_and_zero_budget() {
  let mut base = sim_rows_db(13);
  base.put(b"k1", b"base1").unwrap();
  base.put(b"k2", b"base2").unwrap();
  let mut val = Vec::new();

  let mut staged = StagedRows::new(&mut base, BOUNDS, 10);
  staged.put(b"k1", b"12345678").unwrap();
  let err = staged.put(b"k1", b"123456789").unwrap_err();
  assert!(matches!(err, Error::LimitExceeded { limit: 10, .. }));
  assert!(staged.get(b"k1", &mut val).unwrap());
  assert_eq!(val, b"12345678", "refused larger overwrite must not mutate");

  staged.put(b"k1", b"abcdefgh").unwrap();
  val.clear();
  assert!(staged.get(b"k1", &mut val).unwrap());
  assert_eq!(val, b"abcdefgh", "equal-size overwrite at exact budget");

  assert_budget_delete_and_regrow(&mut staged);
  drop(staged);
  assert_zero_budget_refusals(&mut base);
}

/// W11-C (`StagedBuffer` dead-byte compaction): Do: over a tight 128-byte budget, repeatedly
/// overwrite the same key with growing and shrinking payloads across 200 iterations, then read,
/// scan, and commit to base.
///
/// Expect: dead-byte compaction keeps the backing arena bounded (never growing unboundedly with
/// overwrite count), every intermediate `get` matches the latest value, and the committed engine
/// holds the exact final row.
#[test]
fn staged_buffer_compacts_dead_arena_bytes_under_repeated_overwrites() {
  let mut base = sim_rows_db(19);
  let mut staged = StagedRows::new(&mut base, BOUNDS, 128);
  let mut val = Vec::new();
  for round in 0..200u32 {
    let payload_len = usize::try_from((round % 40) + 1).unwrap();
    let byte = u8::try_from((round % 251) + 1).unwrap();
    let expected = vec![byte; payload_len];
    staged.put(b"hot-key", &expected).unwrap();
    assert!(staged.get(b"hot-key", &mut val).unwrap());
    assert_eq!(val, expected);
  }
  assert!(
    staged.writes.arena.len() <= 256,
    "compaction must bound dead arena bytes (got {} B)",
    staged.writes.arena.len()
  );
  let final_val = val.clone();
  staged.commit_to_base().unwrap();
  assert_eq!(
    paged(&mut base, (b"", None), 8),
    vec![(b"hot-key".to_vec(), final_val)]
  );
}

/// W11-C (`StagedBuffer` reuse across commits): Do: commit three consecutive landings using one
/// recycled [`super::StagedBuffer`] through `StagedRows::with_buffer` and
/// `commit_to_base_with_fold_reuse`, mixing puts, overwrites, and deletes.
///
/// Expect: the recycled buffer retains nonzero capacity across commits (non-vacuity), leaks zero
/// stale entries from earlier batches, and produces the exact oracle state in the engine.
#[test]
fn staged_buffer_reuses_capacity_across_sequential_commits_without_stale_rows() {
  let mut base = sim_rows_db(23);
  let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
  let mut buffer = super::StagedBuffer::default();
  for round in 0..3u64 {
    let mut staged = StagedRows::with_buffer(&mut base, buffer, BOUNDS, usize::MAX);
    for idx in 0..30u64 {
      let key = key_of(round * 20 + idx);
      let val = format!("r{round}-v{idx}").into_bytes();
      staged.put(&key, &val).unwrap();
      model.insert(key, val);
    }
    if round > 0 {
      let del_key = key_of((round - 1) * 20);
      staged.delete(&del_key).unwrap();
      model.remove(&del_key);
    }
    let (returned, committed) = staged.commit_to_base_with_fold_reuse(|_| Ok(true));
    committed.unwrap();
    buffer = returned;
    assert!(
      buffer.arena.capacity() > 0
        && buffer.entries.capacity() > 0
        && !buffer.buckets.is_empty()
        && buffer.buckets.iter().all(Option::is_none),
      "reused StagedBuffer should keep sub-floor capacity and zeroed buckets across rounds"
    );
    assert!(buffer.entries.is_empty() && buffer.arena.is_empty());
  }
  assert_eq!(
    paged(&mut base, (b"", None), 32),
    model_range(&model, (b"", None))
  );
}

/// W11-C R1 P2 #1 (`StagedBuffer::ensure_sorted` short NUL-padded key order): Do: stage `<= 8`-byte
/// and `> 8`-byte keys sharing zero-padded 8-byte prefixes (`""`, `"\0"`, `"\0\0"`, `"a"`,
/// `"a\0"`, `"a\0\0\0\0\0\0"`, `"a\0\0\0\0\0\0\0"`, `"a\0\0\0\0\0\0\0\0"`, `"a\0\0\0\0\0\0\0x"`)
/// in strictly descending order over a seeded base, then run bounded/unbounded scans at multiple
/// limits and commit to base.
///
/// Expect: every scan and the committed engine match `BTreeMap` in strict lexicographic order, and
/// `prepare`/`commit_to_base` never refuses valid writes as out of order.
#[test]
fn staged_rows_order_short_nul_padded_keys_identically_to_btree_map() {
  let mut base = sim_rows_db(29);
  let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
  base.put(b"a\0", b"base-a0").unwrap();
  model.insert(b"a\0".to_vec(), b"base-a0".to_vec());
  base.put(b"b", b"base-b").unwrap();
  model.insert(b"b".to_vec(), b"base-b".to_vec());

  let descending: &[(&[u8], &[u8])] = &[
    (b"aa", b"v-aa"),
    (b"a\0\0\0\0\0\0\0x", b"v-a7x"),
    (b"a\0\0\0\0\0\0\0\0", b"v-a8"),
    (b"a\0\0\0\0\0\0\0", b"v-a7"),
    (b"a\0\0\0\0\0\0", b"v-a6"),
    (b"a\0", b"v-a1"),
    (b"a", b"v-a"),
    (b"\0\0", b"v-00"),
    (b"\0", b"v-0"),
    (b"", b"v-empty"),
  ];
  let mut staged = StagedRows::new(&mut base, BOUNDS, usize::MAX);
  for &(key, val) in descending {
    staged.put(key, val).unwrap();
    model.insert(key.to_vec(), val.to_vec());
  }

  let ranges: [(&[u8], Option<&[u8]>); 6] = [
    (b"", None),
    (b"", Some(b"\0")),
    (b"a", Some(b"a\0")),
    (b"a\0", Some(b"a\0\0\0\0\0\0\0")),
    (b"a\0\0\0\0\0\0\0", Some(b"a\0\0\0\0\0\0\0x")),
    (b"\0", Some(b"aa")),
  ];
  for limit in [1usize, 2, 16] {
    for range in ranges {
      assert_eq!(
        paged(&mut staged, range, limit),
        model_range(&model, range),
        "limit {limit} range {range:?}"
      );
    }
  }
  staged.commit_to_base().unwrap();
  assert_eq!(
    paged(&mut base, (b"", None), 16),
    model_range(&model, (b"", None))
  );
}

/// W11-C R1 P2 #3 (`StagedBuffer` arena bound under multi-key shrink-in-place overwrites): Do:
/// under a 64 KiB budget, repeatedly stage a 40 KiB payload on 1,500 distinct keys and shrink each
/// key in place to `b""`, then stage one more 40 KiB key and commit to base.
///
/// Expect: arena length stays bounded (`<= 2 * budget`) and arena capacity stays `O(budget)`
/// across the whole loop, every key reads back its exact value, and `commit_to_base` matches the
/// `BTreeMap` oracle.
#[test]
fn staged_buffer_bounds_arena_under_multi_key_shrink_in_place_overwrites() {
  let mut base = sim_rows_db(31);
  let budget = 64 * 1024;
  let mut staged = StagedRows::new(&mut base, BOUNDS, budget);
  let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
  let big = vec![0x55u8; 40 * 1024];
  let mut peak_len = 0usize;
  let mut peak_cap = 0usize;
  for idx in 0..1_500u32 {
    let key = format!("m{idx:05}").into_bytes();
    staged.put(&key, &big).unwrap();
    peak_len = peak_len.max(staged.writes.arena.len());
    peak_cap = peak_cap.max(staged.writes.arena.capacity());
    staged.put(&key, b"").unwrap();
    peak_len = peak_len.max(staged.writes.arena.len());
    peak_cap = peak_cap.max(staged.writes.arena.capacity());
    model.insert(key, Vec::new());
  }
  assert!(
    peak_len <= budget * 2,
    "arena len exceeded 2x budget: peak_len={peak_len}, budget={budget}"
  );
  assert!(
    peak_cap <= budget * 4,
    "arena capacity exceeded 4x budget: peak_cap={peak_cap}, budget={budget}"
  );
  staged.put(b"final-large", &big).unwrap();
  let mut val = Vec::new();
  assert!(staged.get(b"final-large", &mut val).unwrap());
  assert_eq!(val, big);
  assert!(
    staged.writes.arena.len() <= budget * 2,
    "stage() must compact when crossing budget with >50% slack (len={})",
    staged.writes.arena.len()
  );
  // Shrink `final-large` to fit `sim_rows_db`'s 4 KiB branch pages before committing to base.
  staged.put(b"final-large", b"final-ok").unwrap();
  model.insert(b"final-large".to_vec(), b"final-ok".to_vec());
  staged.commit_to_base().unwrap();
  assert_eq!(
    paged(&mut base, (b"", None), 64),
    model_range(&model, (b"", None))
  );

  // Non-vacuity: `stage()` itself compacts when a new key pushes `arena.len()` past `budget` with
  // >= 50% shrink-in-place waste.
  let mut stage_base = sim_rows_db(32);
  let mut stage_only = StagedRows::new(&mut stage_base, BOUNDS, budget);
  let fifty_kib = vec![0xAAu8; 50 * 1024];
  stage_only.put(b"k0", &fifty_kib).unwrap();
  stage_only.put(b"k0", b"").unwrap();
  assert_eq!(stage_only.writes.arena.len(), 2 + fifty_kib.len());
  stage_only.put(b"k1", &big).unwrap();
  assert_eq!(
    stage_only.writes.arena.len(),
    2 + 2 + big.len(),
    "stage() must compact when crossing budget with >= 50% waste"
  );
}

/// W11-C R1 P3 (`StagedBuffer::clear_for_reuse` true bucket reuse): Do: commit three rounds of 40
/// distinct keys each reusing one [`super::StagedBuffer`], recording `buckets.as_ptr()` and
/// `buckets.capacity()` after round 1.
///
/// Expect: rounds 2 and 3 keep the exact same `buckets` allocation pointer and capacity with zero
/// re-doubling or reallocation while sub-floor, and every bucket slot is `None` after clear.
#[test]
fn staged_buffer_reuses_bucket_table_allocation_in_place_across_rounds() {
  let mut base = sim_rows_db(37);
  let mut buffer = super::StagedBuffer::default();
  let mut first_ptr: Option<*const Option<std::num::NonZeroU32>> = None;
  let mut first_cap = 0usize;
  for round in 0..3u64 {
    let mut staged = StagedRows::with_buffer(&mut base, buffer, BOUNDS, usize::MAX);
    for idx in 0..40u64 {
      let key = key_of(round * 100 + idx);
      staged.put(&key, b"val").unwrap();
    }
    let (returned, committed) = staged.commit_to_base_with_fold_reuse(|_| Ok(true));
    committed.unwrap();
    buffer = returned;
    assert!(!buffer.buckets.is_empty(), "sub-floor buckets kept live");
    assert!(buffer.buckets.iter().all(Option::is_none));
    if let Some(expected_ptr) = first_ptr {
      assert_eq!(
        buffer.buckets.as_ptr(),
        expected_ptr,
        "buckets allocation must be reused in place on round {round}"
      );
      assert_eq!(buffer.buckets.capacity(), first_cap);
    } else {
      first_ptr = Some(buffer.buckets.as_ptr());
      first_cap = buffer.buckets.capacity();
    }
  }
}
