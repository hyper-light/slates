//! The `Texts` section's encoding and the edit form, held to their module docs.

use super::{
  Form, Place, TextCache, TextEntry, TextRow, TextsRefused, apply_and_verify_chain_step,
  apply_into, decode, encode,
};
use crate::log::LogError;
use crate::store::StoreError;

fn entry(path: &[u8], base: Option<[u8; 32]>) -> TextEntry {
  TextEntry {
    path: path.to_vec(),
    tool_id: vec![0xab; 20],
    text: [1; 32],
    len: 11,
    base,
    place: Place {
      payload: [2; 32],
      offset: 7,
      len: 23,
    },
    form: super::Form::Raw,
  }
}

/// A hunk replacing `start..end` of the base with `data`.
fn hunk(start: u32, end: u32, data: &[u8]) -> Vec<u8> {
  [
    start.to_be_bytes().as_slice(),
    &end.to_be_bytes(),
    &u32::try_from(data.len()).unwrap().to_be_bytes(),
    data,
  ]
  .concat()
}

/// A-645 on A-767 (the agreed `Texts` format). Do: encode a whole, an edit and one of Mercurial's own logs as paths;
/// read them back; read every truncation; change the mark to a byte of no kind; add a byte after the end. Expect: read
/// back as written, the bytes pinned at their first entry's head, every truncation refused, the mark refused by its
/// byte, the trailing byte refused.
#[test]
fn a_texts_section_reads_back_as_written_and_is_refused_by_kind() {
  let entries = vec![
    entry(b"README", None),
    entry(b"src/lib.rs", Some([3; 32])),
    entry(b"\0changelog", Some([4; 32])),
  ];
  let bytes = encode(&entries);
  assert_eq!(bytes.get(..8), Some(3u64.to_le_bytes().as_slice()));
  assert_eq!(bytes.get(8..16), Some(6u64.to_le_bytes().as_slice()));
  assert_eq!(bytes.get(16..22), Some(b"README".as_slice()));
  assert_eq!(decode(&bytes), Ok(entries.clone()));
  for end in 0..bytes.len() {
    assert!(decode(&bytes[..end]).is_err(), "cut at {end}");
  }
  let mark = 8 + 8 + 6 + 8 + 20 + 32 + 8;
  let mut bad = bytes.clone();
  bad[mark] = 9;
  assert_eq!(decode(&bad), Err(TextsRefused::Mark(9)));
  let mut trailing = bytes;
  trailing.push(0);
  assert_eq!(decode(&trailing), Err(TextsRefused::Trailing));
  assert_eq!(decode(&u64::MAX.to_le_bytes()), Err(TextsRefused::Count));
}

/// The one edit form (Mercurial's hunks). Do: apply an edit of two hunks, an empty edit, and edits whose hunk is out of
/// order, past the base, cut short, or that make another length than asked. Expect: the text, the base itself, and each
/// refusal by kind with nothing written.
#[test]
fn an_edit_makes_its_text_or_is_refused_before_writing() {
  let base = b"hello, quiet world";
  let edit = [hunk(0, 5, b"HELLO"), hunk(7, 12, b"loud")].concat();
  let mut out = b"left over".to_vec();
  apply_into(base, &edit, 17, &mut out).unwrap();
  assert_eq!(out, b"HELLO, loud world");
  apply_into(base, &[], 18, &mut out).unwrap();
  assert_eq!(out, base);
  let mut untouched = b"kept".to_vec();
  for (edit, len, refused) in [
    (
      [hunk(7, 12, b""), hunk(0, 5, b"")].concat(),
      8,
      TextsRefused::Hunk,
    ),
    (hunk(10, 30, b""), 10, TextsRefused::Hunk),
    (hunk(0, 1, b"x")[..12].to_vec(), 18, TextsRefused::Hunk),
    (hunk(0, 5, b"HELLO"), 99, TextsRefused::Length),
  ] {
    assert_eq!(apply_into(base, &edit, len, &mut untouched), Err(refused));
    assert_eq!(untouched, b"kept");
  }
}

/// Round-4 A5 (`make_chain` BLAKE3 check): Do: run `apply_and_verify_chain_step` on both a whole
/// text and a delta edit whose materialized bytes have a 1-bit flip relative to `identity`, then
/// run it with the matching bytes.
/// Expect: mismatched bytes return `Err(StoreError::Log(LogError::Corrupt("a text's bytes")))` and
/// NEVER poison `TextCache` (`cache.get(&identity).is_none()`, `cache.made == 0`); matching bytes
/// succeed and populate `TextCache`.
#[test]
fn make_chain_step_verifies_blake3_before_caching_and_never_poisons_text_cache() {
  let whole = b"authentic mercurial full text".to_vec();
  let whole_id = *blake3::hash(&whole).as_bytes();
  let mut bad_whole = whole.clone();
  bad_whole[5] ^= 0x01;
  let dummy_place = Place {
    payload: [0; 32],
    offset: 0,
    len: whole.len() as u64,
  };
  let whole_row = TextRow {
    sequence: 1,
    len: whole.len() as u64,
    base: None,
    place: dummy_place,
    form: Form::Raw,
  };
  let mut cache = TextCache::new(1 << 20);
  let mut next = Vec::new();
  let err = apply_and_verify_chain_step(
    &whole_id,
    &whole_row,
    &bad_whole,
    &[],
    &mut next,
    &mut cache,
  );
  assert!(matches!(
    err,
    Err(StoreError::Log(LogError::Corrupt("a text's bytes")))
  ));
  assert_eq!((cache.get(&whole_id), cache.made), (None, 0));

  apply_and_verify_chain_step(&whole_id, &whole_row, &whole, &[], &mut next, &mut cache).unwrap();
  assert_eq!(
    (cache.get(&whole_id), cache.made),
    (Some(whole.as_slice()), 1)
  );

  let edited_expected = b"authentic subversion full text".to_vec();
  let edited_id = *blake3::hash(&edited_expected).as_bytes();
  let bad_edit = hunk(10, 19, b"subversioX");
  let edit_row = TextRow {
    sequence: 2,
    len: edited_expected.len() as u64,
    base: Some(whole_id),
    place: dummy_place,
    form: Form::Raw,
  };
  let edit_err = apply_and_verify_chain_step(
    &edited_id, &edit_row, &bad_edit, &whole, &mut next, &mut cache,
  );
  assert!(matches!(
    edit_err,
    Err(StoreError::Log(LogError::Corrupt("a text's bytes")))
  ));
  assert_eq!((cache.get(&edited_id), cache.made), (None, 1));
}

/// A-946 R4 STATE B2 (`texts::validate_row`): Do: validate well-formed and malformed rows across
/// all four derived text tables (`T`, `H`, `K`, `I`) and a non-text table tag.
///
/// Expect: valid `T`/`H`/`K`/`I` rows return `Ok(true)`, non-text tags return `Ok(false)`, and
/// every truncated, wrong-length, or bad-mark `T`/`H`/`K`/`I` row refuses `Err(StoreError::BadRow)`.
#[test]
fn validate_row_accepts_valid_text_tables_and_rejects_malformed_rows() {
  let valid_entry = entry(b"a/b.rs", None);
  let mut t_val = Vec::new();
  super::put_row_value(&mut t_val, 1, &valid_entry);
  let mut i_val = valid_entry.text.to_vec();
  i_val.extend_from_slice(&t_val);

  let t_key = super::text_key(1, &valid_entry.text);
  let h_key = super::history_key(1, &[7; 32], (1, 0));
  let k_key = super::keeper_key(1, &valid_entry.text, (1, 0));
  let i_key = super::tool_key(1, &[7; 32], b"node-1");

  assert!(super::validate_row(&t_key, &t_val).unwrap());
  assert!(super::validate_row(&h_key, &[9; 32]).unwrap());
  assert!(super::validate_row(&k_key, b"").unwrap());
  assert!(super::validate_row(&i_key, &i_val).unwrap());
  assert!(!super::validate_row(b"Cfoo", b"bar").unwrap());

  let mut bad_mark = t_val.clone();
  bad_mark[16] = 9;
  for (key, val) in [
    (&t_key[..10], t_val.as_slice()),
    (&t_key[..], bad_mark.as_slice()),
    (&h_key[..], b"short"),
    (&k_key[..], b"non-empty"),
    (&i_key[..super::TOOL_KEY_FIXED], i_val.as_slice()),
    (&i_key[..], b"bad-tool-val"),
  ] {
    assert!(matches!(
      super::validate_row(key, val),
      Err(StoreError::BadRow)
    ));
  }
}

