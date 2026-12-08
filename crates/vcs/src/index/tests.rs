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

/// Measures the exact net `ContentStore` byte increase of sealing a single-row `Index` tail.
fn measure_tail_seal_delta(key: &[u8], payload: &[u8]) -> u64 {
  let mut probe_store = test_store();
  let mut probe_index = Index::new();
  probe_index
    .insert(
      &mut probe_store,
      NewRow {
        key,
        contents: &[],
        payload,
      },
    )
    .unwrap();
  let before = probe_store.used();
  probe_index.seal_all(&mut probe_store).unwrap();
  let delta = probe_store.used().saturating_sub(before);
  probe_index.release(&mut probe_store).unwrap();
  assert!(probe_store.is_empty());
  delta
}

/// Measures the exact net `ContentStore` byte increase of flushing a single-row `SortedRunBuilder`
/// table (table frame + fence + filter).
fn measure_builder_flush_delta(key: &[u8], payload: &[u8]) -> u64 {
  let mut probe_store = test_store();
  let mut probe_index = Index::new();
  let mut probe_builder = SortedRunBuilder::new(1);
  probe_builder
    .push(
      &mut probe_store,
      NewRow {
        key,
        contents: &[],
        payload,
      },
    )
    .unwrap();
  let before = probe_store.used();
  probe_builder
    .finish_into(&mut probe_index, &mut probe_store)
    .unwrap();
  let delta = probe_store.used().saturating_sub(before);
  probe_index.release(&mut probe_store).unwrap();
  assert!(probe_store.is_empty());
  delta
}

/// Asserts that `SortedRunBuilder::new(expected_rows)` refuses `OverBudget` on `finish_into`
/// without allocating or leaking holds/charges on `abort`.
fn assert_hostile_expected_rows_refused(expected_rows: u64, tighten_to: Option<u64>) {
  let mut store = test_store();
  let pack = store.put(b"hostile-hint-pack").unwrap();
  let base_used = store.used();
  let mut builder = SortedRunBuilder::new(expected_rows);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"k0",
        contents: &[pack],
        payload: b"payload",
      },
    )
    .unwrap();
  if let Some(budget) = tighten_to {
    store.set_budget(budget);
  }
  let mut index = Index::new();
  let err = builder.finish_into(&mut index, &mut store).unwrap_err();
  assert!(
    matches!(
      err,
      IndexRefused::Content(ContentRefused::OverBudget { need, room }) if need > room
    ),
    "expected OverBudget for expected_rows={expected_rows}, got {err:?}"
  );
  assert_eq!((index.rows(), index.run_tables().len()), (0, 0));
  store.set_budget(BUDGET);
  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (base_used, 0, 1)
  );
  store.release(&pack).unwrap();
  assert!(store.is_empty());
}

/// A-722, §4.2, §4.9. Do: pass hostile `expected_rows` (`u64::MAX`, `store.budget()`) to
/// `SortedRunBuilder::new` on a 1 MiB store, exercising both `finish_into`, mid-stream flush
/// during `push`, and a budget lowered below current usage (`used > budget`). Expect: immediate
/// typed `OverBudget` refusal without allocating the filter or panicking, and zero leaks on `abort`.
#[test]
fn sorted_run_builder_refuses_hostile_expected_rows_over_budget_without_allocating() {
  assert_hostile_expected_rows_refused(u64::MAX, None);
  assert_hostile_expected_rows_refused(BUDGET, None);
  assert_hostile_expected_rows_refused(1, Some(0));

  // Mid-stream table flush triggered by row 2 must also refuse u64::MAX before allocating.
  let mut store = test_store();
  let pack = store.put(b"mid-hostile-pack").unwrap();
  let base_used = store.used();
  let mut builder = SortedRunBuilder::new(u64::MAX);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"a",
        contents: &[pack],
        payload: &[1u8; 150],
      },
    )
    .unwrap();
  let err = builder
    .push(
      &mut store,
      NewRow {
        key: b"b",
        contents: &[pack],
        payload: &[2u8; 150],
      },
    )
    .unwrap_err();
  assert!(matches!(
    err,
    IndexRefused::Content(ContentRefused::OverBudget { need, room }) if need > room
  ));
  builder.abort(&mut store).unwrap();
  assert_eq!(
    (store.used(), store.charged(), store.holders(&pack)),
    (base_used, 0, 1)
  );
  store.release(&pack).unwrap();
  assert!(store.is_empty());
}

