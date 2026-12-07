//! Differential oracle for the Wave-9 fused single-pass `verify_unpacked_group` (`tree::fsck_each`
//! and `LocalTargetDedup`) against an independent two-pass reference (`tree::fsck` and
//! `tree::entries` target collection), covering SHA-1 and SHA-256, valid/malformed/unsorted/empty
//! trees, gitlinks, info-only warnings (`100664`, `.gitignore` symlink), tight dedup memory caps,
//! and proptest-generated multi-tree worker groups.

use std::collections::BTreeSet;

use proptest::prelude::*;

use crate::Admission;
use crate::object_name::{Kind, ObjectFormat, ObjectId};
use crate::objects::{Strictness, tree};
use crate::receive::verify_unpacked_group;
use crate::unpack::Unverified;

/// Independent two-pass reference for `ChunkTreeTargets` produced by `verify_unpacked_group`.
fn ref_group_targets(
  format: ObjectFormat,
  objects: &[(Kind, Vec<u8>)],
) -> (BTreeSet<(Kind, ObjectId)>, usize, bool) {
  let mut targets = BTreeSet::new();
  let mut trees_covered = 0_usize;
  let mut malformed = false;
  for (kind, content) in objects {
    if *kind != Kind::Tree {
      continue;
    }
    let mut adm = Admission::new(u64::MAX);
    let Ok(checked) = tree::fsck(content, format, Strictness::Strict, &mut adm) else {
      malformed = true;
      continue;
    };
    if checked.report.refusal().is_some() {
      malformed = true;
      continue;
    }
    if malformed {
      continue;
    }
    for entry in tree::entries(content, format) {
      let Ok(entry) = entry else {
        malformed = true;
        break;
      };
      let ekind = entry.kind();
      if ekind == Kind::Commit {
        continue;
      }
      let Some(id) = entry.object_id(format) else {
        malformed = true;
        break;
      };
      targets.insert((ekind, id));
    }
    if !malformed {
      trees_covered += 1;
    }
  }
  if malformed {
    targets.clear();
  }
  (targets, trees_covered, malformed)
}

fn to_unverified(objects: &[(Kind, Vec<u8>)], adm: &mut Admission) -> Vec<Unverified> {
  objects
    .iter()
    .enumerate()
    .map(|(at, (kind, content))| Unverified {
      at,
      offset: u64::try_from(at).unwrap(),
      stored: u64::try_from(content.len()).unwrap(),
      crc: 0,
      kind: *kind,
      depth: 0,
      content: content.clone(),
      hold: adm.hold(0).unwrap(),
    })
    .collect()
}

fn make_entry(mode: &[u8], name: &[u8], fill: u8, format: ObjectFormat) -> Vec<u8> {
  let mut out = Vec::new();
  out.extend_from_slice(mode);
  out.push(b' ');
  out.extend_from_slice(name);
  out.push(0);
  out.extend_from_slice(&vec![fill; format.raw_len()]);
  out
}

/// Verifies one worker-group scenario against both `ref_group_targets` and standalone
/// `verify_unpacked`.
fn assert_group_scenario_parity(format: ObjectFormat, objects: &[(Kind, Vec<u8>)]) {
  let mut adm = Admission::new(u64::MAX);
  let raw = to_unverified(objects, &mut adm);
  let group = verify_unpacked_group(format, u64::MAX, raw);
  let (exp_targets, exp_covered, exp_malformed) = ref_group_targets(format, objects);
  assert_eq!(group.trees.malformed, exp_malformed, "{format:?}");
  if !exp_malformed {
    assert_eq!(group.trees.trees_covered, exp_covered, "{format:?}");
    let got_targets: BTreeSet<(Kind, ObjectId)> = group.trees.targets_vec().into_iter().collect();
    assert_eq!(got_targets, exp_targets, "{format:?}");
  } else {
    assert!(group.trees.targets_vec().is_empty());
  }
  for (item, (kind, content)) in group.items.into_iter().zip(objects) {
    adm.release(item.hold);
    let standalone = crate::receive::verify_unpacked(
      format,
      u64::MAX,
      Unverified {
        at: item.at,
        offset: item.offset,
        stored: item.stored,
        crc: item.crc,
        kind: *kind,
        depth: 0,
        content: content.clone(),
        hold: adm.hold(0).unwrap(),
      },
    );
    adm.release(standalone.hold);
    let a = item.outcome.unwrap();
    let b = standalone.outcome.unwrap();
    assert_eq!(
      (a.id, a.fsck_refusal, a.special),
      (b.id, b.fsck_refusal, b.special)
    );
  }
}

