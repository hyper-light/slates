//! Behavior, oracle, hostile-input, non-vacuity, and cooperative-pacing tests for
//! [`super::SizedStager`] and [`super::keep`] (A-970, R5, R9).

use std::collections::BTreeMap;

use slates_vcs::{ContentRefused, ContentStore, IndexRefused};

use super::super::intake::{CHANGELOG_PATH, MANIFEST_PATH};
use super::{Kept, Landed, SizeStep, SizedStager, keep};
use crate::index::{HgIndex, KeptSized, Log, NewChangeset, NewRevision, Refused, ToSize};
use crate::{NULL_NODE, Node};

/// Deterministic synthetic 20-byte node derived from `(tag, seq)`.
fn synthetic_node(tag: u8, seq: u32) -> Node {
  let mut buf = [0u8; 5];
  buf[0] = tag;
  buf[1..5].copy_from_slice(&seq.to_be_bytes());
  *blake3::hash(&buf).as_bytes().first_chunk::<20>().unwrap()
}

/// Reference oracle matching the pre-`SortedRunBuilder` serial per-log `HgIndex::keep_sized` loop.
fn reference_keep(
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
) -> Result<Kept, Refused> {
  let mut logs: BTreeMap<&[u8], Vec<(u32, &Landed)>> = BTreeMap::new();
  for revision in landed {
    let log = super::log_of(&revision.path);
    let rev = index
      .rev(store, log, &revision.node)
      .ok_or(Refused::SizedOutOfOrder { rev: 0 })?;
    logs
      .entry(&revision.path)
      .or_default()
      .push((rev, revision));
  }
  let mut kept = Kept::default();
  for (path, mut revisions) in logs {
    revisions.sort_by_key(|(rev, _)| *rev);
    let Some((from, _)) = revisions.first() else {
      continue;
    };
    let from = *from;
    for (at, (rev, _)) in (from..).zip(&revisions) {
      if at != *rev {
        return Err(Refused::SizedOutOfOrder { rev: *rev });
      }
    }
    let log = super::log_of(path);
    let lengths: Vec<u32> = revisions.iter().map(|(_, rev)| rev.len).collect();
    let streamable = if log == Log::Changelog {
      let mut previous = from
        .checked_sub(1)
        .and_then(|rev| index.revision_text(store, Log::Changelog, rev))
        .map(|text| *blake3::hash(&text).as_bytes());
      revisions.iter().all(|(_, rev)| {
        let ok = rev.base.is_none_or(|base| Some(base) == previous);
        previous = Some(rev.identity);
        ok
      })
    } else {
      true
    };
    match index.keep_sized(
      store,
      log,
      ToSize {
        from,
        lengths: &lengths,
        streamable,
      },
    )? {
      KeptSized::Sized { new } => kept.sized = kept.sized.saturating_add(new),
      KeptSized::Unsized => kept.unsized_logs = kept.unsized_logs.saturating_add(1),
    }
  }
  Ok(kept)
}

/// Populates `index` + `store` with `changesets` changelog/manifest revisions and `file_logs`
/// file logs each carrying `revs_per_file` revisions, returning their `Landed` sizing records.
fn build_history(
  store: &mut ContentStore,
  changesets: u32,
  file_logs: u32,
  revs_per_file: u32,
) -> (HgIndex, Vec<Landed>) {
  let mut index = HgIndex::new();
  let mut landed = Vec::new();
  let mut prev_cs = NULL_NODE;
  let mut prev_cs_id: Option<[u8; 32]> = None;
  let mut cs_nodes = Vec::with_capacity(usize::try_from(changesets).unwrap());
  let mut mf_nodes = Vec::with_capacity(usize::try_from(changesets).unwrap());

  for rev in 0..changesets {
    let text = format!("cs-{rev}\n").into_bytes();
    let id = *blake3::hash(&text).as_bytes();
    let content = store.put_object(&text).unwrap();
    let node = synthetic_node(b'c', rev);
    let manifest = synthetic_node(b'm', rev);
    index
      .append_changesets(
        store,
        &[NewChangeset {
          node,
          p1: prev_cs,
          p2: NULL_NODE,
          flags: 0,
          len: u64::try_from(text.len()).unwrap(),
          text: content,
          manifest,
          closed: false,
          branch: b"default",
        }],
      )
      .unwrap();
    store.release(&content).unwrap();
    landed.push(Landed {
      path: CHANGELOG_PATH.to_vec(),
      node,
      len: 32 + (rev % 97),
      identity: id,
      base: prev_cs_id,
      place: None,
    });
    prev_cs = node;
    prev_cs_id = Some(id);
    cs_nodes.push(node);
    mf_nodes.push(manifest);
  }

  let mut prev_mf = NULL_NODE;
  for (idx, (&mf_node, &cs_node)) in mf_nodes.iter().zip(&cs_nodes).enumerate() {
    let rev = u32::try_from(idx).unwrap();
    let text = format!("file{rev}\0{}\n", "0".repeat(40)).into_bytes();
    let content = store.put_object(&text).unwrap();
    index
      .append_stored(
        store,
        Log::Manifest,
        &[(
          NewRevision {
            node: mf_node,
            p1: prev_mf,
            p2: NULL_NODE,
            link: cs_node,
            flags: 0,
            len: u64::try_from(text.len()).unwrap(),
            bytes: content,
            block: None,
          },
          (crate::index::NONE, 0, 0),
        )],
      )
      .unwrap();
    store.release(&content).unwrap();
    landed.push(Landed {
      path: MANIFEST_PATH.to_vec(),
      node: mf_node,
      len: 48 + (rev % 131),
      identity: *blake3::hash(&text).as_bytes(),
      base: None,
      place: None,
    });
    prev_mf = mf_node;
  }

  let link0 = cs_nodes[0];
  let blob_bytes = b"file payload".as_slice();
  let blob_content = store.put_object(blob_bytes).unwrap();
  for file_idx in 0..file_logs {
    let path = format!("dir/{file_idx:04}/entry.rs").into_bytes();
    let mut prev_file = NULL_NODE;
    for rev in 0..revs_per_file {
      let node = synthetic_node(b'f', file_idx * 10_000 + rev);
      index
        .append_stored(
          store,
          Log::File(&path),
          &[(
            NewRevision {
              node,
              p1: prev_file,
              p2: NULL_NODE,
              link: link0,
              flags: 0,
              len: u64::try_from(blob_bytes.len()).unwrap(),
              bytes: blob_content,
              block: None,
            },
            (crate::index::NONE, 0, 0),
          )],
        )
        .unwrap();
      landed.push(Landed {
        path: path.clone(),
        node,
        len: 16 + ((file_idx + rev) % 64),
        identity: *blake3::hash(blob_bytes).as_bytes(),
        base: None,
        place: None,
      });
      prev_file = node;
    }
  }
  store.release(&blob_content).unwrap();
  (index, landed)
}