/// Sets up an `Index` with one unsealed tail row (`b"a"`) and a `SortedRunBuilder` with one
/// long-key buffered row whose flush needs strictly more bytes than sealing `index.tail`.
fn setup_unsealed_tail_and_builder() -> (ContentStore, Index, SortedRunBuilder) {
  let mut store = test_store();
  let mut index = Index::new();
  index
    .insert(
      &mut store,
      NewRow {
        key: b"a",
        contents: &[],
        payload: b"tail-row",
      },
    )
    .unwrap();
  let mut builder = SortedRunBuilder::new(1);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"zzzzzzzzzzzzzzzzzzzz",
        contents: &[],
        payload: b"stream-row-payload",
      },
    )
    .unwrap();
  (store, index, builder)
}

/// Builds the reference `Index` matching `setup_unsealed_tail_and_builder` after both tail and
/// builder rows are sealed.
fn reference_unsealed_tail_and_builder() -> (ContentStore, Index) {
  let mut ref_store = test_store();
  let mut ref_index = Index::new();
  ref_index
    .insert(
      &mut ref_store,
      NewRow {
        key: b"a",
        contents: &[],
        payload: b"tail-row",
      },
    )
    .unwrap();
  ref_index.seal_all(&mut ref_store).unwrap();
  ref_index
    .insert(
      &mut ref_store,
      NewRow {
        key: b"zzzzzzzzzzzzzzzzzzzz",
        contents: &[],
        payload: b"stream-row-payload",
      },
    )
    .unwrap();
  ref_index.seal_all(&mut ref_store).unwrap();
  (ref_store, ref_index)
}

/// Asserts `index` still holds its single unsealed tail row with zero runs or seals.
fn assert_unsealed_tail_intact(index: &Index) {
  assert_eq!(
    (
      index.tail_len(),
      index.run_tables().len(),
      index.counters().seals
    ),
    (1, 0, 0)
  );
}

/// Asserts observable equality between `index` and `ref_index` across tables, counts, store
/// accounting, and lookups of both keys.
fn assert_tail_and_builder_observable_eq(
  index: &Index,
  store: &ContentStore,
  ref_index: &Index,
  ref_store: &ContentStore,
) {
  assert_eq!(
    (
      index.run_tables(),
      index.rows(),
      index.fences(),
      store.used(),
      store.charged(),
      store.census(),
    ),
    (
      ref_index.run_tables(),
      ref_index.rows(),
      ref_index.fences(),
      ref_store.used(),
      ref_store.charged(),
      ref_store.census(),
    )
  );
  assert!(index.get(store, b"a").is_some());
  assert!(index.get(store, b"zzzzzzzzzzzzzzzzzzzz").is_some());
}