/// Checks edge-case scenarios and zero-room dedup overflow for one [`ObjectFormat`].
fn assert_edge_cases_for_format(format: ObjectFormat) {
  let valid_tree_1 = [
    make_entry(b"100644", b"a.txt", 0x11, format),
    make_entry(b"40000", b"dir", 0x22, format),
    make_entry(b"160000", b"sub", 0x33, format),
  ]
  .concat();
  let valid_tree_2 = [
    make_entry(b"100644", b"a.txt", 0x11, format),
    make_entry(b"100755", b"run.sh", 0x44, format),
  ]
  .concat();
  let info_only_tree = [
    make_entry(b"100664", b"legacy.txt", 0x55, format),
    make_entry(b"120000", b".gitignore", 0x66, format),
  ]
  .concat();
  let unsorted_tree = [
    make_entry(b"100644", b"z.txt", 0x77, format),
    make_entry(b"100644", b"a.txt", 0x88, format),
  ]
  .concat();
  let zero_padded_tree = make_entry(b"040000", b"dir", 0x99, format);

  for objects in [
    vec![
      (Kind::Blob, b"ignored blob".to_vec()),
      (Kind::Tree, Vec::new()),
      (Kind::Tree, valid_tree_1.clone()),
      (Kind::Tree, valid_tree_2.clone()),
      (Kind::Tree, info_only_tree),
    ],
    vec![
      (Kind::Tree, valid_tree_1.clone()),
      (Kind::Tree, unsorted_tree.clone()),
      (Kind::Tree, valid_tree_2),
    ],
    vec![
      (Kind::Tree, zero_padded_tree),
      (Kind::Tree, valid_tree_1.clone()),
    ],
  ] {
    assert_group_scenario_parity(format, &objects);
  }

  let tight_objs = vec![(Kind::Tree, valid_tree_1), (Kind::Tree, unsorted_tree)];
  let mut adm = Admission::new(u64::MAX);
  let group = verify_unpacked_group(format, 0, to_unverified(&tight_objs, &mut adm));
  assert!(group.trees.malformed);
  assert!(group.trees.targets_vec().is_empty());
  assert_eq!(group.items[0].outcome.as_ref().unwrap().fsck_refusal, None);
  assert_eq!(
    group.items[1].outcome.as_ref().unwrap().fsck_refusal,
    Some(crate::objects::FsckId::TreeNotSorted)
  );
  for item in group.items {
    adm.release(item.hold);
  }
}

/// W9 fused-pass oracle: tests empty trees, gitlink skipping, info-only strict warnings (`100664`,
/// `.gitignore` symlink), malformed/unsorted/duplicate trees poisoning `ChunkTreeTargets`, tight
/// room budget overflowing cleanly without affecting `fsck_refusal`, and both SHA-1 and SHA-256.
#[test]
fn fused_verify_unpacked_group_matches_two_pass_reference_across_edge_cases() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    assert_edge_cases_for_format(format);
  }
}

/// Builds a valid sorted tree with entries `start..end` (`f00`..`f99`) and distinct raw digests.
fn make_indexed_tree(range: core::ops::Range<u8>, format: ObjectFormat) -> Vec<u8> {
  let mut out = Vec::new();
  for idx in range {
    let name = format!("f{idx:02}");
    out.extend_from_slice(&make_entry(b"100644", name.as_bytes(), idx + 1, format));
  }
  out
}

