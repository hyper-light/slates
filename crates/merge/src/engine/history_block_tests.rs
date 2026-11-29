//! A-728's tests (step S2 of A-723's content-once plan): a green's content history names a file's block where it holds
//! a value whole, so a changed file's bytes are held once; earlier versions still read back exactly; a small edit
//! re-anchors the history on the new block and owns only what it overwrote (A-793); and the running totals stay equal to
//! their recount.

use super::{Green, Increment, Outcome};
use crate::ops_doc::{Op, OpKind, OpsDoc};

/// An increment over `base` holding `ops` on one path, whose post-state is `post`.
fn increment(id: u8, base: u64, path: &str, ops: &[(OpKind, u64, u64)], post: &[u8]) -> Increment {
  let mut doc = OpsDoc::default();
  let path = doc.paths.intern(path);
  let mut src = 0u64;
  for (kind, at, len) in ops {
    let from = if matches!(kind, OpKind::Create | OpKind::Truncate) {
      u64::MAX
    } else {
      src
    };
    doc.ops.push(Op {
      kind: *kind,
      flags: 0,
      path,
      at: *at,
      len: *len,
      src: from,
    });
    if from != u64::MAX {
      src += len;
    }
  }
  let mut identity = [0u8; 32];
  identity[0] = id;
  Increment {
    id: identity,
    base,
    doc,
    post_state: post.to_vec(),
    evidence: Vec::new(),
    named: Default::default(),
  }
}

/// The history's running retention against its recount.
fn balanced(green: &Green) {
  assert_eq!(
    green.retained_bytes().history,
    green.history_bytes_recounted(),
    "the running history total drifted from its recount"
  );
}

/// Submits an overwrite of `bytes` at `at` over `previous` (the head's bytes) as version `version`, expecting it
/// accepted; the file's new bytes.
fn overwrite(
  green: &mut Green,
  version: u64,
  (at, bytes): (u64, &[u8]),
  previous: &[u8],
) -> Vec<u8> {
  let len = u64::try_from(bytes.len()).unwrap();
  let id = u8::try_from(version).unwrap();
  let outcome = green.submit(&increment(
    id,
    version - 1,
    "f",
    &[(OpKind::Overwrite, at, len)],
    bytes,
  ));
  assert_eq!(outcome, Outcome::Accepted { version });
  let mut next = previous.to_vec();
  let from = usize::try_from(at).unwrap();
  next[from..from + bytes.len()].copy_from_slice(bytes);
  next
}

/// Every `(version, bytes)` reads back exactly, and the running totals equal their recount.
fn reads_back(green: &Green, versions: &[(u64, &[u8])]) {
  for (version, bytes) in versions {
    assert_eq!(
      green.content_ref_at_bytes("f", *version).as_deref(),
      Some(*bytes),
      "version {version}"
    );
  }
  balanced(green);
}

/// Versions 1 and 2 of the test's file, `first` created and `second` replacing it whole. Expect both to name the file's
/// block (two values, `2 * len` bytes), the history to own no byte, and to retain the replaced version's block and its
/// one piece.
fn created_then_replaced_whole(green: &mut Green, first: &[u8], second: &[u8]) {
  let len = u64::try_from(first.len()).unwrap();
  let made = green.submit(&increment(
    1,
    0,
    "f",
    &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, len)],
    first,
  ));
  assert_eq!(made, Outcome::Accepted { version: 1 });
  overwrite(green, 2, (0, second), first);
  assert_eq!(green.history_blocks_named(), (2, 2 * len));
  assert_eq!(green.history_owned_bytes(), 0, "the history copied no byte");
  assert_eq!(
    green.retained_bytes().history,
    first.len() + crate::history::PIECE_BYTES,
    "the replaced version's block and its one piece"
  );
  reads_back(green, &[(1, first), (2, second)]);
}

/// A-728, A-793 (the shared path's non-vacuity counters). Do: create a 64 KiB file, replace it whole, overwrite 8 of
/// its bytes, overwrite 4 more, remove it, then fold the history to the head. Expect: the create and the whole replace
/// each name the file's block and the history owns no byte after them; the first overwrite re-anchors the history on
/// its new block and cuts the replaced block to the 8 bytes it overwrote, letting the block go; the second cuts the
/// next block to its 4; every version reads back exactly; the fold keeps the head; the running totals equal their
/// recount throughout.
#[test]
fn a_whole_value_names_the_files_block_and_the_history_owns_no_copy() {
  const LEN: usize = 64 * 1024;
  let first: Vec<u8> = (0..LEN).map(|n| u8::try_from(n % 251).unwrap()).collect();
  let second: Vec<u8> = (0..LEN)
    .map(|n| u8::try_from(n % 241).unwrap() ^ 0x5a)
    .collect();
  let mut green = Green::new();
  created_then_replaced_whole(&mut green, &first, &second);

  let third = overwrite(&mut green, 3, (100, b"ABCDEFGH"), &second);
  assert_eq!(
    green.history_blocks_named().0,
    2,
    "a re-anchor names no whole block beyond the new file's"
  );
  assert_eq!(
    green.history_reanchored(),
    (1, 1, 8),
    "re-anchored, the replaced block cut to the 8 bytes overwritten"
  );
  assert_eq!(green.history_owned_bytes(), 8);
  reads_back(&green, &[(1, &first), (2, &second), (3, &third)]);

  let fourth = overwrite(&mut green, 4, (200, b"WXYZ"), &third);
  assert_eq!(
    green.history_reanchored(),
    (2, 2, 12),
    "version 3's block cut to its 4 overwritten bytes"
  );
  assert_eq!(green.history_owned_bytes(), 12);
  reads_back(&green, &[(2, &second), (3, &third), (4, &fourth)]);

  removed_then_folded(&mut green, &fourth);
}

/// Removes the test's file as version 5 and folds the history to it. Expect the removal to keep version 4's block whole
/// (a removal keeps nothing of the value, and versions 2 to 4 read their kept runs from it), nothing re-anchored,
/// version 4 to read back, and the file to stay absent after the fold, the totals balanced.
fn removed_then_folded(green: &mut Green, fourth: &[u8]) {
  let mut unlink = increment(5, 4, "f", &[(OpKind::Unlink, 0, 0)], b"");
  unlink.doc.ops[0].src = u64::MAX;
  assert_eq!(green.submit(&unlink), Outcome::Accepted { version: 5 });
  assert_eq!(green.content_bytes("f"), None);
  assert_eq!(
    (green.history_reanchored(), green.history_owned_bytes()),
    ((2, 2, 12), 12),
    "a removal re-anchors nothing and copies nothing"
  );
  reads_back(green, &[(4, fourth)]);
  green.fold_history_before(5);
  assert_eq!(green.content_ref_at_bytes("f", 5).as_deref(), None);
  balanced(green);
}

