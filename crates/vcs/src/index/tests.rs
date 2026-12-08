//! Behavioral, byte-for-byte determinism oracle, and hostile-input tests for
//! [`SortedRunBuilder`] (§4.17.1 "Objects" item 3; A-722).

use crate::content::{ContentId, ContentRefused, ContentStore};
use crate::index::{Index, IndexRefused, NewRow, SortedRunBuilder};
use crate::table::TableRefused;

/// Shape: window small enough that ~4 rows fill a table, exercising 20+ table boundaries in tests.
const WINDOW: usize = 256;

/// Shape: generous test store budget for multi-table determinism and deduplication checks.
const BUDGET: u64 = 1 << 20;

/// One synthetic row fed identically to both the reference (`insert` + `seal_all`) and streaming paths.
struct SampleRow {
  key: Vec<u8>,
  contents: Vec<ContentId>,
  payload: Vec<u8>,
}

/// Builds a fresh store with `WINDOW` and `BUDGET`.
fn test_store() -> ContentStore {
  ContentStore::new(BUDGET, WINDOW).unwrap()
}

/// Builds `count` strictly ascending git-shaped rows (`b'o'` object rows naming `pack`, then
/// `b'p'` position rows naming nothing) spanning many 256-byte tables.
fn build_git_shaped_rows(pack: ContentId, base_pos: u64, count: u64) -> Vec<SampleRow> {
  let mut rows = Vec::with_capacity(usize::try_from(count * 2).unwrap());
  for idx in 0..count {
    let mut key = vec![b'o'];
    key.extend_from_slice(&idx.to_be_bytes());
    key.extend_from_slice(&[0xAB; 12]);
    let mut payload = vec![3u8];
    payload.extend_from_slice(&idx.to_le_bytes());
    payload.extend_from_slice(&(base_pos + idx).to_le_bytes());
    rows.push(SampleRow {
      key,
      contents: vec![pack],
      payload,
    });
  }
  for idx in 0..count {
    let pos = base_pos + idx;
    let mut key = vec![b'p'];
    key.extend_from_slice(&pos.to_be_bytes());
    let mut payload = idx.to_be_bytes().to_vec();
    payload.extend_from_slice(&[0xAB; 12]);
    rows.push(SampleRow {
      key,
      contents: Vec::new(),
      payload,
    });
  }
  rows
}

/// Reference oracle: inserts every row via `Index::insert` and seals via `Index::seal_all`.
fn apply_reference(index: &mut Index, store: &mut ContentStore, rows: &[SampleRow]) {
  for row in rows {
    index
      .insert(
        store,
        NewRow {
          key: &row.key,
          contents: &row.contents,
          payload: &row.payload,
        },
      )
      .unwrap();
  }
  index.seal_all(store).unwrap();
}

/// Pushes every row in `rows` into `builder`, expecting success.
fn push_all(builder: &mut SortedRunBuilder, store: &mut ContentStore, rows: &[SampleRow]) {
  for row in rows {
    builder
      .push(
        store,
        NewRow {
          key: &row.key,
          contents: &row.contents,
          payload: &row.payload,
        },
      )
      .unwrap();
  }
}

/// Streaming path: pushes every row through `SortedRunBuilder` and finishes into `index`.
fn apply_streamed(index: &mut Index, store: &mut ContentStore, rows: &[SampleRow]) -> u64 {
  let expected = u64::try_from(rows.len()).unwrap();
  let mut builder = SortedRunBuilder::new(expected);
  push_all(&mut builder, store, rows);
  builder.finish_into(index, store).unwrap()
}