/// Creates an in-memory `ShardDb<SimFile>` for `texts` unit tests.
fn sim_rows_db(seed: u64) -> mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile> {
  let sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    seed,
  )
  .unwrap();
  mantle_engine::shard_db::ShardDb::create(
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

/// Inserts a live `P` row covering `0..len` for `payload` into `rows`.
fn seed_payload_row(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  payload: &[u8; 32],
  len: u64,
) {
  let mut key = [0u8; 33];
  key[0] = b'P';
  key[1..33].copy_from_slice(payload);
  let mut val = [0u8; 16];
  val[0..8].copy_from_slice(&48u64.to_le_bytes());
  val[8..16].copy_from_slice(&len.to_le_bytes());
  rows.put(&key, &val).unwrap();
}

/// Deletes `P[payload]` from `rows` to simulate a forgotten/corrupt payload section.
fn delete_payload_row(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  payload: &[u8; 32],
) {
  let mut key = [0u8; 33];
  key[0] = b'P';
  key[1..33].copy_from_slice(payload);
  rows.delete(&key).unwrap();
}

/// Builds a synthetic `Header` for `texts::put_entries` unit tests.
fn test_header(sequence: u64) -> crate::log::Header {
  crate::log::Header {
    tool: crate::log::Tool::Mercurial,
    repository: 1,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 1,
    work: sequence,
    time_ns: sequence,
    sections: 2,
  }
}

/// Builds one synthetic `TextEntry` with explicit `(path, tool_id, text, base, payload_tag)`.
fn make_synth_entry(
  path: &[u8],
  tool_id: &[u8],
  text: [u8; 32],
  base: Option<[u8; 32]>,
  payload: [u8; 32],
) -> TextEntry {
  TextEntry {
    path: path.to_vec(),
    tool_id: tool_id.to_vec(),
    text,
    len: 14,
    base,
    place: Place {
      payload,
      offset: 0,
      len: 14,
    },
    form: Form::Raw,
  }
}

/// Reads decoded `T[text]` for repository 1 from `rows`.
fn get_text_row(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  text: &[u8; 32],
) -> Option<TextRow> {
  let mut val = Vec::new();
  if !rows.get(&super::text_key(1, text), &mut val).unwrap() {
    return None;
  }
  super::decode_row(&val)
}

/// A-946 R7 BLOCKER 4 (`texts::forget_rows` acyclic keeper selection): Do: populate `ShardDb` with
/// `seq=1: a (whole)`, `seq=2: b (delta on a)`, `seq=3: a (delta on b)`, `seq=4: a (whole)` and
/// call `texts::forget_rows` for `seq=1`.
///
/// Expect: `T[a]` selects acyclic whole keeper `seq=4` (`base: None`) instead of cyclic `seq=3`
/// (`base: Some(b)`).
#[test]
fn r7_forget_rows_skips_cyclic_keeper_for_later_acyclic_keeper() {
  let mut rows = sim_rows_db(401);
  let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
  let e1 = make_synth_entry(b"file.txt", &[1; 20], a, None, [1; 32]);
  let e2 = make_synth_entry(b"file.txt", &[2; 20], b, Some(a), [2; 32]);
  let e3 = make_synth_entry(b"file.txt", &[3; 20], a, Some(b), [3; 32]);
  let e4 = make_synth_entry(b"file.txt", &[4; 20], a, None, [4; 32]);
  for (seq, ent) in [(1u64, &e1), (2, &e2), (3, &e3), (4, &e4)] {
    seed_payload_row(&mut rows, &ent.place.payload, ent.place.len);
    super::put_entries(&mut rows, &test_header(seq), vec![ent.clone()], (&[], None)).unwrap();
  }
  let by_seq = [e1.clone(), e2, e3, e4];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(vec![by_seq[usize::try_from(seq - 1).unwrap()].clone()])
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &[e1],
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  let chosen = get_text_row(&mut rows, &a).unwrap();
  assert_eq!(chosen.sequence, 4);
  assert_eq!(chosen.base, None);
}

/// Seeds `P` rows and applies `texts::put_entries` for each `(sequence, entries)` in order.
fn seed_sequences(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  sequences: &[(u64, &[TextEntry])],
) {
  for &(seq, entries) in sequences {
    for ent in entries {
      seed_payload_row(rows, &ent.place.payload, ent.place.len);
    }
    super::put_entries(rows, &test_header(seq), entries.to_vec(), (&[], None)).unwrap();
  }
}

/// R8 State-B2 Case 2A/2D (dangling co-retired base): forgetting `seq=1` owning `[A whole, B whole]`
/// via either `forget_rows` or `forget_rows_by_sequence` must pick `seq=3 (A whole)` over `seq=2
/// (A->B)` regardless of entry order.
fn assert_r8_case_2a_and_2d_dangling_co_retirement(reverse: bool, by_sequence: bool) {
  let mut rows = sim_rows_db(410 + u64::from(reverse) + u64::from(by_sequence) * 2);
  let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
  let mut s1 = vec![
    make_synth_entry(b"f1", &[1; 4], a, None, [1; 32]),
    make_synth_entry(b"f2", &[2; 4], b, None, [2; 32]),
  ];
  if reverse {
    s1.reverse();
  }
  let s2 = vec![make_synth_entry(b"f2", &[3; 4], a, Some(b), [3; 32])];
  let s3 = vec![make_synth_entry(b"f3", &[4; 4], a, None, [4; 32])];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3)]);
  let by_seq = [s1.clone(), s2, s3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(by_seq[usize::try_from(seq - 1).unwrap()].clone())
  };
  let changed = if by_sequence {
    super::forget_rows_by_sequence(
      &mut rows,
      (1, 1),
      (4096, super::SurvivorHealing::Immediate),
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  } else {
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  };
  assert!(changed > 0);
  let row_a = get_text_row(&mut rows, &a).unwrap();
  assert_eq!((row_a.sequence, row_a.base), (3, None));
  assert_eq!(get_text_row(&mut rows, &b), None);
}

/// R8 State-B2 Case 2B (file swap cycle): `seq=1 [A, B]`, `seq=2 [B->A, A->B]`, `seq=3 [A, B->A]`
/// must promote `A=seq3(whole)` and `B=delta(A)` with zero cycle.
fn assert_r8_case_2b_swap() {
  let (a, b) = ([0x11u8; 32], [0x22u8; 32]);
  let mut rows = sim_rows_db(415);
  let s1 = vec![
    make_synth_entry(b"f1", &[1; 4], a, None, [1; 32]),
    make_synth_entry(b"f2", &[2; 4], b, None, [2; 32]),
  ];
  let s2 = vec![
    make_synth_entry(b"f1", &[3; 4], b, Some(a), [3; 32]),
    make_synth_entry(b"f2", &[4; 4], a, Some(b), [4; 32]),
  ];
  let s3 = vec![
    make_synth_entry(b"f3", &[5; 4], a, None, [5; 32]),
    make_synth_entry(b"f4", &[6; 4], b, Some(a), [6; 32]),
  ];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3)]);
  let seqs = [s1.clone(), s2, s3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  let row_a = get_text_row(&mut rows, &a).unwrap();
  let row_b = get_text_row(&mut rows, &b).unwrap();
  assert_eq!((row_a.sequence, row_a.base), (3, None));
  assert_eq!(row_b.base, Some(a));
}