/// A-803 (main 02:37, piece 3; w-fed-move's injection (b): the re-anchor walked every value of a changed path's history,
/// so a path's k-th change cost O(k) while a reader pinned the floor). Do: create a 16 KiB file, then overwrite 8 bytes
/// of it at a new offset in each of 300 versions, nothing folded. Expect: the last overwrite walks one value however
/// long the history is (today: every value, 300); every version reads back exactly; the history owns only the bytes the
/// overwrites replaced; the running totals equal their recount.
#[test]
fn a_length_preserving_change_walks_one_value_however_long_its_history() {
  const LEN: usize = 16 * 1024;
  const VERSIONS: u64 = 300;
  let first: Vec<u8> = (0..LEN).map(|n| u8::try_from(n % 251).unwrap()).collect();
  let mut green = Green::new();
  let len = u64::try_from(LEN).unwrap();
  let made = green.submit(&increment(
    1,
    0,
    "f",
    &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, len)],
    &first,
  ));
  assert_eq!(made, Outcome::Accepted { version: 1 });
  let mut versions = vec![first.clone()];
  let mut walked_last = 0;
  for version in 2..=VERSIONS + 1 {
    let at = (version * 50) % (len - 8);
    let bytes = [u8::try_from(version % 256).unwrap() ^ 0xa5; 8];
    let before = green.history_reanchored_values();
    let next = overwrite_long(&mut green, version, (at, &bytes), versions.last().unwrap());
    walked_last = green.history_reanchored_values() - before;
    versions.push(next);
  }
  assert_eq!(
    walked_last, 1,
    "the last overwrite walked {walked_last} values"
  );
  for (index, bytes) in versions.iter().enumerate() {
    let version = u64::try_from(index).unwrap() + 1;
    assert_eq!(
      green.content_ref_at_bytes("f", version).as_deref(),
      Some(bytes.as_slice()),
      "version {version}"
    );
  }
  assert_eq!(
    green.history_owned_bytes(),
    usize::try_from(VERSIONS).unwrap() * 8,
    "only the overwritten bytes"
  );
  balanced(&green);
}

/// [`overwrite`] for a version past 255: the increment's identity carries the version's two low bytes.
fn overwrite_long(
  green: &mut Green,
  version: u64,
  (at, bytes): (u64, &[u8]),
  previous: &[u8],
) -> Vec<u8> {
  let len = u64::try_from(bytes.len()).unwrap();
  let mut inc = increment(0, version - 1, "f", &[(OpKind::Overwrite, at, len)], bytes);
  inc.id[..8].copy_from_slice(&version.to_le_bytes());
  let outcome = green.submit(&inc);
  assert_eq!(outcome, Outcome::Accepted { version });
  let mut next = previous.to_vec();
  let from = usize::try_from(at).unwrap();
  next[from..from + bytes.len()].copy_from_slice(bytes);
  next
}

/// A generated step of [`the_layered_anchor_reads_as_the_full_reanchor_through_folds_and_checkpoints`]: a kind, a path,
/// an offset share, a length and a fill byte.
type Step = (u8, u8, u16, u8, u8);

/// One twin of the oracle: a green, and whether it takes only the full re-anchor.
struct Twin {
  green: Green,
  full: bool,
}

impl Twin {
  /// `call` on the green, under the full re-anchor where this twin takes it alone.
  fn run<R>(&mut self, call: impl FnOnce(&mut Green) -> R) -> R {
    crate::history::FULL_REANCHOR_ONLY.with(|full| full.set(self.full));
    let answer = call(&mut self.green);
    crate::history::FULL_REANCHOR_ONLY.with(|full| full.set(false));
    answer
  }
}

/// The increment of `step` over the model's head file `bytes` at `path`, as version `version`; the file after it.
fn step_increment(step: &Step, path: &str, version: u64, bytes: &[u8]) -> (Increment, Vec<u8>) {
  let (kind, _, share, len, fill) = *step;
  let file_len = bytes.len();
  let at = if file_len == 0 {
    0
  } else {
    usize::from(share) % (file_len + 1)
  };
  let len = usize::from(len % 24);
  let mut next = bytes.to_vec();
  let post = vec![fill; len];
  if kind % 5 == 4 {
    // A same-length replacement as an SDK edit composes it: a delete and an insert at one offset.
    let len = len.min(file_len - at);
    next[at..at + len].copy_from_slice(&post[..len]);
    let ops = [
      (OpKind::Delete, at as u64, len as u64),
      (OpKind::Insert, at as u64, len as u64),
    ];
    let mut inc = increment(0, version - 1, path, &ops, &post[..len]);
    inc.doc.ops[1].src = 0;
    inc.id[..8].copy_from_slice(&version.to_le_bytes());
    return (inc, next);
  }
  let (op, post): ((OpKind, u64, u64), Vec<u8>) = match kind % 4 {
    // Overwrites most often, as agents' edits and the load harness's are.
    0 | 1 => {
      let len = len.min(file_len - at);
      next[at..at + len].copy_from_slice(&post[..len]);
      (
        (OpKind::Overwrite, at as u64, len as u64),
        post[..len].to_vec(),
      )
    }
    2 => {
      next.splice(at..at, post.iter().copied());
      ((OpKind::Insert, at as u64, len as u64), post)
    }
    _ => {
      let len = len.min(file_len - at);
      next.drain(at..at + len);
      ((OpKind::Delete, at as u64, len as u64), Vec::new())
    }
  };
  let mut inc = increment(0, version - 1, path, &[op], &post);
  inc.id[..8].copy_from_slice(&version.to_le_bytes());
  (inc, next)
}