/// Asserts that `actual` and `oracle` have 100% identical observable rows, spans, and rendered totals.
fn assert_indexes_equal(
  actual: &mut HgIndex,
  actual_store: &ContentStore,
  oracle: &mut HgIndex,
  oracle_store: &ContentStore,
) {
  assert_eq!(actual.rendered(), oracle.rendered());
  let actual_rows: Vec<(Vec<u8>, Vec<u8>)> = actual
    .rows()
    .iter(actual_store)
    .map(|row| (row.key().to_vec(), row.payload().to_vec()))
    .collect();
  let oracle_rows: Vec<(Vec<u8>, Vec<u8>)> = oracle
    .rows()
    .iter(oracle_store)
    .map(|row| (row.key().to_vec(), row.payload().to_vec()))
    .collect();
  assert_eq!(actual_rows, oracle_rows);
}

/// A-970, R5. Do: size a multi-log history spanning many windows through `sized::keep`
/// (`SortedRunBuilder`) and through the serial per-log `HgIndex::keep_sized` oracle. Expect:
/// byte-for-byte identical rows, spans, log numbers, and `rendered()` totals; non-vacuity
/// `streamed_rows` equals every fresh `S` + `X` row; and dramatic collapse of unmerged runs
/// (`<= 2` new runs vs `>= 10` unmerged runs from per-log `keep_sized`).
#[test]
fn sorted_run_sizing_matches_oracle_and_collapses_unmerged_runs() {
  let window = 8 * 1024;
  let budget = 64 * 1024 * 1024;
  let mut actual_store = ContentStore::new(budget, window).unwrap();
  let mut oracle_store = ContentStore::new(budget, window).unwrap();
  let (mut actual, landed) = build_history(&mut actual_store, 120, 90, 30);
  let (mut oracle, oracle_landed) = build_history(&mut oracle_store, 120, 90, 30);

  // Seal both baseline forks first so we measure ONLY the runs added by sizing.
  actual.rows().seal_all(&mut actual_store).unwrap();
  oracle.rows().seal_all(&mut oracle_store).unwrap();
  let runs_before = actual.rows().own_runs();
  assert_eq!(runs_before, oracle.rows().own_runs());

  let actual_kept = keep(&mut actual, &mut actual_store, &landed).unwrap();
  let oracle_kept = reference_keep(&mut oracle, &mut oracle_store, &oracle_landed).unwrap();

  assert_eq!(actual_kept, oracle_kept);
  let expected_revs = u64::try_from(landed.len()).unwrap();
  assert_eq!(actual_kept.sized, expected_revs);
  assert_eq!(actual_kept.unsized_logs, 0);

  let added_actual = actual.rows().own_runs().saturating_sub(runs_before);
  let added_oracle = oracle.rows().own_runs().saturating_sub(runs_before);
  assert!(
    added_oracle >= 10,
    "non-vacuity: reference per-log keep_sized must emit >= 10 unmerged runs, got {added_oracle}"
  );
  assert_eq!(
    added_actual, 1,
    "SortedRunBuilder must collapse all sized + number rows into strictly 1 run, got {added_actual}"
  );
  let expected_streamed = expected_revs + 92; // 1 changelog + 1 manifest + 90 files
  assert_eq!(
    actual.rows().counters().streamed_rows,
    expected_streamed,
    "non-vacuity: streamed_rows must count every S + X row"
  );

  assert_indexes_equal(&mut actual, &actual_store, &mut oracle, &oracle_store);
  actual.release(&mut actual_store).unwrap();
  oracle.release(&mut oracle_store).unwrap();
  assert_eq!(actual_store.used(), 0);
  assert_eq!(oracle_store.used(), 0);
}