/// R8 State-B2 Case 2C (false-positive cycle rejection): `seq=1 [A, B->A, C]`, `seq=2 [B, A->B]`,
/// `seq=3 [A->C]` must promote `B=seq2(whole)` and `A=seq2(A->B)` rather than dangling `A->C`.
fn assert_r8_case_2c_false_cycle() {
  let (a, b, c) = ([0x11u8; 32], [0x22u8; 32], [0x33u8; 32]);
  let mut rows = sim_rows_db(416);
  let c1 = vec![
    make_synth_entry(b"f1", &[1; 4], a, None, [11; 32]),
    make_synth_entry(b"f2", &[2; 4], b, Some(a), [12; 32]),
    make_synth_entry(b"f3", &[3; 4], c, None, [13; 32]),
  ];
  let c2 = vec![
    make_synth_entry(b"f2", &[4; 4], b, None, [14; 32]),
    make_synth_entry(b"f1", &[5; 4], a, Some(b), [15; 32]),
  ];
  let c3 = vec![make_synth_entry(b"f3", &[6; 4], a, Some(c), [16; 32])];
  seed_sequences(&mut rows, &[(1, &c1), (2, &c2), (3, &c3)]);
  let seqs = [c1.clone(), c2, c3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &c1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  let ca = get_text_row(&mut rows, &a).unwrap();
  let cb = get_text_row(&mut rows, &b).unwrap();
  assert_eq!((ca.sequence, ca.base), (2, Some(b)));
  assert_eq!((cb.sequence, cb.base), (2, None));
  assert_eq!(get_text_row(&mut rows, &c), None);
}

/// A-946 R8 STATE BLOCKER 2 (sequence-atomic `T` retirement & fixed-point promotion): Do: run
/// Cases 2A (both entry orders), 2B (file swap), 2C (false-positive cycle), and 2D (corrupt-`Texts`
/// `forget_rows_by_sequence`).
///
/// Expect: every surviving text resolves to a rooted acyclic `T` chain with no dangling bases or
/// swap cycles.
#[test]
fn r8_state_b2_sequence_atomic_forget_resolves_co_retired_bases_and_swaps() {
  for reverse in [false, true] {
    for by_sequence in [false, true] {
      assert_r8_case_2a_and_2d_dangling_co_retirement(reverse, by_sequence);
    }
  }
  assert_r8_case_2b_swap();
  assert_r8_case_2c_false_cycle();
}

/// A-946 R8 STATE BLOCKER 3 (live-`P` keeper filtering for `T` and `I`): Do: land `seq=1` and
/// `seq=2` sharing payload `P_shared` and `seq=3` with distinct live `P_other` (same text & tool
/// id), delete `P_shared` (simulating corrupt alternate removal), and call `forget_rows(1, 1)`.
///
/// Expect: BOTH `T[A]` and `I[file.txt, node]` promote `seq=3` (`P_other`), skipping dead-`P`
/// `seq=2`.
#[test]
fn r8_state_b3_keeper_promotion_skips_dead_payload_for_texts_and_tools() {
  let mut rows = sim_rows_db(420);
  let a = [0xAAu8; 32];
  let (p_shared, p_other) = ([0x51u8; 32], [0x53u8; 32]);
  let e1 = make_synth_entry(b"file.txt", b"node-a", a, None, p_shared);
  let e2 = make_synth_entry(b"file.txt", b"node-a", a, None, p_shared);
  let e3 = make_synth_entry(b"file.txt", b"node-a", a, None, p_other);
  seed_payload_row(&mut rows, &p_shared, 14);
  seed_payload_row(&mut rows, &p_other, 14);
  for (seq, ent) in [(1u64, &e1), (2, &e2), (3, &e3)] {
    super::put_entries(&mut rows, &test_header(seq), vec![ent.clone()], (&[], None)).unwrap();
  }
  delete_payload_row(&mut rows, &p_shared);
  let by_seq = [e1.clone(), e2, e3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(vec![by_seq[usize::try_from(seq - 1).unwrap()].clone()])
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &[e1],
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  let row_a = get_text_row(&mut rows, &a).unwrap();
  assert_eq!((row_a.sequence, row_a.place.payload), (3, p_other));
  let mut val = Vec::new();
  let path_hash = *blake3::hash(b"file.txt").as_bytes();
  assert!(
    rows
      .get(&super::tool_key(1, &path_hash, b"node-a"), &mut val)
      .unwrap()
  );
  let (_, tool_row) = super::decode_tool_value(&val).unwrap();
  assert_eq!((tool_row.sequence, tool_row.place.payload), (3, p_other));
}

/// A-946 R8 STATE BLOCKER 1 & Case 2E (`texts::put_entries` healing unhealthy `T` and `I` rows):
/// Do: create cyclic fallback `T[A]=seq3(A->B)` via `forget_rows(1, 1)` on `1:A, 2:B->A, 3:A->B`,
/// then call `put_entries` with healthy whole `A` (and also verify a dead-`P` `I` row is healed by
/// a live-`P` entry while healthy rows stay unchanged).
///
/// Expect: `put_entries` overwrites cyclic `T[A]` with the incoming whole `A`, heals dead-`P` `I`,
/// and leaves an already-healthy `T` row owned by its original sequence.
#[test]
fn r8_state_b1_put_entries_heals_cyclic_t_and_dead_payload_i_rows() {
  let mut rows = sim_rows_db(425);
  let (a, b) = ([0xA1u8; 32], [0xB2u8; 32]);
  let e1 = make_synth_entry(b"file.txt", b"n1", a, None, [1; 32]);
  let e2 = make_synth_entry(b"file.txt", b"n2", b, Some(a), [2; 32]);
  let e3 = make_synth_entry(b"file.txt", b"n3", a, Some(b), [3; 32]);
  for (seq, ent) in [(1u64, &e1), (2, &e2), (3, &e3)] {
    seed_payload_row(&mut rows, &ent.place.payload, ent.place.len);
    super::put_entries(&mut rows, &test_header(seq), vec![ent.clone()], (&[], None)).unwrap();
  }
  let by_seq = [e1.clone(), e2, e3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(vec![by_seq[usize::try_from(seq - 1).unwrap()].clone()])
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &[e1],
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  // T[A] is now cyclic fallback seq=3 (A->B); heal with seq=4 (A whole).
  let heal = make_synth_entry(b"file.txt", b"n4", a, None, [4; 32]);
  seed_payload_row(&mut rows, &heal.place.payload, heal.place.len);
  super::put_entries(&mut rows, &test_header(4), vec![heal], (&[], None)).unwrap();
  let healed = get_text_row(&mut rows, &a).unwrap();
  assert_eq!((healed.sequence, healed.base), (4, None));
  // Healthy T[A] (seq=4) must NOT be overwritten by a subsequent seq=5 whole.
  let later = make_synth_entry(b"file.txt", b"n4", a, None, [5; 32]);
  seed_payload_row(&mut rows, &later.place.payload, later.place.len);
  super::put_entries(&mut rows, &test_header(5), vec![later.clone()], (&[], None)).unwrap();
  assert_eq!(get_text_row(&mut rows, &a).unwrap().sequence, 4);
  // Deleting P[4] makes I[file.txt, n4] dead-P; landing seq=6 with live P[6] heals I.
  delete_payload_row(&mut rows, &[4; 32]);
  let heal_i = make_synth_entry(b"file.txt", b"n4", a, None, [6; 32]);
  seed_payload_row(&mut rows, &[6; 32], 14);
  super::put_entries(&mut rows, &test_header(6), vec![heal_i], (&[], None)).unwrap();
  let mut val = Vec::new();
  let path_hash = *blake3::hash(b"file.txt").as_bytes();
  assert!(
    rows
      .get(&super::tool_key(1, &path_hash, b"n4"), &mut val)
      .unwrap()
  );
  let (_, tool_row) = super::decode_tool_value(&val).unwrap();
  assert_eq!((tool_row.sequence, tool_row.place.payload), (6, [6; 32]));
}

/// Builds a larger in-memory `ShardDb<SimFile>` with a 1 KiB memtable and zero caches so flushed
/// rows hit `IoStats::reads` deterministically, measuring exact lookup complexity without any
/// wall-clock dependence.
fn sim_rows_db_scaled(seed: u64) -> mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile> {
  let sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    seed,
  )
  .unwrap();
  let mut db = mantle_engine::shard_db::ShardDb::create(
    sim,
    mantle_engine::store::Config {
      page_size: 4096,
      extent_pages: 32,
      max_extents: 256,
    },
    1024,
    mantle_engine::trunk::TrunkConfig {
      fanout: 4,
      leaf_entries: 64,
    },
  )
  .unwrap();
  db.set_cache(0);
  db.set_record_cache(0);
  db
}

/// Counts deterministic engine point-read work (`reads + cache_hits + cache_misses`) on `rows`.
fn engine_point_reads(rows: &mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>) -> u64 {
  let (_, _, io) = rows.stats();
  io.reads
    .saturating_add(io.cache_hits)
    .saturating_add(io.cache_misses)
}

/// Builds a linear delta chain of `len` distinct texts over one shared payload (`reverse` reverses
/// entry order).
fn synth_chain_entries(len: usize, payload: [u8; 32], reverse: bool) -> Vec<TextEntry> {
  let mut out = Vec::with_capacity(len);
  let mut prev: Option<[u8; 32]> = None;
  for step in 0..len {
    let tid = *blake3::hash(&step.to_le_bytes()).as_bytes();
    out.push(make_synth_entry(
      b"chain.txt",
      &step.to_le_bytes(),
      tid,
      prev,
      payload,
    ));
    prev = Some(tid);
  }
  if reverse {
    out.reverse();
  }
  out
}

/// Measures deterministic engine point-reads for landing a unique-absent chain of `len` entries
/// (`reverse` toggles entry order), flushing branches, then re-landing the exact same existing
/// chain.
fn measure_chain_reads(seed: u64, len: usize, reverse: bool) -> (u64, u64) {
  let mut rows = sim_rows_db_scaled(seed);
  let payload = [0x44u8; 32];
  seed_payload_row(&mut rows, &payload, 14);
  rows.flush().unwrap();
  let entries = synth_chain_entries(len, payload, reverse);
  let before_first = engine_point_reads(&rows);
  super::put_entries(&mut rows, &test_header(1), entries.clone(), (&[], None)).unwrap();
  let first_reads = engine_point_reads(&rows).saturating_sub(before_first);
  rows.flush().unwrap();
  let before_reland = engine_point_reads(&rows);
  super::put_entries(&mut rows, &test_header(2), entries, (&[], None)).unwrap();
  let reland_reads = engine_point_reads(&rows).saturating_sub(before_reland);
  (first_reads, reland_reads)
}

/// Builds a reverse-ordered chain of `pairs` `(dup_text, unique_intermediate)` stages where each
/// `dup_text` appears twice (first as a self-cycle, then as a valid delta/whole) interleaved with
/// unique-absent intermediate nodes, returning `(entries, ids_in_chain_order)`.
fn synth_reverse_dup_with_unique_intermediates(
  pairs: usize,
  payload: [u8; 32],
) -> (Vec<TextEntry>, Vec<[u8; 32]>) {
  let mut ids = Vec::with_capacity(pairs * 2);
  let mut entries = Vec::with_capacity(pairs * 3);
  let mut prev: Option<[u8; 32]> = None;
  for step in 0..pairs {
    let dup_id = *blake3::hash(&(step * 2).to_le_bytes()).as_bytes();
    let uniq_id = *blake3::hash(&(step * 2 + 1).to_le_bytes()).as_bytes();
    ids.push(dup_id);
    ids.push(uniq_id);
    // Healthy candidate and cyclic duplicate for `dup_id`, plus unique intermediate `uniq_id -> dup_id`.
    entries.push(make_synth_entry(b"d.txt", &[], dup_id, prev, payload));
    entries.push(make_synth_entry(
      b"d.txt",
      &[],
      dup_id,
      Some(dup_id),
      payload,
    ));
    entries.push(make_synth_entry(
      b"u.txt",
      &[],
      uniq_id,
      Some(dup_id),
      payload,
    ));
    prev = Some(uniq_id);
  }
  entries.reverse();
  (entries, ids)
}

/// Measures deterministic point-reads and verifies every node heals on a reverse duplicate chain
/// interleaved with unique-absent intermediate nodes.
fn measure_and_verify_reverse_dup_chain(seed: u64, pairs: usize) -> u64 {
  let mut rows = sim_rows_db_scaled(seed);
  let payload = [0x55u8; 32];
  seed_payload_row(&mut rows, &payload, 14);
  let (entries, ids) = synth_reverse_dup_with_unique_intermediates(pairs, payload);
  let before = engine_point_reads(&rows);
  super::put_entries(&mut rows, &test_header(1), entries, (&[], None)).unwrap();
  let reads = engine_point_reads(&rows).saturating_sub(before);
  for (idx, id) in ids.iter().enumerate() {
    let row = get_text_row(&mut rows, id).unwrap();
    let expected_base = idx.checked_sub(1).map(|prev| ids[prev]);
    assert_eq!(
      row.base, expected_base,
      "node {idx} must heal to rooted chain"
    );
  }
  reads
}

/// Verifies an existing cycle `T[X]=X->B, T[B]=B->X` healed by `[X->dead, B whole]` preserves
/// original `T[X]=X->B` once `B` heals instead of overwriting `T[X]` with the dead candidate.
fn assert_existing_cycle_heals_sibling_without_dead_overwrite() {
  let mut rows = sim_rows_db(439);
  let (x, b, dead) = ([0x11u8; 32], [0x22u8; 32], [0x99u8; 32]);
  seed_payload_row(&mut rows, &[1; 32], 14);
  seed_payload_row(&mut rows, &[2; 32], 14);
  seed_payload_row(&mut rows, &[3; 32], 14);
  seed_payload_row(&mut rows, &[4; 32], 14);
  super::put_entries(
    &mut rows,
    &test_header(1),
    vec![
      make_synth_entry(b"f", b"x1", x, Some(b), [1; 32]),
      make_synth_entry(b"f", b"b1", b, Some(x), [2; 32]),
    ],
    (&[], None),
  )
  .unwrap();
  super::put_entries(
    &mut rows,
    &test_header(2),
    vec![
      make_synth_entry(b"f", b"x2", x, Some(dead), [3; 32]),
      make_synth_entry(b"f", b"b2", b, None, [4; 32]),
    ],
    (&[], None),
  )
  .unwrap();
  let row_b = get_text_row(&mut rows, &b).unwrap();
  let row_x = get_text_row(&mut rows, &x).unwrap();
  assert_eq!((row_b.sequence, row_b.base), (2, None));
  assert_eq!((row_x.sequence, row_x.base), (1, Some(b)));
}

/// A-946 R9 STATE BLOCKER 1 (`texts::put_entries` linear O(N) scaling & memoized promotion):
/// Do: measure deterministic engine point-reads across 4x chain scale on (a) forward unique-absent
/// chains, (b) reverse unique-absent chains, (c) re-landing existing healthy chains, and (d)
/// reverse duplicate-absent chains interleaved with unique-absent intermediate nodes; also verify
/// existing-cycle sibling healing.
///
/// Expect: every 4x chain-size increase keeps engine point-reads strictly linear per entry (never
/// quadratic `Theta(L^2)` blowup), and every healed chain resolves cleanly to its live root.
#[test]
fn r9_state_b1_put_entries_scales_linearly_across_forward_reverse_existing_and_dup_chains() {
  let (fwd_small, reland_small) = measure_chain_reads(430, 80, false);
  let (fwd_large, reland_large) = measure_chain_reads(431, 320, false);
  // Pre-fix quadratic put_entries performed 101,392 reads at L=320 (317/entry); linear stays < 10/entry.
  assert!(
    fwd_large <= 320 * 10,
    "forward unique-absent chain must stay O(L): L=80 reads={fwd_small}, L=320 reads={fwd_large}"
  );
  assert!(
    reland_large <= 320 * 16,
    "re-landing existing healthy chain must stay O(L): L=80 reads={reland_small}, L=320 reads={reland_large}"
  );

  let (rev_small, _) = measure_chain_reads(432, 40, true);
  let (rev_large, _) = measure_chain_reads(433, 160, true);
  assert!(
    rev_large <= 160 * 10,
    "reverse unique-absent chain must stay O(L): L=40 reads={rev_small}, L=160 reads={rev_large}"
  );

  let dup_small = measure_and_verify_reverse_dup_chain(434, 25);
  let dup_large = measure_and_verify_reverse_dup_chain(435, 100);
  assert!(
    dup_large <= 300 * 24,
    "reverse duplicate+unique chain must stay O(L): pairs=25 reads={dup_small}, pairs=100 reads={dup_large}"
  );

  assert_existing_cycle_heals_sibling_without_dead_overwrite();
}

/// Runs Scenario 3 (`retire_entry_rows` vs `forget_rows_by_sequence` decoded `I`-row `text_id`):
/// `seq=1` has `[ord 0: id_t1 dead-P, ord 1: id_t2 live-P]` on the same `(path, tool_id)` and
/// `seq=2` keeps `id_t2` with a distinct live `P`.
fn assert_r9_b3_tool_retire_parity(by_sequence: bool) {
  let mut rows = sim_rows_db(440 + u64::from(by_sequence));
  let (id_t1, id_t2) = ([0x11u8; 32], [0x22u8; 32]);
  let (dead_p, p1, p2) = ([0xEEu8; 32], [0x61u8; 32], [0x62u8; 32]);
  seed_payload_row(&mut rows, &p1, 14);
  seed_payload_row(&mut rows, &p2, 14);
  let s1 = vec![
    make_synth_entry(b"f", b"node-1", id_t1, None, dead_p),
    make_synth_entry(b"f", b"node-1", id_t2, None, p1),
  ];
  let s2 = vec![make_synth_entry(b"f", b"node-1", id_t2, None, p2)];
  super::put_entries(&mut rows, &test_header(1), s1.clone(), (&[], None)).unwrap();
  super::put_entries(&mut rows, &test_header(2), s2.clone(), (&[], None)).unwrap();
  let seqs = [s1.clone(), s2];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  let changed = if by_sequence {
    super::forget_rows_by_sequence(
      &mut rows,
      (1, 1),
      (4096, super::SurvivorHealing::Immediate),
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  } else {
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  };
  assert!(changed > 0);
  let mut val = Vec::new();
  let path_hash = *blake3::hash(b"f").as_bytes();
  assert!(
    rows
      .get(&super::tool_key(1, &path_hash, b"node-1"), &mut val)
      .unwrap(),
    "by_sequence={by_sequence}: I row must promote to seq=2 instead of vanishing"
  );
  let (got_tid, got_row) = super::decode_tool_value(&val).unwrap();
  assert_eq!((got_tid, got_row.sequence), (id_t2, 2));
}

/// A-946 R9 STATE BLOCKER 3 (`texts::retire_entry_rows` decoded `I`-row `text_id` parity): Do:
/// land `seq=1` with dead-`P` `id_t1` at ordinal 0 and live-`P` `id_t2` at ordinal 1 under the
/// same `(path, tool_id)`, land `seq=2` keeping `id_t2`, and retire `seq=1` via BOTH `forget_rows`
/// and `forget_rows_by_sequence`.
///
/// Expect: both paths decode and preserve `id_t2` from the retired `I` row and promote `seq=2`.
#[test]
fn r9_state_b3_retire_entry_rows_uses_decoded_tool_text_id() {
  assert_r9_b3_tool_retire_parity(false);
  assert_r9_b3_tool_retire_parity(true);
}

/// R9 S1 Case 2A: `1: A whole, 2: B->A, 3: B whole; forget(1,1)` promotes `T[B]` to `seq=3` whole.
fn assert_r9_s1_case_2a_dangling_upstream_base() {
  let mut rows = sim_rows_db(450);
  let (a, b) = ([0xA1u8; 32], [0xB2u8; 32]);
  let s1 = vec![make_synth_entry(b"f", b"na", a, None, [1; 32])];
  let s2 = vec![make_synth_entry(b"f", b"nb1", b, Some(a), [2; 32])];
  let s3 = vec![make_synth_entry(b"f", b"nb2", b, None, [3; 32])];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3)]);
  let seqs = [s1.clone(), s2, s3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  assert_eq!(get_text_row(&mut rows, &a), None);
  let row_b = get_text_row(&mut rows, &b).unwrap();
  assert_eq!((row_b.sequence, row_b.base), (3, None));
}

/// R9 S1 Case 2B: `1: A whole, 2: B->A, 3: A->B, 4: B whole; forget(1,1)` heals BOTH `T[B]`
/// (`seq=4` whole) and `T[A]` (`seq=3 -> B`).
fn assert_r9_s1_case_2b_cycle_despite_whole_keeper() {
  let mut rows = sim_rows_db(451);
  let (a, b) = ([0xA1u8; 32], [0xB2u8; 32]);
  let s1 = vec![make_synth_entry(b"f", b"na1", a, None, [1; 32])];
  let s2 = vec![make_synth_entry(b"f", b"nb1", b, Some(a), [2; 32])];
  let s3 = vec![make_synth_entry(b"f", b"na2", a, Some(b), [3; 32])];
  let s4 = vec![make_synth_entry(b"f", b"nb2", b, None, [4; 32])];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3), (4, &s4)]);
  let seqs = [s1.clone(), s2, s3, s4];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  let row_b = get_text_row(&mut rows, &b).unwrap();
  let row_a = get_text_row(&mut rows, &a).unwrap();
  assert_eq!((row_b.sequence, row_b.base), (4, None));
  assert_eq!((row_a.sequence, row_a.base), (3, Some(b)));
}