proptest::proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::prelude::ProptestConfig::default()))]

  /// A-803's oracle (main 02:37, piece 3: "today's reanchor, on generated histories, through folds and checkpoints").
  /// Do: create two files, then run generated histories of overwrites, inserts and deletes of either, folds of the
  /// history and checkpoints restored, on a green taking the layered anchor and a twin taking only today's full
  /// re-anchor. Expect: every outcome equal; after every step every file at every version the greens hold reads the
  /// same in both and as the model's; both greens' running totals equal their recount.
  #[test]
  fn the_layered_anchor_reads_as_the_full_reanchor_through_folds_and_checkpoints(
    steps in proptest::collection::vec(
      (proptest::prelude::any::<u8>(), 0u8..2, proptest::prelude::any::<u16>(), proptest::prelude::any::<u8>(), proptest::prelude::any::<u8>()),
      1..48,
    ),
  ) {
    let paths = ["f", "g"];
    let mut twins = [Twin { green: Green::new(), full: false }, Twin { green: Green::new(), full: true }];
    let mut model: Vec<Vec<Vec<u8>>> = vec![vec![Vec::new(), Vec::new()]];
    for (index, path) in paths.iter().enumerate() {
      let version = u64::try_from(index).unwrap() + 1;
      let bytes: Vec<u8> = (0..64u8).map(|n| n.wrapping_mul(7).wrapping_add(u8::try_from(index).unwrap())).collect();
      let inc = increment(u8::try_from(version).unwrap(), version - 1, path, &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, 64)], &bytes);
      for twin in &mut twins {
        proptest::prop_assert_eq!(twin.run(|green| green.submit(&inc)), Outcome::Accepted { version });
      }
      let mut files = model.last().unwrap().clone();
      files[index] = bytes;
      model.push(files);
    }
    let mut floor = 0u64;
    for step in &steps {
      let head = twins[0].green.head();
      match step.0 % 8 {
        // A fold to a version at most a few behind the head.
        6 => {
          let to = head.saturating_sub(u64::from(step.2 % 4)).max(floor);
          for twin in &mut twins {
            twin.run(|green| green.fold_history_before(to));
          }
          floor = to;
        }
        // A checkpoint at the head, restored: the history starts again there.
        7 => {
          for twin in &mut twins {
            let checkpoint = twin.green.checkpoint(head).unwrap();
            twin.green = Green::restore(crate::origin::Origin::default(), &checkpoint);
          }
          floor = head;
        }
        _ => {
          let which = usize::from(step.1);
          let version = head + 1;
          let files = model.last().unwrap().clone();
          let (inc, next) = step_increment(step, paths[which], version, &files[which]);
          let outcomes: Vec<Outcome> = twins.iter_mut().map(|twin| twin.run(|green| green.submit(&inc))).collect();
          proptest::prop_assert_eq!(&outcomes[0], &outcomes[1]);
          if matches!(outcomes[0], Outcome::Accepted { .. } | Outcome::Identical { .. }) {
            let mut files = files;
            files[which] = next;
            model.push(files);
          }
        }
      }
      let head = twins[0].green.head();
      proptest::prop_assert_eq!(head, twins[1].green.head());
      for version in floor..=head {
        let expected = &model[usize::try_from(version).unwrap()];
        for (which, path) in paths.iter().enumerate() {
          let layered = twins[0].green.content_ref_at_bytes(path, version).map(|bytes| bytes.into_owned());
          let full = twins[1].green.content_ref_at_bytes(path, version).map(|bytes| bytes.into_owned());
          proptest::prop_assert_eq!(&layered, &full, "{} at {}", path, version);
          let want = (!expected[which].is_empty() || version > u64::try_from(which).unwrap())
            .then(|| expected[which].clone());
          proptest::prop_assert_eq!(&layered, &want, "{} at {} against the model", path, version);
        }
      }
      for twin in &twins {
        proptest::prop_assert_eq!(twin.green.retained_bytes().history, twin.green.history_bytes_recounted());
      }
    }
    // Non-vacuity: the layered twin walked no more values than the full one (each walks one per change it takes).
    proptest::prop_assert!(
      twins[0].green.history_reanchored_values() <= twins[1].green.history_reanchored_values()
    );
  }
}

/// Submits a same-length replacement of `bytes` at `at`, composed as an SDK edit composes it (a delete and an insert at
/// one offset), as version `version`; the file's new bytes.
fn replace_long(
  green: &mut Green,
  version: u64,
  (at, bytes): (u64, &[u8]),
  previous: &[u8],
) -> Vec<u8> {
  let len = u64::try_from(bytes.len()).unwrap();
  let mut inc = increment(
    0,
    version - 1,
    "f",
    &[(OpKind::Delete, at, len), (OpKind::Insert, at, len)],
    bytes,
  );
  // The delete names no post-state bytes: the insert's are the increment's from its start.
  inc.doc.ops[1].src = 0;
  inc.id[..8].copy_from_slice(&version.to_le_bytes());
  assert_eq!(green.submit(&inc), Outcome::Accepted { version });
  let mut next = previous.to_vec();
  let from = usize::try_from(at).unwrap();
  next[from..from + bytes.len()].copy_from_slice(bytes);
  next
}

/// A-809's leftover (b') (main 04:11, measured: an SDK edit's same-length replacement walked 5,100 values a change at a
/// history of 5,000). Do: create a 16 KiB file, then replace 8 bytes of it in each of 300 versions as an SDK edit
/// composes it, a delete and an insert at one offset. Expect: the last replacement walks one value; every version reads
/// back; the history owns only the bytes replaced; the totals equal their recount.
#[test]
fn a_same_length_replacement_walks_one_value_however_long_its_history() {
  const LEN: usize = 16 * 1024;
  const VERSIONS: u64 = 300;
  let first: Vec<u8> = (0..LEN).map(|n| u8::try_from(n % 251).unwrap()).collect();
  let mut green = Green::new();
  let len = u64::try_from(LEN).unwrap();
  let made = green.submit(&increment(
    1,
    0,
    "f",
    &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, len)],
    &first,
  ));
  assert_eq!(made, Outcome::Accepted { version: 1 });
  let mut versions = vec![first.clone()];
  let mut walked_last = 0;
  for version in 2..=VERSIONS + 1 {
    let at = (version * 50) % (len - 8);
    let bytes = [u8::try_from(version % 256).unwrap() ^ 0x3c; 8];
    let before = green.history_reanchored_values();
    let next = replace_long(&mut green, version, (at, &bytes), versions.last().unwrap());
    walked_last = green.history_reanchored_values() - before;
    versions.push(next);
  }
  assert_eq!(
    walked_last, 1,
    "the last replacement walked {walked_last} values"
  );
  for (index, bytes) in versions.iter().enumerate() {
    let version = u64::try_from(index).unwrap() + 1;
    assert_eq!(
      green.content_ref_at_bytes("f", version).as_deref(),
      Some(bytes.as_slice()),
      "version {version}"
    );
  }
  assert_eq!(
    green.history_owned_bytes(),
    usize::try_from(VERSIONS).unwrap() * 8,
    "only the replaced bytes"
  );
  balanced(&green);
}

/// A-809's leftover (a) (main 04:11, measured: a read of version 1 took 5.7 µs after 10 overwrites of one range and
/// 191 µs after 10,000). Do: create a 16 KiB file, overwrite the same 64 bytes of it in each of 1,000 versions, then read
/// version 1 whole. Expect: the read examines a layer or two at that offset, not one a version (the lowest numbered at
/// or after its epoch gives every byte there), and reads back exactly; so does every 100th version.
#[test]
fn a_read_of_an_early_version_examines_one_layer_a_range_however_often_it_was_overwritten() {
  const LEN: usize = 16 * 1024;
  const VERSIONS: u64 = 1_000;
  let first: Vec<u8> = (0..LEN).map(|n| u8::try_from(n % 251).unwrap()).collect();
  let mut green = Green::new();
  let len = u64::try_from(LEN).unwrap();
  let made = green.submit(&increment(
    1,
    0,
    "f",
    &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, len)],
    &first,
  ));
  assert_eq!(made, Outcome::Accepted { version: 1 });
  let mut versions = vec![first.clone()];
  for version in 2..=VERSIONS + 1 {
    let bytes = [u8::try_from(version % 256).unwrap(); 64];
    let next = overwrite_long(
      &mut green,
      version,
      (4096, &bytes),
      versions.last().unwrap(),
    );
    versions.push(next);
  }
  let before = green.history_layers_examined();
  assert_eq!(
    green.content_ref_at_bytes("f", 1).as_deref(),
    Some(first.as_slice())
  );
  let examined = green.history_layers_examined() - before;
  assert!(
    examined <= 2,
    "reading version 1 examined {examined} layers"
  );
  for version in (1..=VERSIONS + 1).step_by(100) {
    let index = usize::try_from(version - 1).unwrap();
    assert_eq!(
      green.content_ref_at_bytes("f", version).as_deref(),
      Some(versions[index].as_slice()),
      "version {version}"
    );
  }
}