/// Appends one file revision to `path` linked to `link` and returns its `Landed` entry.
fn append_one_file_rev(
  index: &mut HgIndex,
  store: &mut ContentStore,
  path: &[u8],
  (node, p1, link): (Node, Node, Node),
  len: u32,
) -> Landed {
  let content = store.put_object(b"inc").unwrap();
  index
    .append_stored(
      store,
      Log::File(path),
      &[(
        NewRevision {
          node,
          p1,
          p2: NULL_NODE,
          link,
          flags: 0,
          len: 3,
          bytes: content,
          block: None,
        },
        (crate::index::NONE, 0, 0),
      )],
    )
    .unwrap();
  store.release(&content).unwrap();
  Landed {
    path: path.to_vec(),
    node,
    len,
    identity: *blake3::hash(b"inc").as_bytes(),
    base: None,
    place: None,
  }
}

/// Appends one changeset (rev 3) onto `index` + `store` for the unstreamable delta oracle test.
fn append_cs3(index: &mut HgIndex, store: &mut ContentStore, node: Node, text: &[u8]) {
  let c = store.put_object(text).unwrap();
  index
    .append_changesets(
      store,
      &[NewChangeset {
        node,
        p1: synthetic_node(b'c', 2),
        p2: NULL_NODE,
        flags: 0,
        len: u64::try_from(text.len()).unwrap(),
        text: c,
        manifest: synthetic_node(b'm', 2),
        closed: false,
        branch: b"default",
      }],
    )
    .unwrap();
  store.release(&c).unwrap();
}

/// Builds the second incremental `Landed` batch against `index` + `store`, combining an existing
/// log append, a new log, an unsized log, an idempotent re-size, and an unstreamable changelog.
fn build_incremental_push2(
  index: &mut HgIndex,
  store: &mut ContentStore,
  u1_landed: Landed,
  f1_re: &[Landed],
) -> Vec<Landed> {
  let link0 = synthetic_node(b'c', 0);
  let cs3_node = synthetic_node(b'c', 3);
  let cs3_text = b"cs-3\n";
  append_cs3(index, store, cs3_node, cs3_text);
  let f0 = append_one_file_rev(
    index,
    store,
    b"dir/0000/entry.rs",
    (synthetic_node(b'f', 2), synthetic_node(b'f', 1), link0),
    77,
  );
  let zzz = append_one_file_rev(
    index,
    store,
    b"zzz.txt",
    (synthetic_node(b'z', 0), NULL_NODE, link0),
    88,
  );
  let cs3 = Landed {
    path: CHANGELOG_PATH.to_vec(),
    node: cs3_node,
    len: 44,
    identity: *blake3::hash(cs3_text).as_bytes(),
    base: Some([0xAB; 32]),
    place: None,
  };
  let mut batch = vec![zzz, u1_landed, f0, cs3];
  batch.extend_from_slice(f1_re);
  batch
}

/// A-970, R5. Do: run a second incremental sizing batch combining (1) new revisions on existing
/// sized logs, (2) a brand new file log, (3) an unsized log (`from == 1` with rev 0 unsized),
/// (4) idempotent re-sizing of already-sized revisions, and (5) a non-streamable changelog delta.
/// Expect: exact parity with reference `HgIndex::keep_sized` oracle across every case.
#[test]
fn sorted_run_sizing_incremental_unsized_idempotent_and_unstreamable_oracle() {
  let window = 16 * 1024;
  let budget = 32 * 1024 * 1024;
  let mut actual_store = ContentStore::new(budget, window).unwrap();
  let mut oracle_store = ContentStore::new(budget, window).unwrap();
  let (mut actual, landed1) = build_history(&mut actual_store, 3, 2, 2);
  let (mut oracle, oracle_landed1) = build_history(&mut oracle_store, 3, 2, 2);

  let link0 = synthetic_node(b'c', 0);
  let (u0, u1) = (synthetic_node(b'u', 0), synthetic_node(b'u', 1));
  let _ = append_one_file_rev(
    &mut actual,
    &mut actual_store,
    b"unsized.txt",
    (u0, NULL_NODE, link0),
    20,
  );
  let u1_actual = append_one_file_rev(
    &mut actual,
    &mut actual_store,
    b"unsized.txt",
    (u1, u0, link0),
    25,
  );
  let _ = append_one_file_rev(
    &mut oracle,
    &mut oracle_store,
    b"unsized.txt",
    (u0, NULL_NODE, link0),
    20,
  );
  let u1_oracle = append_one_file_rev(
    &mut oracle,
    &mut oracle_store,
    b"unsized.txt",
    (u1, u0, link0),
    25,
  );

  assert_eq!(
    keep(&mut actual, &mut actual_store, &landed1).unwrap(),
    reference_keep(&mut oracle, &mut oracle_store, &oracle_landed1).unwrap()
  );

  let f1_re: Vec<Landed> = landed1
    .iter()
    .filter(|l| l.path == b"dir/0001/entry.rs")
    .cloned()
    .collect();
  let push2_actual = build_incremental_push2(&mut actual, &mut actual_store, u1_actual, &f1_re);
  let push2_oracle = build_incremental_push2(&mut oracle, &mut oracle_store, u1_oracle, &f1_re);

  let kept_a = keep(&mut actual, &mut actual_store, &push2_actual).unwrap();
  let kept_o = reference_keep(&mut oracle, &mut oracle_store, &push2_oracle).unwrap();
  assert_eq!(kept_a, kept_o);
  assert_eq!(
    kept_a,
    Kept {
      sized: 3,
      unsized_logs: 1
    }
  );
  assert!(actual.rendered().is_none());
  assert_indexes_equal(&mut actual, &actual_store, &mut oracle, &oracle_store);

  let streamed_before = actual.rows().counters().streamed_rows;
  let kept_dup = keep(&mut actual, &mut actual_store, &f1_re).unwrap();
  assert_eq!(kept_dup, Kept::default());
  assert_eq!(actual.rows().counters().streamed_rows, streamed_before);

  actual.release(&mut actual_store).unwrap();
  oracle.release(&mut oracle_store).unwrap();
  assert_eq!(actual_store.used(), 0);
  assert_eq!(oracle_store.used(), 0);
}