/// R9 S1 preservation check: when surviving dependent `B->A` has NO whole keeper, forgetting `A`
/// preserves `T[B] = seq=2 (B->A)` rather than silently deleting `T[B]` to `None`.
fn assert_r9_s1_unrecoverable_dependent_preserved() {
  let mut rows = sim_rows_db(452);
  let (a, b) = ([0xA1u8; 32], [0xB2u8; 32]);
  let s1 = vec![make_synth_entry(b"f", b"na1", a, None, [1; 32])];
  let s2 = vec![make_synth_entry(b"f", b"nb1", b, Some(a), [2; 32])];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2)]);
  let seqs = [s1.clone(), s2];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  assert_eq!(get_text_row(&mut rows, &a), None);
  let row_b = get_text_row(&mut rows, &b).unwrap();
  assert_eq!((row_b.sequence, row_b.base), (2, Some(a)));
}

/// R9 S2 `KeeperTextsCache` non-vacuity check: forgetting a changeset retiring 6 chained texts
/// whose keepers span 2 sequences across multiple passes + `I` rows invokes `entries_of` at most
/// once per distinct keeper sequence (`<= 2`).
fn assert_r9_s2_keeper_cache_reads_each_sequence_once() {
  let mut rows = sim_rows_db_scaled(453);
  let ids: Vec<[u8; 32]> = (0..6usize)
    .map(|n| *blake3::hash(&n.to_le_bytes()).as_bytes())
    .collect();
  let s1: Vec<TextEntry> = ids
    .iter()
    .enumerate()
    .map(|(n, &id)| make_synth_entry(b"f", &[u8::try_from(n).unwrap()], id, None, [1; 32]))
    .collect();
  // seq=2 holds reverse-ordered delta chain over seq=3's root (forces multi-pass promotion + I).
  let mut s2: Vec<TextEntry> = (1..6)
    .rev()
    .map(|n| {
      make_synth_entry(
        b"f",
        &[u8::try_from(n).unwrap()],
        ids[n],
        Some(ids[n - 1]),
        [2; 32],
      )
    })
    .collect();
  s2.push(make_synth_entry(b"f", &[0], ids[0], Some(ids[5]), [2; 32]));
  let s3 = vec![make_synth_entry(b"f", &[0], ids[0], None, [3; 32])];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3)]);
  let seqs = [s1.clone(), s2, s3];
  let calls = std::cell::Cell::new(0usize);
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    calls.set(calls.get() + 1);
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  assert!(
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
      > 0
  );
  assert_eq!(get_text_row(&mut rows, &ids[0]).unwrap().sequence, 3);
  for &id in &ids[1..] {
    assert_eq!(get_text_row(&mut rows, &id).unwrap().sequence, 2);
  }
  assert!(
    calls.get() <= 2,
    "KeeperTextsCache must read each distinct keeper sequence at most once, got {} calls",
    calls.get()
  );
}