/// Asserts that every version in `range` (1-based) reads back equal to `versions[v - 1]`.
fn assert_versions_match(green: &Green, versions: &[Vec<u8>], range: impl Iterator<Item = u64>) {
  for version in range {
    let index = usize::try_from(version - 1).unwrap();
    assert_eq!(
      green.content_ref_at_bytes("f", version).as_deref(),
      Some(versions[index].as_slice()),
      "version {version}"
    );
  }
}

/// Applies one alternating overwrite or insert step on `"f"` and returns `(walked, next_bytes)`.
fn apply_alternating_step(green: &mut Green, step: u64, prev: &[u8]) -> (u64, Vec<u8>) {
  let version = step + 2;
  let at = (step * 97) % u64::try_from(prev.len() - 64).unwrap();
  let payload = [u8::try_from(version % 251).unwrap(); 64];
  let kind = if step.is_multiple_of(2) {
    OpKind::Overwrite
  } else {
    OpKind::Insert
  };
  let mut inc = increment(0, version - 1, "f", &[(kind, at, 64)], &payload);
  inc.id[..8].copy_from_slice(&version.to_le_bytes());
  let before_walked = green.history_reanchored_values();
  let before_charge = green.retention_charge();
  let reserved = green
    .history_reservation(&inc)
    .saturating_add(green.changes_reservation(&inc));
  assert_eq!(green.submit(&inc), Outcome::Accepted { version });
  let growth = green.retention_charge().saturating_sub(before_charge);
  assert!(
    growth <= reserved,
    "step {step} (version {version}, {kind:?}): growth {growth} > reserved {reserved}"
  );
  let walked = green.history_reanchored_values() - before_walked;
  let mut next = prev.to_vec();
  let pos = usize::try_from(at).unwrap();
  if kind == OpKind::Overwrite {
    next[pos..pos + 64].copy_from_slice(&payload);
  } else {
    next.splice(pos..pos, payload);
  }
  (walked, next)
}

/// A-818 piece 2b (non-vacuity for `PieceTrees` + `BytePlaces` in `history.rs`). Do: create a 16 KiB
/// file and submit 300 alternating overwrites and inserts with nothing folded, then verify every version
/// reads back byte-exact, fold partway and verify remaining versions + balanced accounting, then fold
/// to head and verify the tree collapses back cleanly. Expect: `walked_last == 1` (never 300).
#[test]
fn alternating_overwrites_and_inserts_walk_one_value_and_balance_through_folds() {
  const LEN: usize = 16 * 1024;
  const VERSIONS: u64 = 300;
  let first: Vec<u8> = (0..LEN).map(|n| u8::try_from(n % 251).unwrap()).collect();
  let mut green = Green::new();
  let len = u64::try_from(LEN).unwrap();
  let made = green.submit(&increment(
    1,
    0,
    "f",
    &[(OpKind::Create, 0, 0), (OpKind::Insert, 0, len)],
    &first,
  ));
  assert_eq!(made, Outcome::Accepted { version: 1 });
  let mut versions = vec![first];
  let mut walked_last = 0;
  for step in 0..VERSIONS {
    let (walked, next) = apply_alternating_step(&mut green, step, versions.last().unwrap());
    walked_last = walked;
    versions.push(next);
  }
  assert_eq!(
    walked_last, 1,
    "offset-shifting alternating edits must walk 1 value via PathTree, walked {walked_last}"
  );
  balanced(&green);
  assert_versions_match(&green, &versions, 1..=VERSIONS + 1);
  // Partial fold retires dead stored chunks while keeping versions >= 150 readable and balanced.
  green.fold_history_before(150);
  balanced(&green);
  assert_versions_match(&green, &versions, (150..=VERSIONS + 1).step_by(25));
  // Folding to head collapses the lone tree-backed latest value back to a single named block.
  let head = green.head();
  green.fold_history_before(head);
  balanced(&green);
  assert_versions_match(&green, &versions, std::iter::once(head));
  assert_eq!(green.history_owned_bytes(), 0);
}

/// Builds a single-op increment on `"note"` with unique version-keyed identity.
fn note_edit(head: u64, kind: OpKind, pos: usize, payload: &[u8], width: usize) -> Increment {
  let mut doc = OpsDoc::default();
  let path = doc.paths.intern("note");
  if head == 0 {
    doc.ops.push(Op {
      kind: OpKind::Create,
      flags: 0,
      path,
      at: 0,
      len: 0,
      src: u64::MAX,
    });
  }
  doc.ops.push(Op {
    kind,
    flags: 0,
    path,
    at: u64::try_from(pos).unwrap(),
    len: u64::try_from(width).unwrap(),
    src: if kind == OpKind::Delete { u64::MAX } else { 0 },
  });
  let mut id = [0u8; 32];
  id[..8].copy_from_slice(&(head + 1).to_le_bytes());
  Increment {
    base: head,
    id,
    doc,
    post_state: payload.to_vec(),
    evidence: Vec::new(),
    named: Default::default(),
  }
}

/// Checks published charge invariance, per-step `staging_bound`, and readback invariance.
fn assert_staging_invariants(
  green: &Green,
  progress: &super::Staging,
  (before, reserved): (usize, u64),
  expected: &[Vec<u8>],
) {
  let staged_now = green.staging_bytes(progress);
  assert!(
    staged_now <= reserved,
    "staging_bytes {staged_now} exceeded staging_bound {reserved}"
  );
  assert_eq!(green.retention_charge(), before);
  assert_note_versions(green, expected);
}

/// Steps `progress` until staged, checking published charge, per-step `staging_bound`, and
/// readback invariance after every step.
fn step_until_staged(
  green: &mut Green,
  progress: &mut super::Staging,
  (before, reserved): (usize, u64),
  expected: &[Vec<u8>],
) {
  use super::StagingStep;
  let mut finished = false;
  for _ in 0..500 {
    let status = green.staging_step(progress, &mut || true);
    assert_staging_invariants(green, progress, (before, reserved), expected);
    if matches!(status, StagingStep::Staged) {
      finished = true;
      break;
    }
    assert!(matches!(status, StagingStep::More));
  }
  assert!(finished, "staging did not finish");
}

/// Runs one staged attempt (`abandon` or publish) on `green`, asserting published charge invariance
/// and per-step `staging_bytes <= staging_bound`.
fn run_staged(green: &mut Green, inc: &Increment, expected: &[Vec<u8>], abandon: bool) {
  use super::Judgment;
  let before = green.retention_charge();
  let reserved = green.staging_bound(inc);
  let Judgment::Accepted(held) = green.judge(inc) else {
    panic!("expected accepted verdict");
  };
  let mut progress = green.begin_staging(held);
  step_until_staged(green, &mut progress, (before, reserved), expected);
  if abandon {
    green.abandon_staging(progress);
    assert_eq!(green.retention_charge(), before);
    balanced(green);
  } else {
    assert_eq!(green.publish(progress).map(|v| v.0), Some(inc.base + 1));
  }
}