/// Exercises mid-stream `SizedStager::abort` after flushing `target_tables` tables, verifying zero leaks.
fn assert_mid_stream_abort_zero_leaks(
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
  baseline_used: u64,
  target_tables: u64,
) {
  let mut stager = SizedStager::new();
  let mut zero_clock = || 0_u64;
  while stager.flushed_tables() < target_tables {
    let step = stager
      .step_turn(index, store, landed, 0, &mut zero_clock)
      .unwrap();
    assert_eq!(step, SizeStep::More);
  }
  assert!(store.used() > baseline_used);
  stager.abort(store).unwrap();
  assert_eq!(store.used(), baseline_used);
}

/// Exercises `OverBudget` refusal during `keep`, then full recovery and conflicting-span refusal.
fn assert_over_budget_and_conflict_refusals(
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
  baseline_used: u64,
  budget: u64,
) {
  store.set_budget(baseline_used + 2 * 4096);
  let res = keep(index, store, landed);
  assert!(matches!(
    res,
    Err(Refused::Index(IndexRefused::Content(
      ContentRefused::OverBudget { .. }
    )))
  ));
  assert_eq!(store.used(), baseline_used);
  assert!(index.rendered().is_none());

  store.set_budget(budget);
  keep(index, store, landed).unwrap();
  let after_ok_used = store.used();
  let mut conflict = landed[0].clone();
  conflict.len = conflict.len.saturating_add(1);
  assert!(matches!(
    keep(index, store, &[conflict]),
    Err(Refused::SizedOutOfOrder { rev: 0 })
  ));
  assert_eq!(store.used(), after_ok_used);
}

/// A-970, R5. Do: feed hostile inputs (unknown node, duplicate rev, conflicting existing span,
/// mid-stream `OverBudget` refusal) and mid-stream `SizedStager::abort` after flushing tables.
/// Expect: exact typed refusals, zero index mutation on refusal, and zero `ContentStore` leaks.
#[test]
fn sorted_run_sizing_hostile_refusals_and_abort_zero_leaks() {
  let window = 4 * 1024;
  let budget = 32 * 1024 * 1024;
  let mut store = ContentStore::new(budget, window).unwrap();
  let (mut index, landed) = build_history(&mut store, 40, 20, 20);
  index.rows().seal_all(&mut store).unwrap();
  let baseline_used = store.used();

  let mut bad_unknown = landed.clone();
  bad_unknown.push(Landed {
    path: b"dir/0000/entry.rs".to_vec(),
    node: synthetic_node(b'?', 999),
    len: 10,
    identity: [0; 32],
    base: None,
    place: None,
  });
  assert!(matches!(
    keep(&mut index, &mut store, &bad_unknown),
    Err(Refused::SizedOutOfOrder { rev: 0 })
  ));
  assert_eq!(store.used(), baseline_used);

  let mut bad_dup = landed.clone();
  bad_dup.push(landed[0].clone());
  assert!(matches!(
    keep(&mut index, &mut store, &bad_dup),
    Err(Refused::SizedOutOfOrder { .. })
  ));
  assert_eq!(store.used(), baseline_used);
  assert_eq!(index.rows().counters().streamed_rows, 0);

  assert_mid_stream_abort_zero_leaks(&mut index, &mut store, &landed, baseline_used, 2);
  assert_over_budget_and_conflict_refusals(&mut index, &mut store, &landed, baseline_used, budget);

  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}

/// Deterministic clock returning `0` for `zero_reads` samples, then `deadline`.
struct DeadlineClock {
  zero_reads: usize,
  deadline: u64,
}

impl DeadlineClock {
  fn sample(&mut self) -> u64 {
    if self.zero_reads > 0 {
      self.zero_reads -= 1;
      0
    } else {
      self.deadline
    }
  }
}

/// Deterministic clock advancing through scripted timestamps after `zero_reads` zeros.
struct ScriptClock<'a> {
  zero_reads: usize,
  after: &'a [u64],
  idx: usize,
}

impl ScriptClock<'_> {
  fn sample(&mut self) -> u64 {
    if self.zero_reads > 0 {
      self.zero_reads -= 1;
      return 0;
    }
    let at = self.idx.min(self.after.len().saturating_sub(1));
    self.idx = self.idx.saturating_add(1);
    self.after[at]
  }
}

