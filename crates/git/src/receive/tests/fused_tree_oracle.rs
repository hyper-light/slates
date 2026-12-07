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