/// A-818 piece 2b / R3 promotion crossover. Do: on a 1-version 256-byte file, apply a 3-byte
/// middle insert via both serial `submit` and staged `begin_staging`/`publish`. Expect: serial
/// stays on `Repr::Pieces` (below the derived `PathTree` break-even), retention growth stays
/// within `history_reservation + changes_reservation`, serial and staged growth match identically,
/// and both versions read back byte-exact with balanced accounting.
#[test]
fn short_history_insert_stays_within_reservation_and_matches_staged() {
  let initial_bytes: Vec<u8> = (0..=255u8).collect();
  let initial = note_edit(0, OpKind::Insert, 0, &initial_bytes, initial_bytes.len());
  let edit = note_edit(1, OpKind::Insert, 37, b"BBB", 3);
  let mut serial = Green::new();
  let mut staged = Green::new();
  for green in [&mut serial, &mut staged] {
    assert_eq!(green.submit(&initial), Outcome::Accepted { version: 1 });
  }
  let before = serial.retention_charge();
  let reserved = serial
    .history_reservation(&edit)
    .saturating_add(serial.changes_reservation(&edit));
  assert_eq!(serial.submit(&edit), Outcome::Accepted { version: 2 });
  let serial_growth = serial.retention_charge().saturating_sub(before);
  assert!(
    serial_growth <= reserved,
    "serial growth {serial_growth} exceeded reservation {reserved}"
  );
  run_staged(
    &mut staged,
    &edit,
    std::slice::from_ref(&initial_bytes),
    false,
  );
  let staged_growth = staged.retention_charge().saturating_sub(before);
  assert_eq!(
    staged_growth, serial_growth,
    "short history serial ({serial_growth}) and staged ({staged_growth}) growth must match"
  );
  balanced(&serial);
  balanced(&staged);
  let mut expected = initial_bytes.clone();
  expected.splice(37..37, *b"BBB");
  for (version, bytes) in [(1, &initial_bytes), (2, &expected)] {
    assert_eq!(
      &*serial
        .content_at("note", version)
        .unwrap()
        .into_bytes()
        .unwrap(),
      bytes.as_slice()
    );
    assert_eq!(
      &*staged
        .content_at("note", version)
        .unwrap()
        .into_bytes()
        .unwrap(),
      bytes.as_slice()
    );
  }
}

/// Deterministic `(kind, pos, width, payload)` edit for step `step` over `previous`.
fn mixed_step_spec(step: usize, previous: &[u8]) -> (OpKind, usize, usize, Vec<u8>) {
  if step == 0 {
    return (OpKind::Insert, 0, 256, (0..=255u8).collect());
  }
  let pos = (37 * step) % (previous.len() - 4);
  match step % 3 {
    1 => (
      OpKind::Insert,
      pos,
      3,
      vec![65 + u8::try_from(step).unwrap(); 3],
    ),
    2 => (
      OpKind::Overwrite,
      pos,
      2,
      vec![u8::try_from(step).unwrap(); 2],
    ),
    _ => (OpKind::Delete, pos, 1, Vec::new()),
  }
}

/// Applies `(kind, pos, width, payload)` to `previous` to form the expected reference bytes.
fn apply_note_model(
  previous: &[u8],
  kind: OpKind,
  pos: usize,
  width: usize,
  payload: &[u8],
) -> Vec<u8> {
  let mut next = previous.to_vec();
  match kind {
    OpKind::Insert => {
      next.splice(pos..pos, payload.iter().copied());
    }
    OpKind::Delete => {
      next.drain(pos..pos + width);
    }
    OpKind::Overwrite => next[pos..pos + width].copy_from_slice(payload),
    other => panic!("unexpected op kind in mixed schedule: {other:?}"),
  }
  next
}

/// Verifies every version `1..=expected.len()` of `"note"` matches `expected` byte-for-byte.
fn assert_note_versions(green: &Green, expected: &[Vec<u8>]) {
  for (idx, bytes) in expected.iter().enumerate() {
    let actual = green
      .content_at("note", u64::try_from(idx + 1).unwrap())
      .unwrap()
      .into_bytes()
      .unwrap();
    assert_eq!(&*actual, bytes.as_slice());
  }
}

/// Runs one 32-step mixed serial/staged schedule and checks `staging_bound`, balance, and readback.
fn run_mixed_schedule(schedule: &str) {
  let mut expected: Vec<Vec<u8>> = Vec::new();
  let mut green = Green::new();
  for step in 0..32usize {
    let previous = expected.last().map_or(&[][..], Vec::as_slice);
    let (kind, pos, width, payload) = mixed_step_spec(step, previous);
    let inc = note_edit(green.head(), kind, pos, &payload, width);
    let before = green.retention_charge();
    let reserved = green.staging_bound(&inc);
    if schedule.as_bytes()[step % schedule.len()] == b'p' {
      run_staged(&mut green, &inc, &expected, true);
      run_staged(&mut green, &inc, &expected, false);
    } else {
      assert_eq!(
        green.submit(&inc),
        Outcome::Accepted {
          version: u64::try_from(step + 1).unwrap(),
        }
      );
    }
    let next = apply_note_model(previous, kind, pos, width, &payload);
    expected.push(next);
    balanced(&green);
    let growth = u64::try_from(green.retention_charge().saturating_sub(before)).unwrap();
    assert!(
      growth <= reserved,
      "schedule {schedule} step {step} ({kind:?}): growth {growth} > staging_bound {reserved}"
    );
    assert_note_versions(&green, &expected);
    assert_eq!(
      green.history_repoint_refusals(),
      0,
      "schedule {schedule} step {step}: deferred repoints must never fail"
    );
  }
}

/// A-818 piece 2b reservation upper bound across mixed serial/staged schedules. Do: run all 10
/// serial/staged interleaving schedules (`spsp`, `sssppp`, `sspp`, `sspsp`, `ssppp`, `sps`, `sssp`,
/// `pssp`, `ps`, `p`) across 32 steps mixing inserts, overwrites, and deletes (crossing
/// `PROMOTE_MIN_VALUES` into `Repr::Tree` and back through staged commits). Expect: every step
/// stays within `staging_bound` (including per-step `staging_bytes`), stays balanced against
/// `history_bytes_recounted`, and reads every historical version byte-exact.
#[test]
fn mixed_serial_and_staged_schedules_stay_within_staging_bound() {
  const SCHEDULES: [&str; 10] = [
    "spsp", "sssppp", "sspp", "sspsp", "ssppp", "sps", "sssp", "pssp", "ps", "p",
  ];
  for schedule in SCHEDULES {
    run_mixed_schedule(schedule);
  }
}

/// Whole-file replacement mechanisms that leave a prior layered anchor (`A1`) behind a new anchor (`A2`).
#[derive(Clone, Copy, Debug)]
enum WholeReplace {
  OverwriteAll,
  UnlinkCreate,
  TruncateInsert,
}