/// Drives `stager` past `Grouping` and `Planning` into `Step::SizedRows` under zero-quantum stepping.
fn advance_to_sized_rows(
  stager: &mut SizedStager,
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
) {
  let mut clock0 = || 0_u64;
  while !matches!(stager.step, super::Step::SizedRows(_)) {
    let step = stager
      .step_turn(index, store, landed, 0, &mut clock0)
      .unwrap();
    assert_eq!(step, SizeStep::More);
  }
}

/// Exercises deterministic `transition_cap` and adaptive `flush_ns` pre-flush yields on a `256 KiB` window.
fn assert_256k_pre_flush_yields(
  stager: &mut SizedStager,
  index: &mut HgIndex,
  store: &mut ContentStore,
  quantum_500us: u64,
) {
  let mut pre0 = DeadlineClock {
    zero_reads: 13,
    deadline: 300_000,
  };
  let mut s = || pre0.sample();
  assert_eq!(
    stager
      .step_turn(index, store, &[], quantum_500us, &mut s)
      .unwrap(),
    SizeStep::More
  );
  assert_eq!(stager.flushed_tables(), 0);

  let mut flush0 = ScriptClock {
    zero_reads: 1,
    after: &[350_000, quantum_500us],
    idx: 0,
  };
  let mut s = || flush0.sample();
  assert_eq!(
    stager
      .step_turn(index, store, &[], quantum_500us, &mut s)
      .unwrap(),
    SizeStep::More
  );
  assert_eq!(stager.flushed_tables(), 1);

  let mut pre1 = DeadlineClock {
    zero_reads: 13,
    deadline: 200_000,
  };
  let mut s = || pre1.sample();
  assert_eq!(
    stager
      .step_turn(index, store, &[], quantum_500us, &mut s)
      .unwrap(),
    SizeStep::More
  );
  assert_eq!(stager.flushed_tables(), 1);

  let mut flush1 = DeadlineClock {
    zero_reads: 1,
    deadline: quantum_500us,
  };
  let mut s = || flush1.sample();
  assert_eq!(
    stager
      .step_turn(index, store, &[], quantum_500us, &mut s)
      .unwrap(),
    SizeStep::More
  );
  assert_eq!(stager.flushed_tables(), 2);
}

/// Exercises cooperative `KeyFilter` chunked pre-warming (`prepare_filter_chunk`) and mid-prep `abort`.
fn assert_chunked_filter_prep_and_abort(budget: u64) {
  let mut prep_store = ContentStore::new(budget, 2048).unwrap();
  let (mut prep_index, prep_landed) = build_history(&mut prep_store, 50, 40, 40);
  prep_index.rows().seal_all(&mut prep_store).unwrap();
  let prep_baseline = prep_store.used();
  let mut prep_stager = SizedStager::new();
  let mut prep_clock = || 0_u64;
  let mut saw_filter_prep = false;
  while prep_stager.flushed_tables() == 0 {
    if let super::Step::SizedRows(state) = &prep_stager.step
      && let super::SizedTarget::Sorted(builder) = &state.target
      && builder.needs_filter_prep(&prep_store)
    {
      saw_filter_prep = true;
      let _ = prep_stager
        .step_turn(
          &mut prep_index,
          &mut prep_store,
          &prep_landed,
          0,
          &mut prep_clock,
        )
        .unwrap();
      break;
    }
    let step = prep_stager
      .step_turn(
        &mut prep_index,
        &mut prep_store,
        &prep_landed,
        0,
        &mut prep_clock,
      )
      .unwrap();
    assert_eq!(step, SizeStep::More);
  }
  assert!(saw_filter_prep);
  prep_stager.abort(&mut prep_store).unwrap();
  assert_eq!(prep_store.used(), prep_baseline);
  prep_index.release(&mut prep_store).unwrap();
  assert_eq!(prep_store.used(), 0);
}

/// A-970, R9. Do: drive `SizedStager` on macOS arm64's `256 KiB` window across >= 2 full tables
/// with deterministic `500 µs` quantum clocks testing (1) `transition_cap` pre-flush yield before
/// table 0, (2) adaptive `flush_ns` pre-flush yield before table 1, (3) cooperative `KeyFilter`
/// chunked pre-warming (`prepare_filter_chunk`) and mid-prep `abort` with zero store leaks, and
/// (4) zero-quantum single-unit stepping matching the reference oracle byte-for-byte.
#[test]
fn sized_stager_256k_pre_flush_yields_and_chunked_filter_prep() {
  let window_256k = 256 * 1024;
  let quantum_500us = 500_000_u64;
  let budget = 256 * 1024 * 1024;
  let mut store = ContentStore::new(budget, window_256k).unwrap();
  let mut oracle_store = ContentStore::new(budget, window_256k).unwrap();
  let (mut index, landed) = build_history(&mut store, 200, 160, 100);
  let (mut oracle, oracle_landed) = build_history(&mut oracle_store, 200, 160, 100);
  index.rows().seal_all(&mut store).unwrap();
  oracle.rows().seal_all(&mut oracle_store).unwrap();

  let mut stager = SizedStager::new();
  assert!(!stager.is_past_grouping());
  advance_to_sized_rows(&mut stager, &mut index, &mut store, &landed);
  assert!(stager.is_past_grouping());
  assert_256k_pre_flush_yields(&mut stager, &mut index, &mut store, quantum_500us);

  let mut finish_clock = || 0_u64;
  let kept = loop {
    if let SizeStep::Done(kept) = stager
      .step_turn(&mut index, &mut store, &[], u64::MAX, &mut finish_clock)
      .unwrap()
    {
      break kept;
    }
  };
  let oracle_kept = reference_keep(&mut oracle, &mut oracle_store, &oracle_landed).unwrap();
  assert_eq!(kept, oracle_kept);
  assert_indexes_equal(&mut index, &store, &mut oracle, &oracle_store);
  assert_chunked_filter_prep_and_abort(budget);

  index.release(&mut store).unwrap();
  oracle.release(&mut oracle_store).unwrap();
  assert_eq!(store.used(), 0);
  assert_eq!(oracle_store.used(), 0);
}