/// A-946 R9 STATE SUGGESTIONS 1 & 2 (upstream-base dependent healing & `KeeperTextsCache`): Do:
/// test Case 2A (dangling base with whole keeper), Case 2B (cycle despite whole keeper),
/// unrecoverable dependent preservation, and multi-pass `KeeperTextsCache` read-count bound.
///
/// Expect: Cases 2A & 2B heal every recoverable text to its rooted keeper, unrecoverable
/// dependents stay present, and `entries_of` runs at most once per distinct keeper sequence.
#[test]
fn r9_state_s1_s2_upstream_base_forget_heals_dependents_and_caches_keeper_decodes() {
  assert_r9_s1_case_2a_dangling_upstream_base();
  assert_r9_s1_case_2b_cycle_despite_whole_keeper();
  assert_r9_s1_unrecoverable_dependent_preserved();
  assert_r9_s2_keeper_cache_reads_each_sequence_once();
}

/// Cache-disabled `ShardDb` with `Store`-like memtable and trunk sizing (`1 MiB` memtable,
/// `fanout: 8`, `leaf_entries: 4096`) matching `count.rs` so `rows.flush()` creates one clean
/// branch and engine read counts reflect true lookup complexity across `n=16..128`.
fn sim_rows_db_linear(seed: u64) -> mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile> {
  let sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    seed,
  )
  .unwrap();
  let mut db = mantle_engine::shard_db::ShardDb::create(
    sim,
    mantle_engine::store::Config {
      page_size: 4096,
      extent_pages: 32,
      max_extents: 256,
    },
    1 << 20,
    mantle_engine::trunk::TrunkConfig {
      fanout: 8,
      leaf_entries: 4096,
    },
  )
  .unwrap();
  db.set_cache(0);
  db.set_record_cache(0);
  db
}

/// Measures deterministic engine point-reads for retiring `seq=1` over a `len`-node delta chain
/// kept by `seq=2`, exercising forward/reverse `forget_rows` or BLAKE3-key-order
/// `forget_rows_by_sequence`.
fn measure_r10_b2_forget_chain_reads(
  seed: u64,
  len: usize,
  reverse: bool,
  by_sequence: bool,
) -> u64 {
  let mut rows = sim_rows_db_linear(seed);
  let (p1, p2) = ([0x71u8; 32], [0x72u8; 32]);
  let mut s1 = Vec::with_capacity(len);
  let mut s2 = Vec::with_capacity(len);
  let mut ids = Vec::with_capacity(len);
  let mut prev: Option<[u8; 32]> = None;
  for step in 0..len {
    let tid = *blake3::hash(&step.to_le_bytes()).as_bytes();
    ids.push(tid);
    s1.push(make_synth_entry(b"chain.txt", &[], tid, None, p1));
    s2.push(make_synth_entry(b"chain.txt", &[], tid, prev, p2));
    prev = Some(tid);
  }
  if reverse {
    s1.reverse();
  }
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2)]);
  rows.flush().unwrap();
  let seqs = [s1.clone(), s2];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  let before = engine_point_reads(&rows);
  let changed = if by_sequence {
    super::forget_rows_by_sequence(
      &mut rows,
      (1, 1),
      (4096, super::SurvivorHealing::Immediate),
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  } else {
    super::forget_rows(
      &mut rows,
      (1, 1),
      &s1,
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    )
    .unwrap()
    .rows_changed
  };
  let reads = engine_point_reads(&rows).saturating_sub(before);
  assert!(changed > 0);
  assert_eq!(get_text_row(&mut rows, &ids[len - 1]).unwrap().sequence, 2);
  reads
}

/// Measures deterministic engine point-reads for a 1-entry `forget_rows` retiring root `T_0` when
/// `seq=2` holds surviving forward chain `T_1..T_len` (delta'd onto `T_0`) and `seq=3` keeps `T_1`
/// whole (`retire_unhealthy_survivors` path scanning in BLAKE3 key order).
fn measure_r10_b2_survivor_chain_reads(seed: u64, len: usize) -> u64 {
  let mut rows = sim_rows_db_linear(seed);
  let (p1, p2, p3) = ([0x81u8; 32], [0x82u8; 32], [0x83u8; 32]);
  let ids: Vec<[u8; 32]> = (0..=len)
    .map(|step| *blake3::hash(&(step + 10_000).to_le_bytes()).as_bytes())
    .collect();
  let s1 = vec![make_synth_entry(b"chain.txt", &[], ids[0], None, p1)];
  let s2: Vec<TextEntry> = (1..=len)
    .map(|step| make_synth_entry(b"chain.txt", &[], ids[step], Some(ids[step - 1]), p2))
    .collect();
  let s3 = vec![make_synth_entry(b"chain.txt", &[], ids[1], None, p3)];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3)]);
  rows.flush().unwrap();
  let seqs = [s1.clone(), s2, s3];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  let before = engine_point_reads(&rows);
  let changed = super::forget_rows(
    &mut rows,
    (1, 1),
    &s1,
    super::SurvivorHealing::Immediate,
    &mut entries_of,
  )
  .unwrap()
  .rows_changed;
  let reads = engine_point_reads(&rows).saturating_sub(before);
  assert!(changed > 0);
  assert_eq!(get_text_row(&mut rows, &ids[1]).unwrap().sequence, 3);
  assert_eq!(get_text_row(&mut rows, &ids[len]).unwrap().sequence, 2);
  reads
}