/// One explicit `(kind, at, len, src)` operation tuple used to build and model test increments.
type RawOp = (OpKind, u64, u64, u64);

/// Builds an increment on `path` with explicit `RawOp` tuples and a version-keyed id.
fn keyed_ops_inc(base: u64, path: &str, ops: &[RawOp], post: &[u8]) -> Increment {
  let mut doc = OpsDoc::default();
  let interned = doc.paths.intern(path);
  for &(kind, at, len, src) in ops {
    doc.ops.push(Op {
      kind,
      flags: 0,
      path: interned,
      at,
      len,
      src,
    });
  }
  let mut id = [0u8; 32];
  id[..8].copy_from_slice(&(base + 1).to_le_bytes());
  id[8..16].copy_from_slice(&u64::try_from(post.len()).unwrap().to_le_bytes());
  Increment {
    base,
    id,
    doc,
    post_state: post.to_vec(),
    evidence: Vec::new(),
    named: Default::default(),
  }
}

/// Verifies every version `1..=expected.len()` of `"f"` matches `expected[v - 1]` (present or absent).
fn assert_optional_f_versions(green: &Green, expected: &[Option<Vec<u8>>]) {
  for (idx, want) in expected.iter().enumerate() {
    let version = u64::try_from(idx + 1).unwrap();
    let actual = green
      .content_ref_at_bytes("f", version)
      .map(|bytes| bytes.into_owned());
    assert_eq!(actual.as_ref(), want.as_ref(), "f at version {version}");
  }
}

/// Creates `"f"` with `file_len` bytes and applies `num_layers` single-byte layered overwrites on `A1`.
fn setup_layered_anchor_a1(
  green: &mut Green,
  file_len: usize,
  num_layers: usize,
) -> Vec<Option<Vec<u8>>> {
  let mut cur: Vec<u8> = (0..file_len)
    .map(|i| u8::try_from(i % 251).unwrap())
    .collect();
  let len_u64 = u64::try_from(file_len).unwrap();
  let init = keyed_ops_inc(
    0,
    "f",
    &[
      (OpKind::Create, 0, 0, u64::MAX),
      (OpKind::Insert, 0, len_u64, 0),
    ],
    &cur,
  );
  assert!(matches!(green.submit(&init), Outcome::Accepted { .. }));
  let mut expected = vec![Some(cur.clone())];
  for i in 0..num_layers {
    let pos = (i * 4) % (file_len - 2);
    let patch = cur[pos].wrapping_add(1);
    cur[pos] = patch;
    let inc = keyed_ops_inc(
      green.head(),
      "f",
      &[(OpKind::Overwrite, u64::try_from(pos).unwrap(), 1, 0)],
      &[patch],
    );
    assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
    expected.push(Some(cur.clone()));
  }
  expected
}

/// Submits `inc` and asserts it is accepted.
fn submit_accepted(green: &mut Green, inc: &Increment) {
  assert!(
    matches!(green.submit(inc), Outcome::Accepted { .. }),
    "expected Accepted verdict"
  );
}

/// Replaces `"f"` whole via `kind`, introducing an unrelated new anchor `A2`.
fn apply_whole_replace_a2(
  green: &mut Green,
  expected: &mut Vec<Option<Vec<u8>>>,
  kind: WholeReplace,
  replacement: Vec<u8>,
) {
  let len_u64 = u64::try_from(replacement.len()).unwrap();
  match kind {
    WholeReplace::OverwriteAll => {
      let inc = keyed_ops_inc(
        green.head(),
        "f",
        &[(OpKind::Overwrite, 0, len_u64, 0)],
        &replacement,
      );
      submit_accepted(green, &inc);
    }
    WholeReplace::UnlinkCreate => {
      let unlink = keyed_ops_inc(green.head(), "f", &[(OpKind::Unlink, 0, 0, u64::MAX)], &[]);
      submit_accepted(green, &unlink);
      expected.push(None);
      let recreate = keyed_ops_inc(
        green.head(),
        "f",
        &[
          (OpKind::Create, 0, 0, u64::MAX),
          (OpKind::Insert, 0, len_u64, 0),
        ],
        &replacement,
      );
      submit_accepted(green, &recreate);
    }
    WholeReplace::TruncateInsert => {
      let prev_len =
        u64::try_from(expected.last().and_then(Option::as_ref).unwrap().len()).unwrap();
      let inc = keyed_ops_inc(
        green.head(),
        "f",
        &[
          (OpKind::Truncate, 0, prev_len, u64::MAX),
          (OpKind::Insert, 0, len_u64, 0),
        ],
        &replacement,
      );
      submit_accepted(green, &inc);
    }
  }
  expected.push(Some(replacement));
}

/// Applies `count` single-byte layered overwrites on the current anchor `A2`.
fn apply_layered_overwrites_on_current(
  green: &mut Green,
  expected: &mut Vec<Option<Vec<u8>>>,
  count: usize,
) {
  let mut cur = expected.last().and_then(Option::as_ref).unwrap().clone();
  let file_len = cur.len();
  for i in 0..count {
    let pos = (i * 8) % (file_len - 2);
    let patch = cur[pos].wrapping_add(1);
    cur[pos] = patch;
    let inc = keyed_ops_inc(
      green.head(),
      "f",
      &[(OpKind::Overwrite, u64::try_from(pos).unwrap(), 1, 0)],
      &[patch],
    );
    assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
    expected.push(Some(cur.clone()));
  }
}

/// Checks multi-anchor `promote_and_step` after 40 `A1` layers, `kind` replace, and 12 `A2` layers.
fn check_multi_anchor_promote(kind: WholeReplace) {
  const FILE_LEN: usize = 1000;
  const A1_LAYERS: usize = 40;
  const A2_LAYERS: usize = 12;
  let mut green = Green::new();
  let mut expected = setup_layered_anchor_a1(&mut green, FILE_LEN, A1_LAYERS);
  let rep: Vec<u8> = (0..FILE_LEN)
    .map(|i| u8::try_from((i * 11 + 5) % 251).unwrap())
    .collect();
  apply_whole_replace_a2(&mut green, &mut expected, kind, rep);
  apply_layered_overwrites_on_current(&mut green, &mut expected, A2_LAYERS);
  let inc = keyed_ops_inc(green.head(), "f", &[(OpKind::Insert, 50, 1, 0)], &[0xCD]);
  let before = green.retention_charge();
  let reserved = green
    .history_reservation(&inc)
    .saturating_add(green.changes_reservation(&inc));
  assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
  let growth = green.retention_charge().saturating_sub(before);
  assert!(
    growth <= reserved,
    "{kind:?} promote growth {growth} > reserved {reserved}"
  );
  let whole_copies_cap = (A1_LAYERS + A2_LAYERS + 1) * FILE_LEN;
  assert!(
    green.retained_bytes().history <= whole_copies_cap,
    "{kind:?} history {} > cap {whole_copies_cap}",
    green.retained_bytes().history
  );
  let mut next = expected.last().and_then(Option::as_ref).unwrap().clone();
  next.insert(50, 0xCD);
  expected.push(Some(next));
  balanced(&green);
  assert_optional_f_versions(&green, &expected);
}