/// Counts `b'S'` sized rows and `b'X'` log-number rows currently present in `index`.
fn count_sx_rows(index: &mut HgIndex, store: &ContentStore) -> (usize, usize) {
  let mut sized = 0_usize;
  let mut numbered = 0_usize;
  for row in index.rows().iter(store) {
    match row.key().first() {
      Some(&b'S') => sized = sized.saturating_add(1),
      Some(&b'X') => numbered = numbered.saturating_add(1),
      _ => {}
    }
  }
  (sized, numbered)
}

/// Drives `stager` with `quantum = 0` until `predicate(&stager, store)` holds, asserting every
/// intermediate step returns `Ok(SizeStep::More)`.
fn step_until(
  stager: &mut SizedStager,
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
  predicate: impl Fn(&SizedStager, &ContentStore) -> bool,
) {
  let mut clock = || 0_u64;
  for _ in 0..100_000 {
    if predicate(stager, store) {
      return;
    }
    let step = stager
      .step_turn(index, store, landed, 0, &mut clock)
      .unwrap();
    assert_eq!(step, SizeStep::More);
  }
  panic!("stager did not reach expected state");
}

/// Builds a long-path multi-table fixture (`files` files with `path_len`-byte paths) on `window`.
fn build_long_path_fixture(
  store: &mut ContentStore,
  files: u32,
  path_len: usize,
) -> (HgIndex, Vec<Landed>, u64) {
  let (mut index, mut landed) = build_history(store, 1, 0, 0);
  let cs0 = synthetic_node(b'c', 0);
  let mut path_bytes = u64::try_from(CHANGELOG_PATH.len() + MANIFEST_PATH.len()).unwrap();
  for file_idx in 0..files {
    let mut path = format!("f{file_idx:04}/").into_bytes();
    path.resize(path_len, b'a');
    path_bytes = path_bytes.saturating_add(u64::try_from(path.len()).unwrap());
    let entry = append_one_file_rev(
      &mut index,
      store,
      &path,
      (synthetic_node(b'p', file_idx), NULL_NODE, cs0),
      16,
    );
    landed.push(entry);
  }
  index.rows().seal_all(store).unwrap();
  (index, landed, path_bytes)
}

/// Asserts `res` is an `OverBudget` refusal leaving `store.used() == baseline` and zero `S`/`X` rows.
fn assert_over_budget_clean<T: core::fmt::Debug>(
  res: Result<T, Refused>,
  index: &mut HgIndex,
  store: &ContentStore,
  baseline: u64,
) {
  assert!(matches!(
    res,
    Err(Refused::Index(IndexRefused::Content(
      ContentRefused::OverBudget { .. }
    )))
  ));
  assert_eq!(store.used(), baseline);
  assert_eq!(count_sx_rows(index, store), (0, 0));
  assert!(index.rendered().is_none());
}

/// P1, R5. Do: run `sized::keep` on a single-window `Tail` batch under a tight budget that sits
/// between sealed table cost (`36 B/row`) and exact `Index::tail_cost` (`54 B/row`), then restore
/// budget, retry `keep`, and size a brand-new file log. Expect: atomic `OverBudget` refusal with
/// zero `ContentStore` leak, zero orphaned `b'S'`/`b'X'` rows, clean retry producing complete
/// `rendered()`, and zero corruption of subsequent new-file pushes.
#[test]
fn tail_overbudget_leaves_zero_leaks_zero_orphaned_rows_and_clean_retry() {
  let budget = 64 * 1024 * 1024;
  let mut store = ContentStore::new(budget, 256 * 1024).unwrap();
  let (mut index, landed) = build_history(&mut store, 1, 2, 50);
  index.rows().seal_all(&mut store).unwrap();
  let baseline = store.used();

  // 102 S rows + 4 X rows: sealed charge ~3,816 B < 4,500 B < exact tail_cost ~5,700 B.
  store.set_budget(baseline + 4_500);
  let refused = keep(&mut index, &mut store, &landed);
  assert_over_budget_clean(refused, &mut index, &store, baseline);

  store.set_budget(budget);
  let kept = keep(&mut index, &mut store, &landed).unwrap();
  assert_eq!(kept.sized, u64::try_from(landed.len()).unwrap());
  assert!(index.rendered().is_some());

  let extra = append_one_file_rev(
    &mut index,
    &mut store,
    b"000.txt",
    (synthetic_node(b'n', 0), NULL_NODE, synthetic_node(b'c', 0)),
    99,
  );
  assert_eq!(keep(&mut index, &mut store, &[extra]).unwrap().sized, 1);
  assert!(index.rendered().is_some());

  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}