/// Asserts exact bit-for-bit equality between `streamed` and `reference` indexes and stores.
fn assert_indexes_identical(
  streamed: &Index,
  streamed_store: &ContentStore,
  reference: &Index,
  reference_store: &ContentStore,
  pack: &ContentId,
) {
  assert_eq!(
    streamed.runs, reference.runs,
    "Run structs must match bit-for-bit"
  );
  assert_eq!(
    (
      streamed.run_tables(),
      streamed.rows(),
      streamed.fences(),
      streamed_store.used(),
      streamed_store.charged(),
      streamed_store.holders(pack),
    ),
    (
      reference.run_tables(),
      reference.rows(),
      reference.fences(),
      reference_store.used(),
      reference_store.charged(),
      reference_store.holders(pack),
    )
  );
  assert_eq!(streamed_store.census(), reference_store.census());
  let streamed_iter: Vec<_> = streamed
    .iter(streamed_store)
    .map(|r| (r.key().to_vec(), r.body().to_vec()))
    .collect();
  let reference_iter: Vec<_> = reference
    .iter(reference_store)
    .map(|r| (r.key().to_vec(), r.body().to_vec()))
    .collect();
  assert_eq!(streamed_iter, reference_iter);
}

/// Releases both stores' indexes and pack content and verifies both stores are completely empty.
fn release_and_assert_empty(
  streamed: Index,
  streamed_store: &mut ContentStore,
  reference: Index,
  reference_store: &mut ContentStore,
  pack: &ContentId,
) {
  streamed.release(streamed_store).unwrap();
  reference.release(reference_store).unwrap();
  streamed_store.release(pack).unwrap();
  reference_store.release(pack).unwrap();
  assert_eq!(
    (
      streamed_store.is_empty(),
      streamed_store.used(),
      streamed_store.charged(),
      reference_store.is_empty(),
      reference_store.used(),
      reference_store.charged(),
    ),
    (true, 0, 0, true, 0, 0)
  );
}

/// Shifts object-key byte 1 to `tag` so incremental pushes have disjoint object keys from seeds.
fn tagged_rows(pack: ContentId, base_pos: u64, count: u64, tag: u8) -> Vec<SampleRow> {
  build_git_shaped_rows(pack, base_pos, count)
    .into_iter()
    .map(|mut row| {
      if row.key.first() == Some(&b'o') {
        row.key[1] = tag;
      }
      row
    })
    .collect()
}

/// A-722, §4.17.1. Do: stream 60 git-shaped object + position rows (120 rows spanning 20+ tables)
/// via `SortedRunBuilder` and via the reference `insert` + `seal_all` path. Expect: 100%
/// byte-for-byte identical `Run`s (table `ContentId`s, fences, prefixes, filters, charges),
/// identical store census and content holds, `streamed_rows == 120`, and `lookups == 0`.
#[test]
fn sorted_run_builder_matches_insert_and_seal_all_byte_for_byte_across_many_tables() {
  let (mut ref_store, mut stream_store) = (test_store(), test_store());
  let pack = ref_store.put(b"pack-bytes").unwrap();
  assert_eq!(stream_store.put(b"pack-bytes").unwrap(), pack);
  let rows = build_git_shaped_rows(pack, 0, 60);

  let (mut reference, mut streamed) = (Index::new(), Index::new());
  apply_reference(&mut reference, &mut ref_store, &rows);
  let written = apply_streamed(&mut streamed, &mut stream_store, &rows);

  assert!(streamed.fences() >= 20, "must span 20+ tables");
  assert_eq!(
    (
      written,
      streamed.counters().streamed_rows,
      streamed.counters().lookups,
      streamed.counters().seals,
    ),
    (120, 120, 0, reference.counters().seals)
  );
  assert_indexes_identical(&streamed, &stream_store, &reference, &ref_store, &pack);
  release_and_assert_empty(
    streamed,
    &mut stream_store,
    reference,
    &mut ref_store,
    &pack,
  );
}

/// A-722, §4.17.1. Do: stream empty and single-table runs (including an empty `b""` key followed
/// by `b"\x00"`). Expect: byte-for-byte identical runs and zero empty runs on 0 rows.
#[test]
fn sorted_run_builder_matches_reference_on_empty_single_table_and_empty_key() {
  let (mut ref_store, mut stream_store) = (test_store(), test_store());
  let pack = ref_store.put(b"single-pack").unwrap();
  assert_eq!(stream_store.put(b"single-pack").unwrap(), pack);

  let (mut reference, mut streamed) = (Index::new(), Index::new());
  assert_eq!(
    (
      apply_streamed(&mut streamed, &mut stream_store, &[]),
      streamed.fences(),
      streamed.counters().seals,
    ),
    (0, 0, 0)
  );

  let rows = vec![
    SampleRow {
      key: Vec::new(),
      contents: vec![pack],
      payload: b"zero".to_vec(),
    },
    SampleRow {
      key: vec![0],
      contents: Vec::new(),
      payload: b"one".to_vec(),
    },
  ];
  apply_reference(&mut reference, &mut ref_store, &rows);
  assert_eq!(
    (
      apply_streamed(&mut streamed, &mut stream_store, &rows),
      streamed.fences(),
    ),
    (2, 1)
  );
  assert_indexes_identical(&streamed, &stream_store, &reference, &ref_store, &pack);
  release_and_assert_empty(
    streamed,
    &mut stream_store,
    reference,
    &mut ref_store,
    &pack,
  );
}