/// A-946 R10 STATE BLOCKER 2 (`run_promotion_fixed_point` O(N) memoized worklist): Do: measure
/// cache-disabled `ShardDb` point-read counts across an 8x chain scale (`n=16` vs `n=128`) on
/// (a) forward vs reverse `forget_rows`, (b) BLAKE3-key-ordered `forget_rows_by_sequence`, and
/// (c) 1-entry `forget_rows` triggering `retire_unhealthy_survivors`.
///
/// Expect: every 8x scale increase stays strictly within the linear work allowance
/// (`reads(128) <= 16 * reads(16)`), and reversing entry order adds zero asymptotic overhead
/// (`rev_128 <= fwd_128 * 2`), eliminating the `Theta(L^2)` rescanning blowup.
#[test]
fn r10_state_b2_promote_retired_texts_scales_linearly_in_reverse_and_random_order() {
  let fwd_128 = measure_r10_b2_forget_chain_reads(459, 128, false, false);
  let rev_16 = measure_r10_b2_forget_chain_reads(460, 16, true, false);
  let rev_128 = measure_r10_b2_forget_chain_reads(461, 128, true, false);
  assert!(
    rev_128 <= 16 * rev_16,
    "reverse forget_rows exceeded linear work bound: n=16 reads={rev_16}, n=128 reads={rev_128}"
  );
  assert!(
    rev_128 <= fwd_128.saturating_mul(2),
    "reverse forget_rows diverged from forward: fwd_128={fwd_128}, rev_128={rev_128}"
  );

  let seq_16 = measure_r10_b2_forget_chain_reads(462, 16, false, true);
  let seq_128 = measure_r10_b2_forget_chain_reads(463, 128, false, true);
  assert!(
    seq_128 <= 16 * seq_16,
    "forget_rows_by_sequence exceeded linear work bound: n=16 reads={seq_16}, n=128 reads={seq_128}"
  );

  let surv_16 = measure_r10_b2_survivor_chain_reads(464, 16);
  let surv_128 = measure_r10_b2_survivor_chain_reads(465, 128);
  assert!(
    surv_128 <= 16 * surv_16,
    "retire_unhealthy_survivors exceeded linear work bound: n=16 reads={surv_16}, n=128 reads={surv_128}"
  );
}

/// A-946 R10 STATE SUGGESTION 1 (`texts::retire_entry_rows` fail-closed decode parity): Do:
/// populate a healthy `seq=1` entry with both `T` and `I` rows, overwrite (a) `T` or (b) `I` with
/// truncated malformed bytes, and invoke `forget_rows`.
///
/// Expect: both malformed `T` and malformed `I` rows fail closed with `Err(StoreError::BadRow)`
/// matching `forget_text_table_by_sequence` and `forget_tool_table_by_sequence`.
#[test]
fn r10_state_s1_retire_entry_rows_refuses_malformed_text_and_tool_rows() {
  let tid = [0x42u8; 32];
  let entry = make_synth_entry(b"doc.txt", b"node-1", tid, None, [0x91u8; 32]);
  let path_hash = *blake3::hash(b"doc.txt").as_bytes();
  let mut entries_of =
    |_db: &mut dyn crate::store::RowStore, _repo: u128, _seq: u64| Ok(Vec::new());

  let mut bad_t = sim_rows_db(470);
  seed_sequences(&mut bad_t, &[(1, std::slice::from_ref(&entry))]);
  bad_t.put(&super::text_key(1, &tid), &[0xFF; 5]).unwrap();
  assert!(matches!(
    super::forget_rows(
      &mut bad_t,
      (1, 1),
      std::slice::from_ref(&entry),
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    ),
    Err(StoreError::BadRow)
  ));

  let mut bad_i = sim_rows_db(471);
  seed_sequences(&mut bad_i, &[(1, std::slice::from_ref(&entry))]);
  bad_i
    .put(&super::tool_key(1, &path_hash, b"node-1"), &[0xFF; 5])
    .unwrap();
  assert!(matches!(
    super::forget_rows(
      &mut bad_i,
      (1, 1),
      &[entry],
      super::SurvivorHealing::Immediate,
      &mut entries_of,
    ),
    Err(StoreError::BadRow)
  ));
}

/// Returns decoded `(text_id, TextRow)` for `I[1, blake3(path), tool_id]`.
fn get_tool_row(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  path: &[u8],
  tool_id: &[u8],
) -> Option<(crate::staging::Identity, TextRow)> {
  let path_hash = *blake3::hash(path).as_bytes();
  let mut val = Vec::new();
  if !rows
    .get(&super::tool_key(1, &path_hash, tool_id), &mut val)
    .unwrap()
  {
    return None;
  }
  Some(super::decode_tool_value(&val).unwrap())
}

/// Which shared-text tool promotion path [`measure_r11_s1_shared_text_tool_promotion`] exercises.
#[derive(Clone, Copy)]
enum R11ToolPromotionPath {
  ForgetRows,
  ForgetBySequence,
  HealDeletedPayloads,
}

/// Dispatches one of the three shared-text tool promotion paths against `rows`.
fn run_r11_tool_promotion_path(
  rows: &mut mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  path_kind: R11ToolPromotionPath,
  s1: &[TextEntry],
  p1: &[u8; 32],
  entries_of: &mut super::EntriesOf<'_>,
) {
  match path_kind {
    R11ToolPromotionPath::ForgetRows => {
      assert!(
        super::forget_rows(
          rows,
          (1, 1),
          s1,
          super::SurvivorHealing::Immediate,
          entries_of,
        )
        .unwrap()
        .rows_changed
          > 0
      );
    }
    R11ToolPromotionPath::ForgetBySequence => {
      assert!(
        super::forget_rows_by_sequence(
          rows,
          (1, 1),
          (4096, super::SurvivorHealing::Immediate),
          entries_of,
        )
        .unwrap()
        .rows_changed
          > 0
      );
    }
    R11ToolPromotionPath::HealDeletedPayloads => {
      super::heal_deleted_payloads(rows, std::slice::from_ref(p1), 4096, entries_of).unwrap();
    }
  }
}

/// Measures deterministic cache-disabled `ShardDb` `(pages_read, point_reads)` for promoting `n`
/// distinct `(path, tool_id)` entries sharing one `text` identity across `ForgetRows`,
/// `ForgetBySequence`, or `HealDeletedPayloads`.
fn measure_r11_s1_shared_text_tool_promotion(
  seed: u64,
  n: usize,
  path_kind: R11ToolPromotionPath,
) -> (u64, u64) {
  let mut rows = sim_rows_db_linear(seed);
  let shared_text = *blake3::hash(b"").as_bytes();
  let (p1, p2) = ([0x51u8; 32], [0x52u8; 32]);
  let mut s1 = Vec::with_capacity(n);
  let mut s2 = Vec::with_capacity(n);
  for idx in 0..n {
    let path = format!("pkg/mod_{idx:04}/__init__.py").into_bytes();
    let tid = format!("node-{idx:04}").into_bytes();
    s1.push(make_synth_entry(&path, &tid, shared_text, None, p1));
    s2.push(make_synth_entry(&path, &tid, shared_text, None, p2));
  }
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2)]);
  if matches!(path_kind, R11ToolPromotionPath::HealDeletedPayloads) {
    delete_payload_row(&mut rows, &p1);
  }
  rows.flush().unwrap();
  let seqs = [s1.clone(), s2.clone()];
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| {
    Ok(seqs[usize::try_from(seq - 1).unwrap()].clone())
  };
  let (_, _, before_io) = rows.stats();
  let before_points = engine_point_reads(&rows);
  run_r11_tool_promotion_path(&mut rows, path_kind, &s1, &p1, &mut entries_of);
  let (_, _, after_io) = rows.stats();
  let pages = after_io.pages_read.saturating_sub(before_io.pages_read);
  let points = engine_point_reads(&rows).saturating_sub(before_points);
  for ent in &s2 {
    let (tid, row) = get_tool_row(&mut rows, &ent.path, &ent.tool_id).unwrap();
    assert_eq!((tid, row.sequence), (shared_text, 2));
  }
  (pages, points)
}