/// Verifies dropping budget mid-`Tail` (`SizedRows`) and right before `Step::Sealing` both fail
/// atomically with zero store leaks and zero orphaned `b'S'`/`b'X'` rows.
fn assert_tail_inter_turn_budget_drops_atomic(
  index: &mut HgIndex,
  store: &mut ContentStore,
  landed: &[Landed],
  baseline: u64,
  full_budget: u64,
) {
  let mut stager = SizedStager::new();
  step_until(&mut stager, index, store, landed, |_, s| {
    s.used() > baseline
  });
  assert_eq!(count_sx_rows(index, store), (0, 0));
  store.set_budget(store.used());
  let mut clock = || 0_u64;
  let mid_err = stager.step_turn(index, store, &[], 0, &mut clock);
  assert_over_budget_clean(mid_err, index, store, baseline);

  store.set_budget(full_budget);
  let mut seal_stager = SizedStager::new();
  step_until(&mut seal_stager, index, store, landed, |st, _| {
    matches!(st.step, super::Step::Sealing(_))
  });
  assert_eq!(count_sx_rows(index, store), (0, 0));
  store.set_budget(baseline + 1);
  let seal_err = seal_stager.step_turn(index, store, &[], 0, &mut clock);
  assert_over_budget_clean(seal_err, index, store, baseline);
}

/// P1, R5. Do: drive a single-window `Tail` `SizedStager` across turns and test (1) mid-`Tail`
/// `abort()`, (2) inter-turn budget shrink during `SizedRows`, and (3) budget shrink right before
/// `Step::Sealing`, then restore budget and run `keep`. Expect: zero `index` mutation before
/// `Sealing`, exact `store.used() == baseline` rollback on every failure/abort, and clean retry.
#[test]
fn tail_mid_stream_abort_and_budget_shrink_are_atomic() {
  let budget = 64 * 1024 * 1024;
  let mut store = ContentStore::new(budget, 256 * 1024).unwrap();
  let (mut index, landed) = build_history(&mut store, 1, 2, 50);
  index.rows().seal_all(&mut store).unwrap();
  let baseline = store.used();

  let mut abort_stager = SizedStager::new();
  step_until(
    &mut abort_stager,
    &mut index,
    &mut store,
    &landed,
    |_, s| s.used() > baseline,
  );
  assert_eq!(count_sx_rows(&mut index, &store), (0, 0));
  abort_stager.abort(&mut store).unwrap();
  assert_eq!(store.used(), baseline);
  assert_eq!(count_sx_rows(&mut index, &store), (0, 0));

  assert_tail_inter_turn_budget_drops_atomic(&mut index, &mut store, &landed, baseline, budget);

  store.set_budget(budget);
  let kept = keep(&mut index, &mut store, &landed).unwrap();
  assert_eq!(kept.sized, u64::try_from(landed.len()).unwrap());
  assert!(index.rendered().is_some());
  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}

/// P2 + P3 #1, R5. Do: run `SizedStager` `Grouping` under zero budget room (`budget == baseline`)
/// on long-path multi-table histories (`4 KiB` and `256 KiB` windows), verify `room_needed()`
/// transitions from `0` to exact `HgIndex::sized_charge`, then lend exact `room_needed()` and
/// finish sizing. Expect: `Grouping` yields `More` before touching budget, `room_needed()` matches
/// `HgIndex::sized_charge` (even on interleaved paths), and `SortedRunBuilder` succeeds with zero
/// `OverBudget` shortfall on multi-table fence keys.
#[test]
fn sized_stager_room_needed_tracks_grouping_and_covers_long_path_multi_table_fences() {
  for (window, files, path_len) in [
    (4 * 1024, 4_u32, 2_000_usize),
    (256 * 1024, 30_u32, 10_000_usize),
  ] {
    let mut store = ContentStore::new(64 * 1024 * 1024, window).unwrap();
    let (mut index, landed, path_bytes) = build_long_path_fixture(&mut store, files, path_len);
    let baseline = store.used();

    // Zero budget room during Grouping: read-only phase must succeed and yield before Planning.
    store.set_budget(baseline);
    let mut stager = SizedStager::new();
    assert_eq!(stager.room_needed(), 0);
    let mut clock = || 0_u64;
    let grouped = stager
      .step_turn(&mut index, &mut store, &landed, u64::MAX, &mut clock)
      .unwrap();
    assert_eq!(grouped, SizeStep::More);
    assert!(stager.is_past_grouping());

    let expected_charge = HgIndex::sized_charge(
      u64::try_from(landed.len()).unwrap(),
      (u64::from(files) + 2, path_bytes),
    );
    assert_eq!(stager.room_needed(), expected_charge);

    store.set_budget(baseline + stager.room_needed());
    let done = stager
      .step_turn(&mut index, &mut store, &[], u64::MAX, &mut clock)
      .unwrap();
    assert_eq!(
      done,
      SizeStep::Done(Kept {
        sized: u64::try_from(landed.len()).unwrap(),
        unsized_logs: 0,
      })
    );
    assert_eq!(stager.room_needed(), 0);
    assert!(index.rendered().is_some());

    index.release(&mut store).unwrap();
    assert_eq!(store.used(), 0);
  }
  assert_interleaved_room_needed_deduplicates_paths();
}