/// Checks multi-anchor serial `reanchor` on `A2` (with `a2_layers` layers below promotion threshold).
fn check_multi_anchor_serial_reanchor(kind: WholeReplace, a2_layers: usize) {
  const FILE_LEN: usize = 1000;
  const A1_LAYERS: usize = 40;
  let mut green = Green::new();
  let mut expected = setup_layered_anchor_a1(&mut green, FILE_LEN, A1_LAYERS);
  let rep: Vec<u8> = (0..FILE_LEN)
    .map(|i| u8::try_from((i * 7 + 3) % 251).unwrap())
    .collect();
  apply_whole_replace_a2(&mut green, &mut expected, kind, rep);
  apply_layered_overwrites_on_current(&mut green, &mut expected, a2_layers);
  let inc = keyed_ops_inc(green.head(), "f", &[(OpKind::Insert, 10, 1, 0)], &[0xAB]);
  let before = green.retention_charge();
  let reserved = green
    .history_reservation(&inc)
    .saturating_add(green.changes_reservation(&inc));
  assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
  let growth = green.retention_charge().saturating_sub(before);
  assert!(
    growth <= reserved,
    "{kind:?} serial reanchor (a2_layers={a2_layers}) growth {growth} > reserved {reserved}"
  );
  let mut next = expected.last().and_then(Option::as_ref).unwrap().clone();
  next.insert(10, 0xAB);
  expected.push(Some(next));
  balanced(&green);
  assert_optional_f_versions(&green, &expected);
}

/// Steps staged `inc` on `"f"` to publication, asserting `staging_bytes <= staging_bound` each step.
fn stage_and_publish_f(green: &mut Green, inc: &Increment) -> (u64, u64, u64) {
  use super::{Judgment, StagingStep};
  let before = green.retention_charge();
  let bound = green.staging_bound(inc);
  let Judgment::Accepted(held) = green.judge(inc) else {
    panic!("expected Accepted verdict");
  };
  let mut progress = green.begin_staging(held);
  let mut peak = 0u64;
  loop {
    let step = green.staging_step(&mut progress, &mut || true);
    let now = green.staging_bytes(&progress);
    assert!(now <= bound, "staging_bytes {now} > staging_bound {bound}");
    peak = peak.max(now);
    if matches!(step, StagingStep::Staged) {
      break;
    }
  }
  assert!(green.publish(progress).is_some());
  let growth = u64::try_from(green.retention_charge().saturating_sub(before)).unwrap();
  (growth, peak, bound)
}

/// Checks multi-anchor staged `reanchor` on `A2` (with `a2_layers` layers on `A2`).
fn check_multi_anchor_staged_reanchor(kind: WholeReplace, a2_layers: usize) {
  const FILE_LEN: usize = 1000;
  const A1_LAYERS: usize = 40;
  let mut green = Green::new();
  let mut expected = setup_layered_anchor_a1(&mut green, FILE_LEN, A1_LAYERS);
  let rep: Vec<u8> = (0..FILE_LEN)
    .map(|i| u8::try_from((i * 7 + 3) % 251).unwrap())
    .collect();
  apply_whole_replace_a2(&mut green, &mut expected, kind, rep);
  apply_layered_overwrites_on_current(&mut green, &mut expected, a2_layers);
  let inc = keyed_ops_inc(green.head(), "f", &[(OpKind::Insert, 10, 1, 0)], &[0xAB]);
  let (growth, peak, bound) = stage_and_publish_f(&mut green, &inc);
  assert!(
    growth <= bound && peak <= bound,
    "{kind:?} staged reanchor (a2_layers={a2_layers}) growth={growth} peak={peak} bound={bound}"
  );
  let mut next = expected.last().and_then(Option::as_ref).unwrap().clone();
  next.insert(10, 0xAB);
  expected.push(Some(next));
  balanced(&green);
  assert_optional_f_versions(&green, &expected);
}

/// Multi-anchor layered history regression (Round-2 blocker). Do: build 40 layered overwrites on
/// `A1`, replace `"f"` whole via each of `Overwrite(0..len)`, `Unlink`+`Create`, and
/// `Truncate(0)`+`Insert` to form `A2`, then drive (a) `promote_and_step` (12 `A2` overwrites +
/// `Insert`), (b) serial `reanchor` on `A2` (0 and 3 `A2` layers), and (c) staged `reanchor` on
/// `A2` (0 and 12 `A2` layers). Expect: unrelated `A1` values stay unflattened, every case obeys
/// `growth <= reserved`, `peak_staging <= staging_bound`, `total_history <= whole_copies_cap`,
/// balanced accounting, and byte-exact readback of all versions.
#[test]
fn multi_anchor_promote_and_reanchor_stay_within_bounds() {
  const KINDS: [WholeReplace; 3] = [
    WholeReplace::OverwriteAll,
    WholeReplace::UnlinkCreate,
    WholeReplace::TruncateInsert,
  ];
  for kind in KINDS {
    check_multi_anchor_promote(kind);
    check_multi_anchor_serial_reanchor(kind, 0);
    check_multi_anchor_serial_reanchor(kind, 3);
    check_multi_anchor_staged_reanchor(kind, 0);
    check_multi_anchor_staged_reanchor(kind, 12);
  }
}

/// Promotion edge case: earlier value whose bytes are 100% covered by `old_anchor` layers. Do: on
/// a 48-byte file, overwrite all 12 disjoint 4-byte slices (so version 1 retains zero bytes of
/// `old_anchor` once flattened), then trigger `promote_and_step` with an `Insert`. Expect:
/// version 1 compacts cleanly instead of leaking an oversized piece list, `growth <= reserved`,
/// balanced accounting, and byte-exact readback of every version.
#[test]
fn promote_compacts_earlier_value_fully_covered_by_layers() {
  const FILE_LEN: usize = 48;
  let mut green = Green::new();
  let mut cur: Vec<u8> = (0..FILE_LEN)
    .map(|i| u8::try_from(i + 1).unwrap())
    .collect();
  let init = keyed_ops_inc(
    0,
    "f",
    &[
      (OpKind::Create, 0, 0, u64::MAX),
      (OpKind::Insert, 0, u64::try_from(FILE_LEN).unwrap(), 0),
    ],
    &cur,
  );
  assert!(matches!(green.submit(&init), Outcome::Accepted { .. }));
  let mut expected = vec![Some(cur.clone())];
  for slice in 0..12usize {
    let at = slice * 4;
    let patch = [u8::try_from(100 + slice).unwrap(); 4];
    cur[at..at + 4].copy_from_slice(&patch);
    let inc = keyed_ops_inc(
      green.head(),
      "f",
      &[(OpKind::Overwrite, u64::try_from(at).unwrap(), 4, 0)],
      &patch,
    );
    assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
    expected.push(Some(cur.clone()));
  }
  let inc = keyed_ops_inc(green.head(), "f", &[(OpKind::Insert, 5, 1, 0)], &[0xEE]);
  let before = green.retention_charge();
  let reserved = green
    .history_reservation(&inc)
    .saturating_add(green.changes_reservation(&inc));
  assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
  let growth = green.retention_charge().saturating_sub(before);
  assert!(
    growth <= reserved,
    "growth {growth} exceeded reserved {reserved}"
  );
  cur.insert(5, 0xEE);
  expected.push(Some(cur));
  balanced(&green);
  assert_optional_f_versions(&green, &expected);
}