/// Verifies exact live-`P`-over-dead-`P`, ascending dead-`P`, corrupt-keeper-skip, and
/// unmatched-row deletion/preservation semantics across `forget_rows`, `forget_rows_by_sequence`,
/// and `heal_deleted_payloads`.
fn assert_r11_s1_tool_promotion_tie_break_and_corrupt_parity(
  seed: u64,
  path_kind: R11ToolPromotionPath,
) {
  let mut rows = sim_rows_db(seed);
  let shared = [0xAAu8; 32];
  let (p1, p_dead2, p_dead3, p_live4) = ([0x11u8; 32], [0x22u8; 32], [0x33u8; 32], [0x44u8; 32]);
  let s1 = vec![
    make_synth_entry(b"p/live", b"t1", shared, None, p1),
    make_synth_entry(b"p/dead", b"t2", shared, None, p1),
    make_synth_entry(b"p/corrupt", b"t3", shared, None, p1),
  ];
  let s2 = vec![
    make_synth_entry(b"p/live", b"t1", shared, None, p_dead2),
    make_synth_entry(b"p/dead", b"t2", shared, None, p_dead2),
  ];
  let s3 = vec![
    make_synth_entry(b"p/dead", b"t2", shared, None, p_dead3),
    make_synth_entry(b"p/corrupt", b"t3", shared, None, p_live4),
  ];
  let s4 = vec![make_synth_entry(b"p/live", b"t1", shared, None, p_live4)];
  seed_sequences(&mut rows, &[(1, &s1), (2, &s2), (3, &s3), (4, &s4)]);
  delete_payload_row(&mut rows, &p_dead2);
  delete_payload_row(&mut rows, &p_dead3);
  let is_heal = matches!(path_kind, R11ToolPromotionPath::HealDeletedPayloads);
  if is_heal {
    delete_payload_row(&mut rows, &p1);
  }
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, seq: u64| match seq {
    1 => Ok(s1.clone()),
    2 => Ok(s2.clone()),
    3 => Err(StoreError::Log(crate::log::LogError::Corrupt(
      "corrupt keeper",
    ))),
    4 => Ok(s4.clone()),
    _ => Ok(Vec::new()),
  };
  run_r11_tool_promotion_path(&mut rows, path_kind, &s1, &p1, &mut entries_of);
  assert_eq!(
    get_tool_row(&mut rows, b"p/live", b"t1")
      .unwrap()
      .1
      .sequence,
    4
  );
  assert_eq!(
    get_tool_row(&mut rows, b"p/dead", b"t2")
      .unwrap()
      .1
      .sequence,
    if is_heal { 1 } else { 2 }
  );
  assert_eq!(
    get_tool_row(&mut rows, b"p/corrupt", b"t3").map(|(_, row)| row.sequence),
    is_heal.then_some(1)
  );
}

/// Verifies early-exit: promoting 1 retired `I` row when keeper #1 of 64 surviving keepers already
/// has a live `P` row invokes `entries_of` only for the first surviving keeper.
fn assert_r11_s1_tool_promotion_early_exits_on_first_live_keeper() {
  let mut rows = sim_rows_db_linear(499);
  let shared = [0xBBu8; 32];
  let payload = [0x66u8; 32];
  let entry = make_synth_entry(b"only.txt", b"node-only", shared, None, payload);
  let seqs: Vec<(u64, Vec<TextEntry>)> = (1..=65u64).map(|s| (s, vec![entry.clone()])).collect();
  for (seq, entries) in &seqs {
    seed_payload_row(&mut rows, &payload, entry.place.len);
    super::put_entries(&mut rows, &test_header(*seq), entries.clone(), (&[], None)).unwrap();
  }
  let mut calls = 0usize;
  let mut entries_of = |_db: &mut dyn crate::store::RowStore, _repo: u128, _seq: u64| {
    calls = calls.saturating_add(1);
    Ok(vec![entry.clone()])
  };
  super::forget_rows(
    &mut rows,
    (1, 1),
    std::slice::from_ref(&entry),
    super::SurvivorHealing::Immediate,
    &mut entries_of,
  )
  .unwrap();
  assert_eq!(
    get_tool_row(&mut rows, b"only.txt", b"node-only")
      .unwrap()
      .1
      .sequence,
    2
  );
  assert_eq!(calls, 1, "must stop reading keepers after first live match");
}

/// A-946 R11 STATE SUGGESTION 1 (`promote_retired_tool_rows` O(N) shared-text promotion): Do:
/// measure cache-disabled `ShardDb` `pages_read` and point reads across an 8x scale
/// (`n=64, 128, 256, 512`) of distinct `(path, tool_id)` entries sharing one `text` identity on
/// `forget_rows`, `forget_rows_by_sequence`, and `heal_deleted_payloads`, and verify exact
/// live-`P`-over-dead-`P` tie-break, corrupt-keeper skip, and early-exit behavior.
///
/// Expect: every 8x scale increase stays strictly linear (`pages(512) <= 12 * pages(64)` and
/// `reads(512) <= 12 * reads(64)`), tie-break semantics match across all three paths, and a
/// 1-tool group with 64 keepers reads only keeper #1.
#[test]
fn r11_state_s1_shared_text_tool_promotion_scales_linearly() {
  for (base_seed, kind, label) in [
    (510u64, R11ToolPromotionPath::ForgetRows, "forget_rows"),
    (
      520,
      R11ToolPromotionPath::ForgetBySequence,
      "forget_rows_by_sequence",
    ),
    (
      530,
      R11ToolPromotionPath::HealDeletedPayloads,
      "heal_deleted_payloads",
    ),
  ] {
    let (p64, r64) = measure_r11_s1_shared_text_tool_promotion(base_seed, 64, kind);
    let _ = measure_r11_s1_shared_text_tool_promotion(base_seed + 1, 128, kind);
    let _ = measure_r11_s1_shared_text_tool_promotion(base_seed + 2, 256, kind);
    let (p512, r512) = measure_r11_s1_shared_text_tool_promotion(base_seed + 3, 512, kind);
    assert!(
      p512 <= 12 * p64,
      "{label} exceeded linear page scaling over 8x shared-text input: n=64 pages={p64}, n=512 pages={p512}"
    );
    assert!(
      r512 <= 12 * r64,
      "{label} exceeded linear point-read scaling over 8x shared-text input: n=64 reads={r64}, n=512 reads={r512}"
    );
    assert_r11_s1_tool_promotion_tie_break_and_corrupt_parity(base_seed + 5, kind);
  }
  assert_r11_s1_tool_promotion_early_exits_on_first_live_keeper();
}

/// Wraps a real `ShardDb` as a [`crate::store::RowStore`] while counting `P`-row `get` lookups per
/// payload identity so cache tests prove O(1)-per-distinct-payload engine work without relying on
/// wall-clock timing.
struct CountingRows {
  db: mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>,
  p_gets: std::collections::HashMap<[u8; 32], usize>,
  total_gets: usize,
}

impl CountingRows {
  fn new(db: mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile>) -> Self {
    Self {
      db,
      p_gets: std::collections::HashMap::new(),
      total_gets: 0,
    }
  }

  fn gets_for(&self, payload: &[u8; 32]) -> usize {
    self.p_gets.get(payload).copied().unwrap_or(0)
  }
}

impl crate::store::RowStore for CountingRows {
  fn get(&mut self, key: &[u8], value: &mut Vec<u8>) -> Result<bool, mantle_engine::error::Error> {
    self.total_gets = self.total_gets.saturating_add(1);
    if key.first() == Some(&b'P')
      && let Some(id_bytes) = key.get(1..)
      && let Ok(id) = <[u8; 32]>::try_from(id_bytes)
    {
      *self.p_gets.entry(id).or_insert(0) += 1;
    }
    self.db.get(key, value)
  }

  fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), mantle_engine::error::Error> {
    self.db.put(key, value)
  }

  fn delete(&mut self, key: &[u8]) -> Result<(), mantle_engine::error::Error> {
    self.db.delete(key)
  }

  fn scan(
    &mut self,
    from: &[u8],
    end: Option<&[u8]>,
    limit: usize,
    out: &mut mantle_engine::rows::Rows,
    next: &mut Vec<u8>,
  ) -> Result<bool, mantle_engine::error::Error> {
    self.db.scan(from, end, limit, out, next)
  }

  fn payload_bounds_for(&self, _key: &[u8]) -> Option<(u64, u64)> {
    None
  }
}

/// Builds a `ShardDb<SimFile>` with a 64 KiB memtable for multi-hundred-entry `put_entries` tests.
fn sim_rows_db_medium(seed: u64) -> mantle_engine::shard_db::ShardDb<hyper_block::sim::SimFile> {
  let sim = hyper_block::sim::SimFile::new(
    hyper_block::buf::Alignment::BYTE,
    hyper_block::buf::Alignment::BYTE,
    seed,
  )
  .unwrap();
  mantle_engine::shard_db::ShardDb::create(
    sim,
    mantle_engine::store::Config {
      page_size: 4096,
      extent_pages: 32,
      max_extents: 256,
    },
    64 * 1024,
    mantle_engine::trunk::TrunkConfig {
      fanout: 4,
      leaf_entries: 64,
    },
  )
  .unwrap()
}