/// Exercises `finish_into` failing on `builder`'s final table while room exists for `index.seal_all`,
/// then verifies either retry (matching oracle bit-for-bit) or `abort` (zero leaks).
fn assert_finish_into_refuses_final_table_before_tail_seal(tail_delta: u64, retry: bool) {
  let (mut store, mut index, mut builder) = setup_unsealed_tail_and_builder();
  store.set_budget(store.used() + tail_delta);
  let err = builder.finish_into(&mut index, &mut store).unwrap_err();
  assert!(matches!(
    err,
    IndexRefused::Content(ContentRefused::OverBudget { .. })
  ));
  assert_unsealed_tail_intact(&index);
  store.set_budget(BUDGET);
  if retry {
    assert_eq!(builder.finish_into(&mut index, &mut store).unwrap(), 1);
    let (mut ref_store, ref_index) = reference_unsealed_tail_and_builder();
    assert_eq!(index.runs, ref_index.runs);
    assert_tail_and_builder_observable_eq(&index, &store, &ref_index, &ref_store);
    ref_index.release(&mut ref_store).unwrap();
    assert!(ref_store.is_empty());
  } else {
    builder.abort(&mut store).unwrap();
    assert_unsealed_tail_intact(&index);
    assert!(index.get(&store, b"a").is_some());
  }
  index.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Exercises `finish_into` flushing `builder`'s final table then refusing `index.seal_all`,
/// verifying both retry and `abort` leave zero leaks and `index` untouched on refusal.
fn assert_finish_into_refuses_tail_seal_after_builder_flush(builder_delta: u64, retry: bool) {
  let (mut store, mut index, mut builder) = setup_unsealed_tail_and_builder();
  let used_before = store.used();
  store.set_budget(used_before + builder_delta);
  let err = builder.finish_into(&mut index, &mut store).unwrap_err();
  assert!(matches!(
    err,
    IndexRefused::Content(ContentRefused::OverBudget { .. })
  ));
  assert!(
    store.used() > used_before,
    "non-vacuity: builder flushed before index.seal_all refused"
  );
  assert_unsealed_tail_intact(&index);
  store.set_budget(BUDGET);
  if retry {
    assert_eq!(builder.finish_into(&mut index, &mut store).unwrap(), 1);
    let (mut ref_store, ref_index) = reference_unsealed_tail_and_builder();
    assert_tail_and_builder_observable_eq(&index, &store, &ref_index, &ref_store);
    ref_index.release(&mut ref_store).unwrap();
    assert!(ref_store.is_empty());
  } else {
    builder.abort(&mut store).unwrap();
    assert_unsealed_tail_intact(&index);
  }
  index.release(&mut store).unwrap();
  assert!(store.is_empty());
}

/// A-722, §4.2. Do: call `finish_into` on an `Index` with an unsealed tail under two tight budgets:
/// (1) enough room to seal `index.tail` but not `builder`'s final table; (2) enough room for
/// `builder`'s final table but not `index.seal_all`. Exercise both retry and `abort` after refusal.
/// Expect: `index` is completely unchanged on refusal (`tail_len`, `run_tables`, `seals`), retry
/// matches the reference oracle, and `abort` + `index.release` empties `store`.
#[test]
fn sorted_run_builder_finish_into_leaves_index_unchanged_on_final_table_refusal() {
  let tail_delta = measure_tail_seal_delta(b"a", b"tail-row");
  let builder_delta = measure_builder_flush_delta(b"zzzzzzzzzzzzzzzzzzzz", b"stream-row-payload");
  assert!(
    builder_delta > tail_delta,
    "non-vacuity: builder flush must cost more than sealing index.tail"
  );
  assert_finish_into_refuses_final_table_before_tail_seal(tail_delta, true);
  assert_finish_into_refuses_final_table_before_tail_seal(tail_delta, false);
  assert_finish_into_refuses_tail_seal_after_builder_flush(builder_delta, true);
  assert_finish_into_refuses_tail_seal_after_builder_flush(builder_delta, false);
}

/// A-722, §4.17.1. Do: stream rows hitting exact `== store.window()` table boundaries (both
/// multi-row and single-row) with duplicate `ContentId`s inside one row (`[c1, c1]`,
/// `[c2, c2, c1]`), comparing against `Index::insert` + `seal_all` and streaming a second
/// identical run to exercise deduplication. Expect: bit-for-bit identical runs, holder counts,
/// and zero leaks.
#[test]
fn sorted_run_builder_matches_reference_at_exact_window_with_duplicate_contents_and_dedup() {
  let (mut ref_store, mut stream_store) = (test_store(), test_store());
  let c1 = ref_store.put(b"content-one").unwrap();
  let c2 = ref_store.put(b"content-two").unwrap();
  assert_eq!(stream_store.put(b"content-one").unwrap(), c1);
  assert_eq!(stream_store.put(b"content-two").unwrap(), c2);

  // Table frame = 24 B; row 0 + row 1 = 116 + 116 = 232 B -> exact 256 B table 0.
  // Row 3 alone = 232 B -> exact 256 B single-row table.
  let rows = vec![
    SampleRow {
      key: b"k000".to_vec(),
      contents: vec![c1, c1],
      payload: vec![0x11; 35],
    },
    SampleRow {
      key: b"k001".to_vec(),
      contents: vec![c1, c2],
      payload: vec![0x22; 35],
    },
    SampleRow {
      key: b"k002".to_vec(),
      contents: vec![c2, c2, c1],
      payload: vec![0x33; 10],
    },
    SampleRow {
      key: b"k003".to_vec(),
      contents: vec![c1],
      payload: vec![0x44; 183],
    },
    SampleRow {
      key: b"k004".to_vec(),
      contents: Vec::new(),
      payload: vec![0x55; 1],
    },
  ];
  let (mut reference, mut streamed) = (Index::new(), Index::new());
  apply_reference(&mut reference, &mut ref_store, &rows);
  apply_streamed(&mut streamed, &mut stream_store, &rows);
  assert_indexes_identical(&streamed, &stream_store, &reference, &ref_store, &c1);
  assert_eq!(stream_store.holders(&c2), ref_store.holders(&c2));

  // Deduplicate identical rows into a second index sharing stream_store without double-holding.
  let holders_before = (stream_store.holders(&c1), stream_store.holders(&c2));
  let mut dedup = Index::new();
  apply_streamed(&mut dedup, &mut stream_store, &rows);
  assert_eq!(
    (
      dedup.counters().tables_deduplicated,
      stream_store.holders(&c1),
      stream_store.holders(&c2),
    ),
    (dedup.fences(), holders_before.0, holders_before.1)
  );
  dedup.release(&mut stream_store).unwrap();
  stream_store.release(&c2).unwrap();
  ref_store.release(&c2).unwrap();
  release_and_assert_empty(streamed, &mut stream_store, reference, &mut ref_store, &c1);
}

/// Builds the two-row post-flush `OverBudget` fixture referencing `pack`.
fn two_table_rows(pack: ContentId) -> Vec<SampleRow> {
  vec![
    SampleRow {
      key: b"a".to_vec(),
      contents: vec![pack],
      payload: vec![1u8; 150],
    },
    SampleRow {
      key: b"b".to_vec(),
      contents: vec![pack],
      payload: vec![2u8; 150],
    },
  ]
}

/// Runs one post-flush `acquire_row` refusal scenario, then either retries or aborts.
fn assert_post_flush_acquire_refusal(flush_slack: u64, retry: bool) {
  let mut store = test_store();
  let pack = store.put(b"post-flush-pack").unwrap();
  let base_used = store.used();
  let rows = two_table_rows(pack);
  let mut builder = SortedRunBuilder::new(2);
  push_all(&mut builder, &mut store, &rows[..1]);
  let used_after_row0 = store.used();
  // Room suffices for table 0's flush+filter but not row 1's charge (196 B).
  store.set_budget(used_after_row0 + flush_slack);
  let err = builder
    .push(
      &mut store,
      NewRow {
        key: &rows[1].key,
        contents: &rows[1].contents,
        payload: &rows[1].payload,
      },
    )
    .unwrap_err();
  assert!(matches!(
    err,
    IndexRefused::Content(ContentRefused::OverBudget { .. })
  ));
  assert!(
    store.used() > used_after_row0,
    "non-vacuity: table 0 flushed before acquire_row refused row 1"
  );
  store.set_budget(BUDGET);
  if !retry {
    builder.abort(&mut store).unwrap();
    assert_eq!(
      (store.used(), store.charged(), store.holders(&pack)),
      (base_used, 0, 1)
    );
    store.release(&pack).unwrap();
    assert!(store.is_empty());
    return;
  }
  push_all(&mut builder, &mut store, &rows[1..]);
  let mut streamed = Index::new();
  builder.finish_into(&mut streamed, &mut store).unwrap();
  let mut ref_store = test_store();
  let ref_pack = ref_store.put(b"post-flush-pack").unwrap();
  let mut reference = Index::new();
  apply_reference(&mut reference, &mut ref_store, &two_table_rows(ref_pack));
  assert_eq!(
    (
      streamed.run_tables(),
      streamed.rows(),
      streamed.fences(),
      store.used(),
      store.charged(),
      store.holders(&pack),
      store.census(),
    ),
    (
      reference.run_tables(),
      reference.rows(),
      reference.fences(),
      ref_store.used(),
      ref_store.charged(),
      ref_store.holders(&ref_pack),
      ref_store.census(),
    )
  );
  for row in &rows {
    assert_eq!(
      streamed.get(&store, &row.key).map(|r| r.body().to_vec()),
      reference
        .get(&ref_store, &row.key)
        .map(|r| r.body().to_vec())
    );
  }
  release_and_assert_empty(streamed, &mut store, reference, &mut ref_store, &ref_pack);
}

/// A-722, §4.2. Do: push row 0 into `SortedRunBuilder`, then tighten budget so pushing row 1
/// flushes table 0 successfully (`flush_table` succeeds) and then refuses `OverBudget` during
/// `acquire_row` for row 1. Exercise both retry (after raising budget) and `abort`. Expect:
/// retry matches the reference oracle, and `abort` leaves zero leaked holds/charges.
#[test]
fn sorted_run_builder_recovers_or_aborts_when_acquire_row_fails_after_table_flush() {
  let flush_slack = measure_builder_flush_delta(b"a", &[1u8; 150]);
  assert_post_flush_acquire_refusal(flush_slack, true);
  assert_post_flush_acquire_refusal(flush_slack, false);
}

/// Asserts that `SortedRunBuilder::finish_into` under `set_budget_out_of_reach(budget)` returns
/// `ContentRefused::OutOfReach` (matching `Index::seal_all`) without allocating or leaking.
fn assert_out_of_reach_finish_into(expected_rows: u64, out_of_reach_budget: Option<u64>) {
  let mut store = test_store();
  let mut builder = SortedRunBuilder::new(expected_rows);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"k0",
        contents: &[],
        payload: b"payload",
      },
    )
    .unwrap();
  let budget = out_of_reach_budget.unwrap_or_else(|| store.used());
  store.set_budget_out_of_reach(budget);
  let mut index = Index::new();
  let err = builder.finish_into(&mut index, &mut store).unwrap_err();
  assert!(
    matches!(err, IndexRefused::Content(ContentRefused::OutOfReach { need }) if need > 0),
    "expected OutOfReach on finish_into (expected_rows={expected_rows}, budget={budget}), got {err:?}"
  );
  assert_eq!((index.rows(), index.run_tables().len()), (0, 0));
  store.set_budget(BUDGET);
  builder.abort(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Asserts that `SortedRunBuilder::push` triggering table-0 flush under
/// `set_budget_out_of_reach(budget)` returns `ContentRefused::OutOfReach` without leaking.
fn assert_out_of_reach_table0_push(expected_rows: u64, out_of_reach_budget: Option<u64>) {
  let mut store = test_store();
  let mut builder = SortedRunBuilder::new(expected_rows);
  builder
    .push(
      &mut store,
      NewRow {
        key: b"a",
        contents: &[],
        payload: &[1u8; 150],
      },
    )
    .unwrap();
  let budget = out_of_reach_budget.unwrap_or_else(|| store.used());
  store.set_budget_out_of_reach(budget);
  let err = builder
    .push(
      &mut store,
      NewRow {
        key: b"b",
        contents: &[],
        payload: &[2u8; 150],
      },
    )
    .unwrap_err();
  assert!(
    matches!(err, IndexRefused::Content(ContentRefused::OutOfReach { need }) if need > 0),
    "expected OutOfReach on push table-0 flush (expected_rows={expected_rows}, budget={budget}), got {err:?}"
  );
  assert_eq!(builder.flushed_tables(), 0);
  store.set_budget(BUDGET);
  builder.abort(&mut store).unwrap();
  assert!(store.is_empty());
}

/// A-722, §4.2. Do: mark `ContentStore` out-of-reach (`set_budget_out_of_reach(store.used())` and
/// `set_budget_out_of_reach(1 << 20)` with slack) and trigger table-0 flush via
/// `SortedRunBuilder::prepare_filter_chunk`, `push`, and `finish_into`, including hostile
/// `expected_rows = u64::MAX`. Expect: typed `ContentRefused::OutOfReach` matching
/// `Index::seal_all` before any `KeyFilter` allocation, and zero store leaks on `abort`.
#[test]
fn sorted_run_builder_refuses_out_of_reach_on_table0_flush_and_finish_without_allocating() {
  assert_out_of_reach_finish_into(1, None);
  assert_out_of_reach_finish_into(100_000, Some(BUDGET));
  assert_out_of_reach_finish_into(u64::MAX, Some(BUDGET));
  assert_out_of_reach_table0_push(1_000, None);
  assert_out_of_reach_table0_push(100_000, Some(BUDGET));
  assert_out_of_reach_table0_push(u64::MAX, Some(BUDGET));

  // prepare_filter_chunk must also refuse OutOfReach before reserving backing words.
  for (expected, budget) in [
    (100_000_u64, Some(BUDGET)),
    (u64::MAX, Some(BUDGET)),
    (1_000, None),
  ] {
    let mut store = test_store();
    let mut builder = SortedRunBuilder::new(expected);
    builder
      .push(
        &mut store,
        NewRow {
          key: b"k0",
          contents: &[],
          payload: b"p",
        },
      )
      .unwrap();
    let cap = budget.unwrap_or_else(|| store.used());
    store.set_budget_out_of_reach(cap);
    let err = builder
      .prepare_filter_chunk(&store, store.window())
      .unwrap_err();
    assert!(
      matches!(err, IndexRefused::Content(ContentRefused::OutOfReach { need }) if need > 0),
      "expected OutOfReach on prepare_filter_chunk (expected={expected}), got {err:?}"
    );
    store.set_budget(BUDGET);
    builder.abort(&mut store).unwrap();
    assert!(store.is_empty());
  }
}

/// Generates `count` strictly ascending rows referencing `pack`.
fn large_filter_rows(pack: ContentId, count: usize) -> Vec<SampleRow> {
  (0..count)
    .map(|idx| SampleRow {
      key: format!("key-{idx:06}").into_bytes(),
      contents: vec![pack],
      payload: vec![u8::try_from(idx % 251).unwrap(); 12],
    })
    .collect()
}

/// Exercises aborting a `SortedRunBuilder` mid-`prepare_filter_chunk` (after 1 chunk) and after
/// full pre-warming (before table 0 flushes), confirming exact store restoration.
fn assert_abort_during_and_after_filter_prep() {
  for finish_prep in [false, true] {
    let mut store = test_store();
    let pack = store.put(b"prep-abort-pack").unwrap();
    let base_used = store.used();
    let mut builder = SortedRunBuilder::new(1_000);
    builder
      .push(
        &mut store,
        NewRow {
          key: b"k0",
          contents: &[pack],
          payload: &[0xAA; 120],
        },
      )
      .unwrap();
    assert!(builder.needs_filter_prep(&store));
    let mut chunks = 0usize;
    while builder
      .prepare_filter_chunk(&store, store.window())
      .unwrap()
    {
      chunks += 1;
      if !finish_prep {
        break;
      }
    }
    assert!(
      chunks >= 1,
      "non-vacuity: 1000-row filter on 256 B window requires multiple chunks"
    );
    assert_eq!(builder.needs_filter_prep(&store), !finish_prep);
    builder.abort(&mut store).unwrap();
    assert_eq!(
      (store.used(), store.charged(), store.holders(&pack)),
      (base_used, 0, 1)
    );
    store.release(&pack).unwrap();
    assert!(store.is_empty());
  }
}

/// Asserts `needs_filter_prep` skips small filters and `will_flush_next` tracks window bounds.
fn assert_small_prep_and_will_flush_bounds() {
  let mut store = test_store();
  let mut builder = SortedRunBuilder::new(4);
  assert!(!builder.needs_filter_prep(&store));
  assert!(!builder.will_flush_next(WINDOW, 4, 0, 10));
  builder
    .push(
      &mut store,
      NewRow {
        key: b"k000",
        contents: &[],
        payload: &[1u8; 150],
      },
    )
    .unwrap();
  assert!(!builder.will_flush_next(WINDOW, 4, 0, 10));
  assert!(builder.will_flush_next(WINDOW, 4, 0, 150));
  assert!(
    !builder.will_flush_next(WINDOW, 4, 0, WINDOW),
    "a single row past window refuses RowPastWindow without flushing"
  );
  builder.abort(&mut store).unwrap();
  assert!(store.is_empty());
}

/// Asserts multi-chunk `prepare_filter_chunk` produces bit-for-bit oracle parity on 500 rows.
fn assert_multi_chunk_filter_prep_oracle() {
  let (mut ref_store, mut stream_store) = (test_store(), test_store());
  let ref_pack = ref_store.put(b"chunked-prep-pack").unwrap();
  let stream_pack = stream_store.put(b"chunked-prep-pack").unwrap();
  let rows = large_filter_rows(stream_pack, 500);
  let ref_rows = large_filter_rows(ref_pack, 500);
  let mut builder = SortedRunBuilder::new(u64::try_from(rows.len()).unwrap());
  assert!(builder.needs_filter_prep(&stream_store));
  let mut chunks = 0usize;
  loop {
    chunks += 1;
    if !builder
      .prepare_filter_chunk(&stream_store, stream_store.window())
      .unwrap()
    {
      break;
    }
  }
  assert!(
    chunks >= 2,
    "non-vacuity: 500-row filter must span >= 2 chunks on 256 B window"
  );
  assert!(!builder.needs_filter_prep(&stream_store));
  push_all(&mut builder, &mut stream_store, &rows);
  let mut streamed = Index::new();
  builder
    .finish_into(&mut streamed, &mut stream_store)
    .unwrap();
  let mut reference = Index::new();
  apply_reference(&mut reference, &mut ref_store, &ref_rows);
  assert_indexes_identical(
    &streamed,
    &stream_store,
    &reference,
    &ref_store,
    &stream_pack,
  );
  release_and_assert_empty(
    streamed,
    &mut stream_store,
    reference,
    &mut ref_store,
    &ref_pack,
  );
}

/// Asserts a budget shift across a `TIER_BASE` probe boundary after pre-warming recomputes the
/// exact flush-time budget's `KeyFilter`.
fn assert_budget_shift_invalidates_stale_filter_prep() {
  let large_budget: u64 = 1u64 << 36;
  let (mut ref_s, mut str_s) = (
    ContentStore::new(large_budget, WINDOW).unwrap(),
    ContentStore::new(BUDGET, WINDOW).unwrap(),
  );
  let rp = ref_s.put(b"shift-pack").unwrap();
  let sp = str_s.put(b"shift-pack").unwrap();
  let s_rows = large_filter_rows(sp, 300);
  let r_rows = large_filter_rows(rp, 300);
  let mut shifted = SortedRunBuilder::new(u64::try_from(s_rows.len()).unwrap());
  while shifted
    .prepare_filter_chunk(&str_s, str_s.window())
    .unwrap()
  {}
  str_s.set_budget(large_budget);
  assert!(
    shifted.needs_filter_prep(&str_s),
    "budget shift changing filter plan must invalidate stale pre-warmed filter"
  );
  push_all(&mut shifted, &mut str_s, &s_rows);
  let mut str_idx = Index::new();
  shifted.finish_into(&mut str_idx, &mut str_s).unwrap();
  let mut ref_idx = Index::new();
  apply_reference(&mut ref_idx, &mut ref_s, &r_rows);
  assert_indexes_identical(&str_idx, &str_s, &ref_idx, &ref_s, &sp);
  release_and_assert_empty(str_idx, &mut str_s, ref_idx, &mut ref_s, &rp);
}

/// A-722, §4.17.1. Do: exercise `will_flush_next`, `needs_filter_prep`, and cooperative chunked
/// `prepare_filter_chunk` on `SortedRunBuilder`: (1) small push (`filter_bytes <= window`) skips
/// prep; (2) large push (`500` rows on 256 B window -> multi-chunk filter) pre-warms across
/// multiple slices and matches `Index::insert` + `seal_all` bit-for-bit; (3) abort mid-prep and
/// post-prep leaves zero leaks; (4) raising `store.budget()` across a `TIER_BASE` probe boundary
/// between pre-warming and table-0 flush still produces the flush-time budget's exact `KeyFilter`.
/// Expect: exact oracle parity, non-vacuity chunk counts, and zero store leaks.
#[test]
fn sorted_run_builder_chunked_filter_prep_matches_oracle_and_handles_abort_and_budget_shift() {
  assert_small_prep_and_will_flush_bounds();
  assert_multi_chunk_filter_prep_oracle();
  assert_abort_during_and_after_filter_prep();
  assert_budget_shift_invalidates_stale_filter_prep();
}

/// W11-A (`tests-assert-behaviour`): Do: (1) stream 64 pack-placed rows sharing one `pack`
/// `ContentId` through `SortedRunBuilder` and assert `ContentStore::counters().batched_holds > 0`,
/// exact oracle holder counts, and clean deduplication/abort; (2) exercise `hold_all` rollback on
/// both `NotHeld` and `CountExhausted` after earlier batched runs; (3) push rows whose deferred
/// `count - 1` holds would overflow `u64::MAX` at flush and assert atomic `CountExhausted` refusal
/// with zero store mutation.
#[test]
fn w11a_sorted_run_builder_batches_holds_and_rolls_back_overflow_atomically() {
  let mut store = test_store();
  let pack = store.put(b"w11a-batched-pack").unwrap();
  let rows = large_filter_rows(pack, 64);
  let mut streamed = Index::new();
  let mut builder = SortedRunBuilder::new(u64::try_from(rows.len()).unwrap());
  push_all(&mut builder, &mut store, &rows);
  builder.finish_into(&mut streamed, &mut store).unwrap();
  assert!(
    store.counters().batched_holds >= 1 && store.holders(&pack) == 1 + 64,
    "SortedRunBuilder must settle repeated pack holds via hold_n"
  );

  // `hold_all` rollback on missing id and `CountExhausted` leaves all earlier holders unchanged.
  let missing = ContentId::of(b"w11a-missing-content");
  let c2 = store.put(b"w11a-overflow-target").unwrap();
  store.hold_n(&c2, u64::MAX - 2).unwrap();
  let before = store.holders(&pack);
  assert_eq!(
    (
      super::hold_all(&mut store, &[pack, pack, pack, missing]),
      super::hold_all(&mut store, &[pack, pack, c2, c2]),
      store.holders(&pack),
      store.holders(&c2),
    ),
    (
      Err(IndexRefused::Content(ContentRefused::NotHeld)),
      Err(IndexRefused::Content(ContentRefused::CountExhausted)),
      before,
      u64::MAX - 1,
    )
  );

  // Deferred `SortedRunBuilder` flush refusal when `count - 1` would overflow `c2`: refuses
  // `CountExhausted` before `put_tables`, leaving `index` empty and `abort` releasing the 1 pin.
  let mut overflow_builder = SortedRunBuilder::new(2);
  let c2_holders_before = store.holders(&c2);
  let used_before = store.used();
  for (key, payload) in [(b"k0".as_slice(), b"p0".as_slice()), (b"k1", b"p1")] {
    overflow_builder
      .push(
        &mut store,
        NewRow {
          key,
          contents: &[c2],
          payload,
        },
      )
      .unwrap();
  }
  let mut target = Index::new();
  let refused = overflow_builder.finish_into(&mut target, &mut store);
  overflow_builder.abort(&mut store).unwrap();
  let used_after_abort = store.used();
  streamed.release(&mut store).unwrap();
  assert_eq!(
    (
      refused,
      target.rows(),
      target.run_tables().len(),
      store.holders(&c2),
      used_after_abort,
      store.holders(&pack),
    ),
    (
      Err(IndexRefused::Content(ContentRefused::CountExhausted)),
      0,
      0,
      c2_holders_before,
      used_before,
      1,
    )
  );
}