/// Verifies non-contiguous interleaved paths deduplicate `unique_logs` and `path_bytes` in
/// `SizedStager::room_needed()`.
fn assert_interleaved_room_needed_deduplicates_paths() {
  let mut store = ContentStore::new(64 * 1024 * 1024, 256 * 1024).unwrap();
  let (mut index, landed) = build_history(&mut store, 1, 2, 4);
  let mut interleaved: Vec<Landed> = landed
    .iter()
    .filter(|entry| entry.path == CHANGELOG_PATH || entry.path == MANIFEST_PATH)
    .cloned()
    .collect();
  let file_a: Vec<Landed> = landed
    .iter()
    .filter(|entry| entry.path == b"dir/0000/entry.rs")
    .cloned()
    .collect();
  let file_b: Vec<Landed> = landed
    .iter()
    .filter(|entry| entry.path == b"dir/0001/entry.rs")
    .cloned()
    .collect();
  for (entry_a, entry_b) in file_a.into_iter().zip(file_b) {
    interleaved.push(entry_a);
    interleaved.push(entry_b);
  }
  let mut stager = SizedStager::new();
  let mut clock = || 0_u64;
  let step = stager
    .step_turn(&mut index, &mut store, &interleaved, u64::MAX, &mut clock)
    .unwrap();
  assert_eq!(step, SizeStep::More);
  assert!(stager.is_past_grouping());
  let unique_path_bytes = u64::try_from(
    CHANGELOG_PATH.len()
      + MANIFEST_PATH.len()
      + b"dir/0000/entry.rs".len()
      + b"dir/0001/entry.rs".len(),
  )
  .unwrap();
  assert_eq!(
    stager.room_needed(),
    HgIndex::sized_charge(
      u64::try_from(interleaved.len()).unwrap(),
      (4, unique_path_bytes)
    )
  );
  stager.abort(&mut store).unwrap();
  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}

/// P3 #2, R5. Do: fail `SizedStager::step_turn` with an unknown node so it transitions to
/// `Step::Ended`, then poll `step_turn` repeatedly. Expect: every post-error call returns the
/// typed refusal immediately and never livelocks returning `Ok(SizeStep::More)`.
#[test]
fn sized_stager_refuses_repolling_after_error_without_livelock() {
  let mut store = ContentStore::new(64 * 1024 * 1024, 4096).unwrap();
  let mut index = HgIndex::new();
  let bad = [Landed {
    path: CHANGELOG_PATH.to_vec(),
    node: synthetic_node(b'?', 1),
    len: 10,
    identity: [0; 32],
    base: None,
    place: None,
  }];
  let mut stager = SizedStager::new();
  let mut clock = || 0_u64;
  let first = stager.step_turn(&mut index, &mut store, &bad, u64::MAX, &mut clock);
  assert_eq!(first, Err(Refused::SizedOutOfOrder { rev: 0 }));
  assert_eq!(stager.room_needed(), 0);

  for _ in 0..5 {
    let again = stager.step_turn(&mut index, &mut store, &bad, u64::MAX, &mut clock);
    assert_eq!(again, Err(Refused::SizedOutOfOrder { rev: 0 }));
  }
  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}

/// P3 #3, R5, R9. Do: size a 200-revision changelog, then drive a second `SizedStager` re-sizing
/// the same 200 revisions with `quantum = 0` (`stride = 1`). Expect: `Step::Planning` slices the
/// already-sized `span_of` scans cooperatively across `>= 200` turns (one span probe per turn)
/// before finishing with `Kept { sized: 0, unsized_logs: 0 }`.
#[test]
fn sized_stager_slices_already_sized_log_span_scans_cooperatively() {
  let mut store = ContentStore::new(64 * 1024 * 1024, 256 * 1024).unwrap();
  let (mut index, landed) = build_history(&mut store, 200, 0, 0);
  let cs_only: Vec<Landed> = landed
    .into_iter()
    .filter(|entry| entry.path == CHANGELOG_PATH)
    .collect();
  assert_eq!(cs_only.len(), 200);
  keep(&mut index, &mut store, &cs_only).unwrap();

  let mut stager = SizedStager::new();
  let mut clock = || 0_u64;
  step_until(&mut stager, &mut index, &mut store, &cs_only, |st, _| {
    st.is_past_grouping()
  });

  let mut planning_turns = 0_u32;
  let kept = loop {
    planning_turns = planning_turns.saturating_add(1);
    match stager
      .step_turn(&mut index, &mut store, &[], 0, &mut clock)
      .unwrap()
    {
      SizeStep::More => assert!(planning_turns <= 250),
      SizeStep::Done(kept) => break kept,
    }
  };
  assert!(
    planning_turns >= 200,
    "expected >= 200 cooperative planning turns for 200 already-sized revs, got {planning_turns}"
  );
  assert_eq!(kept, Kept::default());

  index.release(&mut store).unwrap();
  assert_eq!(store.used(), 0);
}