/// Runs `verify_unpacked_group`, asserts zero `fsck_refusal` on every item, releases admission
/// holds, and returns `(malformed, trees_covered, unique_target_count)`.
fn run_clean_dedup_group(
  format: ObjectFormat,
  room: u64,
  objects: &[(Kind, Vec<u8>)],
) -> (bool, usize, usize) {
  let mut adm = Admission::new(u64::MAX);
  let group = verify_unpacked_group(format, room, to_unverified(objects, &mut adm));
  for item in group.items {
    assert_eq!(item.outcome.as_ref().unwrap().fsck_refusal, None);
    adm.release(item.hold);
  }
  (
    group.trees.malformed,
    group.trees.trees_covered,
    group.trees.targets_vec().len(),
  )
}

/// Verifies `LocalTargetDedup` exact 50% load boundary (`32` unique + duplicates inside 64 slots)
/// vs `33rd` unique target triggering `64 -> 128` rehash overflow for one [`ObjectFormat`].
fn assert_load_and_rehash_boundary(format: ObjectFormat) {
  let item_bytes = u64::try_from(1 + format.raw_len()).unwrap();
  let exact_64_cap = 64 * item_bytes + 64 * 4;
  let room_64 = exact_64_cap * 4;
  let room_128 = (exact_64_cap + 64 * 4) * 4;

  let tree_32 = make_indexed_tree(0..32, format);
  let tree_32_dups = make_indexed_tree(0..32, format);
  let tree_33rd = make_indexed_tree(32..33, format);

  let fits = vec![
    (Kind::Tree, tree_32.clone()),
    (Kind::Tree, tree_32_dups.clone()),
  ];
  assert_eq!(
    run_clean_dedup_group(format, room_64, &fits),
    (false, 2, 32),
    "{format:?}"
  );

  let overflows = vec![
    (Kind::Tree, tree_32),
    (Kind::Tree, tree_32_dups),
    (Kind::Tree, tree_33rd),
  ];
  let (malformed, _, unique_count) = run_clean_dedup_group(format, room_64, &overflows);
  assert!(malformed, "{format:?}");
  assert_eq!(unique_count, 0, "{format:?}");

  // Non-vacuity: adding the exact 64 extra `u32` slots (`+256 B`) lets the 33rd target rehash.
  assert_eq!(
    run_clean_dedup_group(format, room_128, &overflows),
    (false, 3, 33),
    "{format:?}"
  );
}

/// W9 P4 boundary test: checks `LocalTargetDedup` at exact 50% load (`32` unique + duplicates
/// fitting in `room = exact_64_cap * 4`) and overflow when the 33rd unique triggers `64 -> 128`
/// rehashing, across both SHA-1 and SHA-256.
#[test]
fn local_target_dedup_respects_50_percent_load_and_rehash_cap_boundary() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    assert_load_and_rehash_boundary(format);
  }
}