/// Applies one sorted base-coordinate op to `out`, advancing `pos`.
fn apply_one_sorted_op(
  (previous, post): (&[u8], &[u8]),
  (kind, at, len, src): RawOp,
  pos: &mut usize,
  out: &mut Vec<u8>,
) {
  let at_u = usize::try_from(at).unwrap();
  let len_u = usize::try_from(len).unwrap();
  if at_u > *pos {
    let end = at_u.min(previous.len());
    out.extend_from_slice(previous.get(*pos..end).unwrap_or_default());
    *pos = at_u;
  }
  match kind {
    OpKind::Delete => *pos = pos.saturating_add(len_u),
    OpKind::Truncate => *pos = previous.len(),
    OpKind::Overwrite => {
      let s = usize::try_from(src).unwrap();
      out.extend_from_slice(&post[s..s + len_u]);
      *pos = pos.saturating_add(len_u);
    }
    OpKind::Insert => {
      let s = usize::try_from(src).unwrap();
      out.extend_from_slice(&post[s..s + len_u]);
    }
    OpKind::Create => {}
    other => panic!("unexpected op kind in multi-op model: {other:?}"),
  }
}

/// Independent reference applier for sorted base-coordinate ops (`Insert`, `Overwrite`, `Delete`,
/// `Truncate`), used as the oracle for multi-op `Repr::Tree` reservation tests.
fn apply_sorted_ops_model(previous: &[u8], ops: &[RawOp], post: &[u8]) -> Vec<u8> {
  let mut out = Vec::new();
  let mut pos = 0usize;
  for &op in ops {
    apply_one_sorted_op((previous, post), op, &mut pos, &mut out);
  }
  if pos < previous.len() {
    out.extend_from_slice(&previous[pos..]);
  }
  out
}

/// Deterministic 2–5 op increment mixing `Insert`, `Overwrite`, `Delete`, and `Truncate` on `"note"`.
fn multi_op_note_step(step: usize, previous: &[u8]) -> (Vec<RawOp>, Vec<u8>) {
  if step == 0 {
    let initial: Vec<u8> = (0..512usize)
      .map(|i| u8::try_from((i * 13 + 7) % 251).unwrap())
      .collect();
    return (
      vec![
        (OpKind::Create, 0, 0, u64::MAX),
        (OpKind::Insert, 0, 512, 0),
      ],
      initial,
    );
  }
  let fill = u8::try_from((step * 17 + 33) % 251).unwrap();
  let len_u64 = u64::try_from(previous.len()).unwrap();
  if step == 19 {
    let rep: Vec<u8> = (0..320usize)
      .map(|i| u8::try_from((i * 19 + step) % 251).unwrap())
      .collect();
    return (
      vec![
        (OpKind::Truncate, 0, len_u64, u64::MAX),
        (OpKind::Insert, 0, 320, 0),
      ],
      rep,
    );
  }
  match step % 4 {
    0 => (
      vec![(OpKind::Overwrite, 10, 4, 0), (OpKind::Insert, 40, 8, 4)],
      vec![fill; 12],
    ),
    1 => (
      vec![
        (OpKind::Insert, 8, 6, 0),
        (OpKind::Overwrite, 30, 5, 6),
        (OpKind::Delete, 60, 4, u64::MAX),
      ],
      vec![fill; 11],
    ),
    2 => (
      vec![
        (OpKind::Overwrite, 4, 3, 0),
        (OpKind::Insert, 20, 12, 3),
        (OpKind::Delete, 48, 4, u64::MAX),
        (OpKind::Truncate, len_u64 - 8, 8, u64::MAX),
      ],
      vec![fill; 15],
    ),
    _ => (
      vec![
        (OpKind::Insert, 0, 6, 0),
        (OpKind::Delete, 16, 4, u64::MAX),
        (OpKind::Overwrite, 32, 6, 6),
        (OpKind::Insert, 52, 8, 12),
        (OpKind::Truncate, len_u64 - 6, 6, u64::MAX),
      ],
      vec![fill; 20],
    ),
  }
}

/// Submits or stages+publishes (after testing abandon) one multi-op step on `"note"`.
fn submit_or_stage_note_step(
  green: &mut Green,
  inc: &Increment,
  expected: &[Vec<u8>],
  staged: bool,
  version: u64,
) {
  if staged {
    run_staged(green, inc, expected, true);
    run_staged(green, inc, expected, false);
  } else {
    assert_eq!(green.submit(inc), Outcome::Accepted { version });
  }
}

/// Runs a 28-step multi-op + `Truncate` schedule checking reservations, staging bounds, and readback.
fn run_multi_op_tree_schedule(schedule: &str) {
  let mut expected: Vec<Vec<u8>> = Vec::new();
  let mut green = Green::new();
  for step in 0..28usize {
    let previous = expected.last().map_or(&[][..], Vec::as_slice);
    let (ops, post) = multi_op_note_step(step, previous);
    let inc = keyed_ops_inc(green.head(), "note", &ops, &post);
    let before = green.retention_charge();
    let reserved = green.staging_bound(&inc);
    let staged = schedule.as_bytes()[step % schedule.len()] == b'p';
    let version = u64::try_from(step + 1).unwrap();
    submit_or_stage_note_step(&mut green, &inc, &expected, staged, version);
    let next = apply_sorted_ops_model(previous, &ops, &post);
    expected.push(next);
    balanced(&green);
    let growth = u64::try_from(green.retention_charge().saturating_sub(before)).unwrap();
    assert!(
      growth <= reserved,
      "multi-op schedule {schedule} step {step}: growth {growth} > reserved {reserved}"
    );
    assert_note_versions(&green, &expected);
    assert_eq!(
      green.history_repoint_refusals(),
      0,
      "multi-op schedule {schedule} step {step}: deferred repoints must never fail"
    );
  }
}

/// A-818 piece 2b multi-op + `Truncate` reservation bound on `Repr::Tree`. Do: drive 28 multi-op
/// increments (2–5 ops per increment mixing `Insert`, `Overwrite`, `Delete`, partial `Truncate`,
/// and whole `Truncate(0)`+`Insert`) across promotion into `Repr::Tree` under serial and mixed
/// serial/staged schedules (`s`, `spsp`, `sssppp`). Expect: every step obeys `growth <= reserved`
/// and per-step `staging_bytes <= staging_bound`, stays balanced, and reads every historical
/// version byte-exact.
#[test]
fn multi_op_and_truncate_tree_schedules_stay_within_reservation_bound() {
  for schedule in ["s", "spsp", "sssppp"] {
    run_multi_op_tree_schedule(schedule);
  }
}