/// Runs `put_entries` with `count` fresh delta entries in `delta_payload` whose bases live across
/// `base_payloads` (cycled round-robin), returning the `CountingRows` lookup counts for landing 2.
fn run_alternating_delta_put_entries(
  seed: u64,
  base_payloads: &[[u8; 32]],
  delta_payload: [u8; 32],
  count: usize,
) -> CountingRows {
  let mut db = sim_rows_db_medium(seed);
  for payload in base_payloads {
    seed_payload_row(&mut db, payload, 1024);
  }
  seed_payload_row(&mut db, &delta_payload, 1024);
  let mut base_ids = Vec::with_capacity(count);
  let mut landing1 = Vec::with_capacity(count);
  for idx in 0..count {
    let text_id = *blake3::hash(format!("base-{idx}").as_bytes()).as_bytes();
    let path = format!("file-{idx}.txt").into_bytes();
    let tid = format!("node-old-{idx:04}").into_bytes();
    let payload = base_payloads[idx % base_payloads.len()];
    base_ids.push(text_id);
    landing1.push(make_synth_entry(&path, &tid, text_id, None, payload));
  }
  super::put_entries(&mut db, &test_header(1), landing1, (&[], None)).unwrap();

  let mut landing2 = Vec::with_capacity(count);
  for (idx, &base_id) in base_ids.iter().enumerate() {
    let text_id = *blake3::hash(format!("delta-{idx}").as_bytes()).as_bytes();
    let path = format!("file-{idx}.txt").into_bytes();
    let tid = format!("node-new-{idx:04}").into_bytes();
    landing2.push(make_synth_entry(
      &path,
      &tid,
      text_id,
      Some(base_id),
      delta_payload,
    ));
  }
  let mut counting = CountingRows::new(db);
  let outcome = super::put_entries(&mut counting, &test_header(2), landing2, (&[], None)).unwrap();
  assert!(outcome.watch.texts.is_empty());
  assert!(outcome.watch.text_payloads.is_empty());
  assert!(outcome.watch.tool_payloads.is_empty());
  counting
}

/// W10-A R1 Blocker #1 (`PayloadLenCache::landed_len` multi-payload caching): Do:
/// (1) land 1,000 fresh deltas in `P_new` referencing bases in `P_old` (2-payload alternation),
/// (2) land 60 fresh deltas in `P_c` referencing bases alternating between `P_a` and `P_b`
/// (3-payload alternation), and (3) query `PayloadLenCache::landed_len` directly across
/// alternating live and absent payloads.
///
/// Expect: every distinct payload identity is queried from `RowStore::get` at most once (`<= 1`),
/// never evicted on `rest` hits, and every live/absent length matches the seeded `P` rows.
#[test]
fn payload_len_cache_queries_each_distinct_payload_at_most_once_on_alternating_batches() {
  let (p_old, p_new) = ([0x11u8; 32], [0x22u8; 32]);
  let two_payload = run_alternating_delta_put_entries(777, &[p_old], p_new, 1_000);
  assert_eq!(
    two_payload.gets_for(&p_old),
    1,
    "2-payload batch must query P_old at most once (got {})",
    two_payload.gets_for(&p_old)
  );
  assert_eq!(
    two_payload.gets_for(&p_new),
    1,
    "2-payload batch must query P_new at most once (got {})",
    two_payload.gets_for(&p_new)
  );

  let (p_a, p_b, p_c) = ([0x31u8; 32], [0x32u8; 32], [0x33u8; 32]);
  let three_payload = run_alternating_delta_put_entries(778, &[p_a, p_b], p_c, 60);
  for (label, payload) in [("P_a", p_a), ("P_b", p_b), ("P_c", p_c)] {
    assert_eq!(
      three_payload.gets_for(&payload),
      1,
      "3-payload batch must query {label} once (got {})",
      three_payload.gets_for(&payload)
    );
  }

  let mut db = sim_rows_db(779);
  let p_absent = [0x99u8; 32];
  seed_payload_row(&mut db, &p_a, 111);
  seed_payload_row(&mut db, &p_b, 222);
  seed_payload_row(&mut db, &p_c, 333);
  let mut counting = CountingRows::new(db);
  let mut cache = super::PayloadLenCache::default();
  let mut scratch = Vec::new();
  let probes = [
    (p_a, Some(111)),
    (p_b, Some(222)),
    (p_a, Some(111)),
    (p_b, Some(222)),
    (p_c, Some(333)),
    (p_absent, None),
    (p_a, Some(111)),
    (p_absent, None),
    (p_c, Some(333)),
    (p_b, Some(222)),
  ];
  for (payload, expected) in probes {
    let got = cache
      .landed_len(&mut counting, &payload, &mut scratch)
      .unwrap();
    assert_eq!(got, expected);
  }
  for payload in [p_a, p_b, p_c, p_absent] {
    assert_eq!(counting.gets_for(&payload), 1);
  }
}

/// W10-A R1 P4 (`PutKeyBuffers` with `max_tool_id_len == 0`): Do: run `put_entries` on a Git/SVN
/// style batch where every entry has an empty `tool_id` across repeated and empty paths.
///
/// Expect: `T`, `H`, and `K` rows are written cleanly for every entry with zero `I` rows created.
#[test]
fn put_entries_with_empty_tool_ids_writes_t_h_k_rows_without_tool_index() {
  let mut rows = sim_rows_db(780);
  let payload = [0x55u8; 32];
  seed_payload_row(&mut rows, &payload, 1024);
  let (t1, t2, t3) = ([0x61u8; 32], [0x62u8; 32], [0x63u8; 32]);
  let entries = vec![
    make_synth_entry(b"src/lib.rs", b"", t1, None, payload),
    make_synth_entry(b"src/lib.rs", b"", t2, Some(t1), payload),
    make_synth_entry(b"", b"", t3, None, payload),
  ];
  let outcome = super::put_entries(&mut rows, &test_header(1), entries, (&[], None)).unwrap();
  assert!(outcome.watch.texts.is_empty());
  assert_eq!(get_text_row(&mut rows, &t1).unwrap().sequence, 1);
  assert_eq!(get_text_row(&mut rows, &t2).unwrap().base, Some(t1));
  assert_eq!(get_text_row(&mut rows, &t3).unwrap().sequence, 1);

  let mut page = mantle_engine::rows::Rows::new();
  let mut next = Vec::new();
  let _ = rows
    .scan(b"I", Some(b"J"), 16, &mut page, &mut next)
    .unwrap();
  assert!(page.is_empty(), "empty tool_ids must create zero I rows");
}

/// W11-C (`PutKeyBuffers` inline + overflow tool ids & `collect_fresh_put_watch` delta chains):
/// Do: run `put_entries` with (a) inline 20 B and 32 B tool ids and an overflow 48 B tool id,
/// (b) a linear delta chain `w -> d1 -> d2` plus a branching delta `w -> d3` (all healthy), and
/// (c) a delta whose base is missing (unhealthy), propagating to a child delta.
///
/// Expect: all three tool-id lengths round-trip via `I` rows (`texts_by_tools`), healthy linear
/// and branching deltas produce zero watch entries, and an unhealthy base plus its child both
/// appear in `outcome.watch.texts`.
#[test]
fn put_entries_handles_inline_and_overflow_tool_ids_and_tracks_delta_chain_health() {
  let mut rows = sim_rows_db(781);
  let payload = [0x77u8; 32];
  seed_payload_row(&mut rows, &payload, 4096);
  let (w, d1, d2, d3, missing_base, bad1, bad2) = (
    [0x11u8; 32],
    [0x12u8; 32],
    [0x13u8; 32],
    [0x14u8; 32],
    [0xEEu8; 32],
    [0x15u8; 32],
    [0x16u8; 32],
  );
  let short_tool = vec![0xAAu8; 20];
  let exact_tool = vec![0xBBu8; 32];
  let long_tool = vec![0xCCu8; 48];
  let entries = vec![
    make_synth_entry(b"a.py", &short_tool, w, None, payload),
    make_synth_entry(b"a.py", &exact_tool, d1, Some(w), payload),
    make_synth_entry(b"a.py", &long_tool, d2, Some(d1), payload),
    make_synth_entry(b"a.py", b"branch", d3, Some(w), payload),
    make_synth_entry(b"b.py", b"bad1", bad1, Some(missing_base), payload),
    make_synth_entry(b"b.py", b"bad2", bad2, Some(bad1), payload),
  ];
  let outcome = super::put_entries(&mut rows, &test_header(1), entries, (&[], None)).unwrap();
  assert!(
    !outcome.watch.texts.contains(&w)
      && !outcome.watch.texts.contains(&d1)
      && !outcome.watch.texts.contains(&d2)
      && !outcome.watch.texts.contains(&d3),
    "healthy linear and branching deltas must not enter watch"
  );
  assert!(
    outcome.watch.texts.contains(&bad1) && outcome.watch.texts.contains(&bad2),
    "unhealthy base and its child delta must both enter watch"
  );

  let mut scratch = Vec::new();
  let path_hash = *blake3::hash(b"a.py").as_bytes();
  for (tool_id, expected_text) in [
    (short_tool.as_slice(), w),
    (exact_tool.as_slice(), d1),
    (long_tool.as_slice(), d2),
    (b"branch".as_slice(), d3),
  ] {
    let key = super::tool_key(1, &path_hash, tool_id);
    assert!(
      rows.get(&key, &mut scratch).unwrap(),
      "I row missing for tool_id len {}",
      tool_id.len()
    );
    let (got_text, _) = super::decode_tool_value(&scratch).unwrap();
    assert_eq!(got_text, expected_text);
  }
}