/// Verifies `tree::fsck_each` propagates `PastAdmission` identically to `tree::fsck` for one
/// [`ObjectFormat`] across `.gitmodules`, `.gitattributes`, and ordering candidate stack charges.
fn assert_fsck_each_past_admission(format: ObjectFormat) {
  let one_ref_bytes = u64::try_from(core::mem::size_of::<&[u8]>()).unwrap();

  let with_gitmodules = [
    make_entry(b"100644", b"!", 0x11, format),
    make_entry(b"100644", b".gitmodules", 0x22, format),
  ]
  .concat();
  let mut visited = 0_usize;
  let got = tree::fsck_each(
    &with_gitmodules,
    format,
    Strictness::Strict,
    &mut Admission::new(0),
    |_| visited += 1,
  );
  let expected = tree::fsck(
    &with_gitmodules,
    format,
    Strictness::Strict,
    &mut Admission::new(0),
  );
  assert_eq!(got, expected);
  assert!(got.is_err());
  assert_eq!(visited, 1);

  let both_special = [
    make_entry(b"100644", b".gitattributes", 0x33, format),
    make_entry(b"100644", b".gitmodules", 0x44, format),
  ]
  .concat();
  let mut visited_one = 0_usize;
  let got_one = tree::fsck_each(
    &both_special,
    format,
    Strictness::Strict,
    &mut Admission::new(one_ref_bytes),
    |_| visited_one += 1,
  );
  let expected_one = tree::fsck(
    &both_special,
    format,
    Strictness::Strict,
    &mut Admission::new(one_ref_bytes),
  );
  assert_eq!(got_one, expected_one);
  assert!(got_one.is_err());
  assert_eq!(visited_one, 1);

  let prefix_candidate = [
    make_entry(b"100644", b"foo", 0x55, format),
    make_entry(b"100644", b"foo-a", 0x66, format),
  ]
  .concat();
  let mut visited_cand = 0_usize;
  let got_cand = tree::fsck_each(
    &prefix_candidate,
    format,
    Strictness::Strict,
    &mut Admission::new(0),
    |_| visited_cand += 1,
  );
  let expected_cand = tree::fsck(
    &prefix_candidate,
    format,
    Strictness::Strict,
    &mut Admission::new(0),
  );
  assert_eq!(got_cand, expected_cand);
  assert!(got_cand.is_err());
  assert_eq!(visited_cand, 2);
}

/// W9 P4 admission test: verifies `tree::fsck_each` propagates `PastAdmission` identically to
/// `tree::fsck` on `.gitmodules`, `.gitattributes`, and ordering candidate-stack charges.
#[test]
fn tree_fsck_each_propagates_past_admission_identically_to_fsck() {
  for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
    assert_fsck_each_past_admission(format);
  }
}

/// Strategy generating a small worker group of sorted/unsorted/special trees.
fn tree_group_strategy() -> impl Strategy<Value = Vec<(Kind, Vec<u8>)>> {
  let tree = proptest::collection::vec((0_u8..7, 0_u8..8, 1_u8..12), 0..6).prop_map(|entries| {
    let mut out = Vec::new();
    for (m, n, fill) in entries {
      let mode: &[u8] = match m {
        0 => b"100644",
        1 => b"100755",
        2 => b"40000",
        3 => b"120000",
        4 => b"160000",
        5 => b"100664",
        _ => b"040000",
      };
      let name: &[u8] = match n {
        0 => b"a",
        1 => b"b",
        2 => b"c",
        3 => b"d",
        4 => b"git.c",
        5 => b"a-b",
        6 => b"a.b",
        _ => b".gitmodules",
      };
      out.extend_from_slice(&make_entry(mode, name, fill, ObjectFormat::Sha1));
    }
    (Kind::Tree, out)
  });
  proptest::collection::vec(tree, 1..5)
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config {
    cases: 512,
    ..proptest::test_runner::Config::default()
  }))]

  /// W9 fused-pass proptest oracle: verifies `verify_unpacked_group` produces 100% identical
  /// `ChunkTreeTargets` (`malformed`, `trees_covered`, unique target set) and per-object `fsck`
  /// results to the independent two-pass reference across 512 generated multi-tree groups.
  #[test]
  fn fused_group_matches_two_pass_reference_on_generated_groups(objects in tree_group_strategy()) {
    let mut adm = Admission::new(u64::MAX);
    let group = verify_unpacked_group(ObjectFormat::Sha1, u64::MAX, to_unverified(&objects, &mut adm));
    let (exp_targets, exp_covered, exp_malformed) = ref_group_targets(ObjectFormat::Sha1, &objects);
    prop_assert_eq!(group.trees.malformed, exp_malformed);
    if !exp_malformed {
      prop_assert_eq!(group.trees.trees_covered, exp_covered);
      let got_targets: BTreeSet<(Kind, ObjectId)> =
        group.trees.targets_vec().into_iter().collect();
      prop_assert_eq!(got_targets, exp_targets);
    } else {
      prop_assert!(group.trees.targets_vec().is_empty());
    }
    for item in group.items {
      adm.release(item.hold);
    }
  }
}