/// A-722, §4.17.1. Do: seed a parent index with existing runs, fork it, stream an incremental
/// fresh run into the fork, and adopt it back into the parent; also stream into an index with an
/// unsealed tail. Expect: byte-for-byte identical parent indexes and zero leaks after release.
#[test]
fn sorted_run_builder_matches_reference_on_incremental_fork_and_unsealed_tail() {
  let (mut ref_store, mut stream_store) = (test_store(), test_store());
  let pack1 = ref_store.put(b"pack-1").unwrap();
  assert_eq!(stream_store.put(b"pack-1").unwrap(), pack1);
  let pack2 = ref_store.put(b"pack-2").unwrap();
  assert_eq!(stream_store.put(b"pack-2").unwrap(), pack2);

  let seed = build_git_shaped_rows(pack1, 0, 12);
  let inc = tagged_rows(pack2, 12, 20, 1);
  let (mut ref_parent, mut stream_parent) = (Index::new(), Index::new());
  apply_reference(&mut ref_parent, &mut ref_store, &seed);
  apply_reference(&mut stream_parent, &mut stream_store, &seed);

  let mut ref_fork = ref_parent.fork(&mut ref_store).unwrap();
  let mut stream_fork = stream_parent.fork(&mut stream_store).unwrap();
  apply_reference(&mut ref_fork, &mut ref_store, &inc);
  apply_streamed(&mut stream_fork, &mut stream_store, &inc);
  assert_eq!(stream_fork.counters().lookups, 0);

  ref_parent.adopt(&mut ref_store, ref_fork).unwrap();
  stream_parent.adopt(&mut stream_store, stream_fork).unwrap();
  assert_indexes_identical(
    &stream_parent,
    &stream_store,
    &ref_parent,
    &ref_store,
    &pack2,
  );

  // Unsealed tail on target index is sealed cleanly before admitting the streamed run.
  let tail_row = NewRow {
    key: b"z0",
    contents: &[],
    payload: b"tail",
  };
  stream_parent.insert(&mut stream_store, tail_row).unwrap();
  ref_parent.insert(&mut ref_store, tail_row).unwrap();
  ref_parent.seal_all(&mut ref_store).unwrap();
  let extra = vec![SampleRow {
    key: b"z1".to_vec(),
    contents: vec![pack2],
    payload: b"stream".to_vec(),
  }];
  apply_reference(&mut ref_parent, &mut ref_store, &extra);
  apply_streamed(&mut stream_parent, &mut stream_store, &extra);
  assert_indexes_identical(
    &stream_parent,
    &stream_store,
    &ref_parent,
    &ref_store,
    &pack2,
  );

  ref_store.release(&pack1).unwrap();
  stream_store.release(&pack1).unwrap();
  release_and_assert_empty(
    stream_parent,
    &mut stream_store,
    ref_parent,
    &mut ref_store,
    &pack2,
  );
}

/// A-722, §4.17.1. Do: stream identical rows into two independent indexes sharing one
/// `ContentStore`. Expect: every table of the second run deduplicates (`tables_deduplicated ==
/// fences`), row content holds are given back so holders do not double-count, and releasing both
/// indexes empties the store.
#[test]
fn sorted_run_builder_deduplicates_tables_and_releases_duplicate_row_holds() {
  let mut store = test_store();
  let pack = store.put(b"shared-pack").unwrap();
  let rows = build_git_shaped_rows(pack, 0, 20);
  let (mut first, mut second) = (Index::new(), Index::new());

  apply_streamed(&mut first, &mut store, &rows);
  let holders_after_first = store.holders(&pack);
  apply_streamed(&mut second, &mut store, &rows);

  assert_eq!(
    (second.counters().tables_deduplicated, store.holders(&pack)),
    (second.fences(), holders_after_first)
  );
  first.release(&mut store).unwrap();
  assert_eq!(store.holders(&pack), holders_after_first);
  second.release(&mut store).unwrap();
  store.release(&pack).unwrap();
  assert_eq!(
    (store.is_empty(), store.used(), store.charged()),
    (true, 0, 0)
  );
}

/// Exercises hostile validation refusals inside one active table and across a flush boundary.
fn assert_hostile_push_refusals(
  builder: &mut SortedRunBuilder,
  store: &mut ContentStore,
  pack: ContentId,
) {
  let absent = ContentId::of(b"never-stored");
  let cases: [(NewRow<'_>, IndexRefused); 6] = [
    (
      NewRow {
        key: b"b",
        contents: &[],
        payload: b"",
      },
      IndexRefused::Unsorted,
    ),
    (
      NewRow {
        key: b"a",
        contents: &[],
        payload: b"",
      },
      IndexRefused::Unsorted,
    ),
    (
      NewRow {
        key: b"c",
        contents: &[],
        payload: &[0u8; WINDOW],
      },
      IndexRefused::RowPastWindow,
    ),
    (
      NewRow {
        key: b"c",
        contents: &[pack; 256],
        payload: b"",
      },
      IndexRefused::Table(TableRefused::TooManyContents),
    ),
    (
      NewRow {
        key: b"c",
        contents: &[absent],
        payload: b"x",
      },
      IndexRefused::Content(ContentRefused::NotHeld),
    ),
    // Large enough to trigger a flush if accepted; must refuse NotHeld before flushing.
    (
      NewRow {
        key: b"c",
        contents: &[absent],
        payload: &[2u8; 150],
      },
      IndexRefused::Content(ContentRefused::NotHeld),
    ),
  ];
  for (row, expected) in cases {
    assert_eq!(builder.push(store, row), Err(expected));
  }
}

/// A-722, §4.9. Do: feed hostile inputs to `SortedRunBuilder::push`: unsorted/duplicate keys
/// within a table and across a table flush boundary (including empty `b""` key), `RowPastWindow`,
/// `TooManyContents`, and `NotHeld` both mid-table and on a flush boundary. Expect: each refused
/// by kind without corrupting state, and `abort` restores exact store holds and charges.
#[test]
fn sorted_run_builder_rejects_hostile_inputs_and_aborts_cleanly() {
  let mut store = test_store();
  let pack = store.put(b"hostile-pack").unwrap();
  let initial_used = store.used();

  let mut empty_key_builder = SortedRunBuilder::new(2);
  empty_key_builder
    .push(
      &mut store,
      NewRow {
        key: b"",
        contents: &[pack],
        payload: &[9u8; 150],
      },
    )
    .unwrap();
  assert_eq!(
    empty_key_builder.push(
      &mut store,
      NewRow {
        key: b"",
        contents: &[],
        payload: b""
      }
    ),
    Err(IndexRefused::Unsorted)
  );
  empty_key_builder.abort(&mut store).unwrap();

  let mut builder = SortedRunBuilder::new(20);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"b",
        contents: &[pack],
        payload: &[1u8; 90],
      },
    )
    .unwrap();
  assert_hostile_push_refusals(&mut builder, &mut store, pack);
  // Trigger a flush with a valid row, then verify cross-table Unsorted refusal.
  builder
    .push(
      &mut store,
      NewRow {
        key: b"d",
        contents: &[pack],
        payload: &[3u8; 150],
      },
    )
    .unwrap();
  assert_eq!(
    (
      builder.push(
        &mut store,
        NewRow {
          key: b"b",
          contents: &[],
          payload: b""
        }
      ),
      builder.push(
        &mut store,
        NewRow {
          key: b"d",
          contents: &[],
          payload: b""
        }
      ),
    ),
    (Err(IndexRefused::Unsorted), Err(IndexRefused::Unsorted))
  );

  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (initial_used, 0, 1)
  );
  store.release(&pack).unwrap();
  assert!(store.is_empty());
}

/// A-722, §4.2. Do: trigger `OverBudget` during (1) a row charge and (2) a mid-stream full-table
/// flush, then call `abort`. Expect: `OverBudget` refusal each time and zero leaked holds/charges.
#[test]
fn sorted_run_builder_refuses_over_budget_on_row_and_mid_stream_flush_with_zero_leak() {
  let mut store = test_store();
  let pack = store.put(b"budget-pack").unwrap();
  let base_used = store.used();
  let rows = build_git_shaped_rows(pack, 0, 10);

  // 1. Refuse on initial row charge.
  let mut builder = SortedRunBuilder::new(20);
  store.set_budget(base_used);
  let row0 = &rows[0];
  assert!(matches!(
    builder.push(
      &mut store,
      NewRow {
        key: &row0.key,
        contents: &row0.contents,
        payload: &row0.payload,
      }
    ),
    Err(IndexRefused::Content(ContentRefused::OverBudget { .. }))
  ));
  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (base_used, 0, 1)
  );

  // 2. Buffer rows into table 0 (two 74-byte rows fit 256-byte window), tighten budget so
  //    pushing row 3 (which triggers table 0 flush + filter charge) refuses OverBudget.
  store.set_budget(BUDGET);
  let mut builder = SortedRunBuilder::new(u64::try_from(rows.len()).unwrap());
  push_all(&mut builder, &mut store, &rows[..2]);
  store.set_budget(store.used());
  let row2 = &rows[2];
  assert!(matches!(
    builder.push(
      &mut store,
      NewRow {
        key: &row2.key,
        contents: &row2.contents,
        payload: &row2.payload,
      }
    ),
    Err(IndexRefused::Content(ContentRefused::OverBudget { .. }))
  ));
  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (base_used, 0, 1)
  );
  store.release(&pack).unwrap();
  assert!(store.is_empty());
}

/// A-722, §4.2. Do: stream multi-table rows, tighten budget so `finish_into` refuses `OverBudget`
/// on the final table flush, verify `index` is unchanged, then verify both `abort` (zero leak)
/// and retry after raising budget (byte-for-byte identical to reference oracle).
#[test]
fn sorted_run_builder_refuses_over_budget_on_finish_and_supports_abort_or_retry() {
  let mut store = test_store();
  let pack = store.put(b"finish-budget-pack").unwrap();
  let base_used = store.used();
  let rows = build_git_shaped_rows(pack, 0, 10);

  // Case A: finish_into refuses -> abort leaves zero leak.
  let mut builder = SortedRunBuilder::new(u64::try_from(rows.len()).unwrap());
  push_all(&mut builder, &mut store, &rows[..8]);
  store.set_budget(store.used());
  let mut index = Index::new();
  assert!(matches!(
    builder.finish_into(&mut index, &mut store),
    Err(IndexRefused::Content(ContentRefused::OverBudget { .. }))
  ));
  assert_eq!(index.rows(), 0);
  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (base_used, 0, 1)
  );

  // Case B: finish_into refuses -> raise budget and retry -> matches reference bit-for-bit.
  store.set_budget(BUDGET);
  let mut builder = SortedRunBuilder::new(u64::try_from(rows.len()).unwrap());
  push_all(&mut builder, &mut store, &rows);
  store.set_budget(store.used());
  assert!(matches!(
    builder.finish_into(&mut index, &mut store),
    Err(IndexRefused::Content(ContentRefused::OverBudget { .. }))
  ));
  store.set_budget(BUDGET);
  builder.finish_into(&mut index, &mut store).unwrap();

  let mut ref_store = test_store();
  let ref_pack = ref_store.put(b"finish-budget-pack").unwrap();
  let mut reference = Index::new();
  apply_reference(&mut reference, &mut ref_store, &rows);
  assert_indexes_identical(&index, &store, &reference, &ref_store, &pack);
  release_and_assert_empty(index, &mut store, reference, &mut ref_store, &ref_pack);
}
