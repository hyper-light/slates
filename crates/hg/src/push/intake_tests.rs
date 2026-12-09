//! Tests of the sliced intake (A-720) against the whole verification and keeping it replaces: the same fork row for
//! row, the same revisions passed over, a step's working set bounded by one revision's texts, and a refusal leaving
//! nothing held.

use std::borrow::Cow;

use slates_vcs::ContentStore;

use super::{Intake, Intaken, KeptText, PushSegment, Refused, Stepped};
use crate::bundle2::Bundle2;
use crate::fixtures::CG03;
use crate::index::{HgIndex, Log};
use crate::push::commit::{Unindexed, fork_with};
use crate::push::verify::{Held, Unverified, Verified, verify};
use crate::push::{ChangegroupPart, read};
use crate::{Admission, Node};

/// The window the tests' stores are made with: room for a few rows a table, as the import's tests make theirs.
const WINDOW: usize = 1 << 12;

/// Room enough for anything a test holds.
fn room() -> Admission {
  Admission::new(u64::MAX)
}

fn store() -> ContentStore {
  ContentStore::new(1 << 24, WINDOW).unwrap()
}

/// Nothing held: an empty repository.
struct Nothing;

impl Held for Nothing {
  /// Texts in memory: no content store holds their bytes, so a push names no file for them.
  fn stores_bytes(&self) -> bool {
    false
  }

  fn changeset_text(&self, _node: &Node) -> Option<Cow<'_, [u8]>> {
    None
  }

  fn manifest_text(&self, _node: &Node) -> Option<Cow<'_, [u8]>> {
    None
  }

  fn file_text(&self, _path: &[u8], _node: &Node) -> Option<Cow<'_, [u8]>> {
    None
  }
}

/// The changegroup part of stock 7.2's bundle.
fn stock() -> ChangegroupPart {
  let bundle = Bundle2::decode(CG03, &mut room()).unwrap();
  let unbundle = read(&bundle, &mut room()).unwrap();
  unbundle.changegroup().unwrap().1.clone()
}

/// Every unit of `part` taken into a fork of `index`, a step at a time, each within `admission`: the fork and what was
/// brought, and the steps taken.
fn intake(
  part: &ChangegroupPart,
  index: &mut HgIndex,
  store: &mut ContentStore,
  admission: &mut Admission,
) -> Result<(HgIndex, Intaken, u64), Refused> {
  let mut intake = Intake::begin((part.version, &part.payload), index, store, admission)?;
  let mut steps = 0_u64;
  loop {
    steps += 1;
    match intake.step(&part.payload, store, admission) {
      // A test keeps no changeset store: the fork's own texts stand in for it.
      Ok(Stepped::Store) => intake.answer_from_fork(store),
      Ok(stepped) if more(&stepped) => {}
      Ok(_) => break,
      Err(refused) => {
        intake.abandon(store).map_err(Unindexed::Fork)?;
        return Err(refused);
      }
    }
  }
  let (fork, intaken) = finished(intake);
  Ok((fork, intaken, steps))
}

/// Whether a whole changegroup's intake steps again: more to take, or done. It never wants a range of a payload it holds
/// whole.
fn more(stepped: &Stepped) -> bool {
  match stepped {
    Stepped::More => true,
    Stepped::Done => false,
    Stepped::Wanted(range) => panic!("a whole changegroup wanted {range:?}"),
    Stepped::Store => panic!("a base asked of the store where none is kept"),
  }
}

/// A done intake's fork and what it brought.
fn finished(intake: Intake) -> (HgIndex, Intaken) {
  intake.finish().ok().unwrap()
}

/// An index's rows, each key with its body.
fn rows(index: &mut HgIndex, store: &ContentStore) -> Vec<(Vec<u8>, Vec<u8>)> {
  index
    .rows()
    .iter(store)
    .map(|row| (row.key().to_vec(), row.body().to_vec()))
    .collect()
}

/// A-720 (oracle: the whole verification and keeping it replaces). Do: take stock 7.2's bundle into a fork of an empty
/// index through the intake, a step at a time, and keep it through `verify` and `fork_with` into a fork of another;
/// then take it again into a fork of the first fork. Expect: the two forks equal row for row; the intake's new
/// changesets the verification's, in order; at least one step per revision; and the second intake bringing nothing,
/// every revision passed over and every changeset listed as held, in the bundle's order.
#[test]
fn the_intake_keeps_what_verifying_then_keeping_keeps_a_revision_a_step() {
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let (mut fork, intaken, steps) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let verified = verify(&part, &Nothing, &mut room()).unwrap();
  let mut whole_index = HgIndex::new();
  let mut whole = fork_with(&mut whole_index, &mut store, &verified, &mut room()).unwrap();
  assert_eq!(rows(&mut fork, &store), rows(&mut whole, &store));
  check_brought(&intaken, &verified, steps);
  let (again, nothing, _) = intake(&part, &mut fork, &mut store, &mut room()).unwrap();
  assert_eq!(nothing.kept, 0);
  assert_eq!(nothing.passed_over, intaken.kept);
  assert_eq!(nothing.held_changesets, intaken.changesets);
  for index in [again, fork, whole, whole_index, index] {
    index.release(&mut store).unwrap();
  }
}

fn check_brought(intaken: &Intaken, verified: &Verified, steps: u64) {
  let nodes: Vec<Node> = verified
    .changesets
    .iter()
    .map(|arrived| arrived.node)
    .collect();
  assert_eq!(intaken.changesets, nodes);
  let total = verified.changesets.len()
    + verified.manifests.len()
    + verified
      .files
      .iter()
      .map(|(_, revisions)| revisions.len())
      .sum::<usize>();
  assert_eq!(intaken.kept, u64::try_from(total).unwrap());
  assert!(
    steps >= intaken.kept,
    "{steps} steps for {} revisions",
    intaken.kept
  );
}

/// A-720 (the working set). Do: find the least admission the whole verification takes stock 7.2's bundle within, and the
/// least the intake does. Expect the intake's less, apart from the `Texts` section it writes for the landing (A-767 C4,
/// the changeset's own section, O(revisions) as the record is): what it holds across steps is a node or two a
/// revision, and each step's texts are let go when it ends, where verification holds every arrived text at once.
#[test]
fn the_intake_holds_less_than_verification_whole() {
  let part = stock();
  let least = |takes: &dyn Fn(u64) -> bool| {
    let (mut low, mut high) = (0_u64, 1_u64 << 24);
    while high - low > 1 {
      let middle = low + (high - low) / 2;
      if takes(middle) {
        high = middle;
      } else {
        low = middle;
      }
    }
    high
  };
  let verifying = least(&|room| verify(&part, &Nothing, &mut Admission::new(room)).is_ok());
  let texts = {
    let mut store = store();
    let mut index = HgIndex::new();
    let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
    fork.release(&mut store).unwrap();
    intaken.texts_charged()
  };
  let taking = least(&|room| {
    let mut store = store();
    let mut index = HgIndex::new();
    match intake(&part, &mut index, &mut store, &mut Admission::new(room)) {
      Ok((fork, ..)) => {
        fork.release(&mut store).unwrap();
        true
      }
      Err(_) => false,
    }
  })
  .saturating_sub(texts);
  assert!(
    taking < verifying,
    "the intake took {taking}, verification {verifying}"
  );
}

/// A-720 (all of it or none). Do: take stock 7.2's bundle through the intake into a store whose budget is a few hundred
/// bytes. Expect it refused by kind, the index still empty and the store holding nothing once the fork is given back.
#[test]
fn a_refused_intake_leaves_the_index_and_the_store_as_they_were() {
  let mut store = ContentStore::new(1 << 9, WINDOW).unwrap();
  let mut index = HgIndex::new();
  let refused = intake(&stock(), &mut index, &mut store, &mut room());
  assert!(
    matches!(
      refused,
      Err(Refused::Unindexed(_) | Refused::Unverified(Unverified::PastAdmission(_)))
    ),
    "{refused:?}"
  );
  assert_eq!(index.len(&store, Log::Changelog), 0);
  assert_eq!(store.len(), 0, "a refused intake kept a hold");
}

/// Main's routing of 2026-11-22 (w-svn's sibling sweep of codex-review's refused-bring leak, svn's fixed in its own
/// writer). Do: take a changeset whose one file is two windows and a byte into a store whose budget is met once the
/// file's two whole windows are written, so its last step's finish is refused; give the intake back. Expect the step
/// refused by kind, and the store holding neither window, nor anything, once the fork is given back. Red before: the
/// finish's writer was dropped with its two windows held, and nothing read them.
#[test]
fn a_refused_finish_gives_its_written_windows_back() {
  let text: Vec<u8> = (0..2 * WINDOW + 1)
    .map(|at| u8::try_from(at % 251).unwrap().saturating_add(2))
    .collect();
  let (made, _) = crate::push::work_tests::Made3::one(&crate::NULL_NODE, &[("big", &text, "")]);
  let part = made.part();
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut intake = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap();
  let windows = [
    slates_vcs::ContentId::of(&text[..WINDOW]),
    slates_vcs::ContentId::of(&text[WINDOW..2 * WINDOW]),
  ];
  let refused = loop {
    // Both whole windows written: no room for the last byte's.
    if store.contains(&windows[1]) {
      store.set_budget(store.used());
    }
    match intake.step(&part.payload, &mut store, &mut admission) {
      Ok(Stepped::More) => {}
      Ok(other) => panic!("the intake went on past its room: {other:?}"),
      Err(refused) => break refused,
    }
  };
  intake.abandon(&mut store).unwrap();
  assert!(matches!(refused, Refused::Unindexed(_)), "{refused:?}");
  assert_eq!(
    (
      store.contains(&windows[0]),
      store.contains(&windows[1]),
      store.len()
    ),
    (false, false, 0),
    "a refused finish kept its windows"
  );
}

/// A-720 part 2 (the record from the fork). Do: take stock 7.2's bundle through the intake, then write its record from
/// the fork (`record::write_kept`) and from the whole verification (`record::write_push`), and read its changesets back
/// from the fork's rows. Expect the two records equal byte for byte, and each changeset read back with the parents and
/// branch its text names.
#[test]
fn the_record_and_the_changesets_read_from_the_fork_are_the_whole_verifications() {
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let verified = verify(&part, &Nothing, &mut room()).unwrap();
  let from_fork = crate::import::record::write_kept(&fork, &store, &intaken.logs, 1 << 20).unwrap();
  let whole = crate::import::record::write_push(&verified, 1 << 20).unwrap();
  assert_eq!(from_fork, whole);
  let read = super::read_changesets(&fork, &store, &intaken, &mut room())
    .unwrap()
    .unwrap();
  for (read, arrived) in read.iter().zip(&verified.changesets) {
    let text = crate::changeset::decode(&arrived.text).unwrap();
    let (branch, closes) = crate::import::branch_of(&text, &mut room()).unwrap();
    assert_eq!(
      (read.node, read.p1, read.p2),
      (arrived.node, arrived.p1, arrived.p2)
    );
    assert_eq!((read.branch.clone(), read.closes), (branch, closes));
  }
  assert_eq!(read.len(), verified.changesets.len());
  fork.release(&mut store).unwrap();
  index.release(&mut store).unwrap();
}

/// Every row of `rebase` re-appended, a step at a time.
fn rebased(mut rebase: super::Rebase, store: &mut ContentStore) -> (HgIndex, Intaken) {
  while rebase.step(store).unwrap() == Stepped::More {}
  rebase.finish(store).unwrap()
}

/// A-720 part 2b (a stale fork re-based by node). Do: take stock 7.2's bundle into a fork of an empty index; then re-base
/// that fork onto a fork of another empty index (the index moved, holding nothing new), and onto an index that already
/// landed the same bundle (another push brought it first). Expect: the first re-base the fork row for row, every
/// revision kept again and its record the same; the second bringing nothing, every revision passed over and every
/// changeset counted held, the index's rows unchanged.
#[test]
fn a_stale_fork_is_re_based_by_node_onto_the_index_as_it_is_now() {
  let part = stock();
  let mut store = store();
  let mut empty = HgIndex::new();
  let (mut stale, intaken, _) = intake(&part, &mut empty, &mut store, &mut room()).unwrap();
  let expected = rows(&mut stale, &store);
  let record = crate::import::record::write_kept(&stale, &store, &intaken.logs, 1 << 20).unwrap();
  let mut moved = HgIndex::new();
  let rebase = super::Rebase::begin(stale, &intaken, &mut moved, &mut store)
    .ok()
    .unwrap();
  let (mut fork, again) = rebased(rebase, &mut store);
  assert_eq!(rows(&mut fork, &store), expected);
  assert_eq!(
    (again.kept, &again.changesets),
    (intaken.kept, &intaken.changesets)
  );
  let rerecord = crate::import::record::write_kept(&fork, &store, &again.logs, 1 << 20).unwrap();
  assert_eq!(rerecord, record);
  let (stale, _, _) = intake(&part, &mut empty, &mut store, &mut room()).unwrap();
  let rebase = super::Rebase::begin(stale, &intaken, &mut fork, &mut store)
    .ok()
    .unwrap();
  let (mut over, nothing) = rebased(rebase, &mut store);
  assert_eq!(rows(&mut over, &store), expected);
  assert_eq!(nothing.kept, 0);
  assert_eq!(nothing.held_changesets, intaken.changesets);
  for index in [over, fork, moved, empty] {
    index.release(&mut store).unwrap();
  }
  assert_eq!(store.len(), 0, "a hold was kept");
}

/// A-732 (found by use, w-interop: a 57,035-revision push over HTTP spun its shard past the watchdog's window at its
/// landing, its record written whole there). Do: take stock 7.2's bundle through the intake, then write its record a
/// step at a time with `record::Writer::begin_kept`. Expect at least one step per revision kept, and the record the one
/// `write_kept` writes whole, byte for byte.
#[test]
fn a_pushs_record_is_written_a_revision_a_step() {
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let mut writer = crate::import::record::Writer::begin_kept(&intaken.logs, 1 << 20).unwrap();
  let mut steps = 1_u64;
  while writer.step(&fork, &store).unwrap() {
    steps += 1;
  }
  let whole = crate::import::record::write_kept(&fork, &store, &intaken.logs, 1 << 20).unwrap();
  assert_eq!(writer.finish(), Some(whole));
  assert!(
    steps > intaken.kept,
    "{steps} steps for {} revisions",
    intaken.kept
  );
  fork.release(&mut store).unwrap();
  index.release(&mut store).unwrap();
}

/// `part`'s record written a part a step (`record::ChangegroupWriter`) is `whole`, the record written at once, and took
/// more than one step.
fn assert_written_a_part_a_step_as_whole(part: &ChangegroupPart, revisions: u64, whole: &[u8]) {
  use crate::import::record::ChangegroupWriter;
  let mut writer =
    ChangegroupWriter::begin(1 << 20, (part.version, part.payload.len()), revisions).unwrap();
  let mut steps = 1_u64;
  while writer.step(&part.payload).unwrap() {
    steps += 1;
  }
  assert_eq!(writer.finish().as_deref(), Some(whole));
  assert!(steps > 1, "the record was copied in one step");
}

/// The record `whole` cut a byte short is refused `Truncated`, and with a byte after it `Trailing`.
fn assert_cut_and_trailing_records_refused(whole: &[u8], store: &mut ContentStore) {
  use crate::import::record::{self, Refused as RecordRefused};
  let cut = record::replay(&whole[..whole.len() - 1], &mut HgIndex::new(), store);
  assert_eq!(cut.err(), Some(RecordRefused::Truncated));
  let mut trailing = whole.to_vec();
  trailing.push(0);
  let after = record::replay(&trailing, &mut HgIndex::new(), store);
  assert_eq!(after.err(), Some(RecordRefused::Trailing));
}

/// A-729 part 2 (a push's record holds its changegroup as it arrived). Do: take stock 7.2's bundle through the intake,
/// write its record from the changegroup a part a step (`record::ChangegroupWriter`) and whole
/// (`record::write_changegroup`), and replay it into another empty index (`record::replay`, which takes the changegroup
/// again through the intake). Expect the two writings equal byte for byte, the record the changegroup and its head;
/// the replayed index the intake's fork row for row, with the changesets and revisions counted; and a record cut short or with a byte after it refused by kind.
#[test]
fn a_pushs_record_holds_its_changegroup_and_replays_through_the_intake() {
  use crate::import::record;
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let (mut fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let revisions = intaken.kept + intaken.passed_over;
  let whole = record::write_changegroup(1 << 20, (part.version, &part.payload), revisions).unwrap();
  assert_written_a_part_a_step_as_whole(&part, revisions, &whole);
  // A delta's header is larger than this fixture's few-byte texts, so the record is held to the changegroup's size,
  // not to the texts' (the saving is a large history's: each text there is a short delta against its parent's).
  assert!(whole.len() < part.payload.len() + 64);
  let mut replayed_index = HgIndex::new();
  let replayed = record::replay(&whole, &mut replayed_index, &mut store).unwrap();
  assert_eq!(rows(&mut replayed_index, &store), rows(&mut fork, &store));
  assert_eq!(
    u64::from(replayed.changesets),
    u64::try_from(intaken.changesets.len()).unwrap()
  );
  assert_eq!(
    u64::from(replayed.changesets) + u64::from(replayed.manifests) + replayed.file_revisions,
    intaken.kept
  );
  assert_cut_and_trailing_records_refused(&whole, &mut store);
  for index in [replayed_index, fork, index] {
    index.release(&mut store).unwrap();
  }
  assert_eq!(store.len(), 0, "a hold was kept");
}

/// A-732, found by use: a restart's replay of hg's own history spent 130 s of CPU, its longest step 277 ms, each
/// manifest's predecessor rebuilt from its delta chain (a chain is up to its text's length of deltas, each applied over
/// a copy of the whole text). Do: take stock 7.2's bundle a step at a time. Expect no manifest's predecessor rebuilt: the
/// intake hands each append the text it kept last; and the bundle holding at least two manifests, so the count is not
/// vacuous.
#[test]
fn the_intake_hands_each_manifest_its_predecessors_text_never_rebuilding_it() {
  let part = stock();
  let verified = verify(&part, &Nothing, &mut room()).unwrap();
  assert!(
    verified.manifests.len() >= 2,
    "{}",
    verified.manifests.len()
  );
  let mut store = store();
  let mut index = HgIndex::new();
  crate::index::PREVIOUS_REBUILT.with(|count| count.set(0));
  let (fork, _, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let rebuilt = crate::index::PREVIOUS_REBUILT.with(std::cell::Cell::get);
  assert_eq!(
    rebuilt, 0,
    "manifest predecessors rebuilt from their chains"
  );
  for index in [fork, index] {
    index.release(&mut store).unwrap();
  }
}

/// Each verified revision's text and the path it is kept under (the changelog's and manifest log's NUL-led paths), by
/// node.
fn texts_and_paths(
  verified: &Verified,
) -> (
  std::collections::BTreeMap<Node, Vec<u8>>,
  std::collections::BTreeMap<Node, Vec<u8>>,
) {
  let mut texts = std::collections::BTreeMap::new();
  let mut paths = std::collections::BTreeMap::new();
  for arrived in &verified.changesets {
    texts.insert(arrived.node, arrived.text.clone());
    paths.insert(arrived.node, super::CHANGELOG_PATH.to_vec());
  }
  for arrived in &verified.manifests {
    texts.insert(arrived.node, arrived.text.clone());
    paths.insert(arrived.node, super::MANIFEST_PATH.to_vec());
  }
  for (path, revisions) in &verified.files {
    for arrived in revisions {
      texts.insert(arrived.node, arrived.text.clone());
      paths.insert(arrived.node, path.clone());
    }
  }
  (texts, paths)
}

/// Each revision of `decoded`'s groups: its delta's base and its data, by node.
fn deltas_by_node<'d>(
  decoded: &'d crate::changegroup::Changegroup<'_>,
) -> std::collections::BTreeMap<Node, (Node, &'d [u8])> {
  let mut deltas = std::collections::BTreeMap::new();
  for range in [&decoded.changelog, &decoded.manifests] {
    for revision in decoded.group(range) {
      deltas.insert(revision.node, (revision.base, revision.data));
    }
  }
  for group in &decoded.files {
    for revision in decoded.group(&group.revisions) {
      deltas.insert(revision.node, (revision.base, revision.data));
    }
  }
  deltas
}

/// A-767 C4 (the changeset log's `Texts` section, w-perf's format, agreed 2026-11-20). Do: take stock 7.2's bundle a
/// step at a time and verify it whole. Expect one kept text per revision kept, each naming its node, the BLAKE3 and
/// length of the text verification rebuilt for it, the identity of its delta's base text (none for a whole text), and
/// the place in the payload holding exactly its delta, or for a whole its raw text past the hunk it arrived in (the
/// store's contract, A-767 C1); the changelog and manifest log under their NUL-led paths.
#[test]
fn the_intake_names_each_kept_revisions_text_its_base_and_its_place() {
  let part = stock();
  let verified = verify(&part, &Nothing, &mut room()).unwrap();
  let (texts, paths) = texts_and_paths(&verified);
  let decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  let deltas = deltas_by_node(&decoded);
  let mut store = store();
  let mut index = HgIndex::new();
  let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  assert_eq!(u64::try_from(intaken.texts.len()).unwrap(), intaken.kept);
  for kept in &intaken.texts {
    let text = &texts[&kept.node];
    assert_eq!(kept.identity, *blake3::hash(text).as_bytes());
    assert_eq!(kept.len, u64::try_from(text.len()).unwrap());
    assert_eq!(kept.path, paths[&kept.node]);
    let (base, data) = deltas[&kept.node];
    let base_identity = (base != crate::NULL_NODE).then(|| *blake3::hash(&texts[&base]).as_bytes());
    assert_eq!(kept.base, base_identity, "{:?}", kept.node);
    // A whole is kept as its raw text (the store's contract, A-767 C1); an edit as its delta.
    let whole = (base == crate::NULL_NODE).then_some(&text[..]);
    kept_bytes_are(&part.payload, kept, whole.unwrap_or(data));
  }
  for index in [fork, index] {
    index.release(&mut store).unwrap();
  }
}

/// The payload's bytes at `kept`'s place are `expected`.
fn kept_bytes_are(payload: &[u8], kept: &KeptText, expected: &[u8]) {
  let at = usize::try_from(kept.place.start).unwrap()..usize::try_from(kept.place.end).unwrap();
  assert_eq!(&payload[at], expected, "{:?}", kept.node);
}

/// The sectioned record `sectioned` refused by `Replay::begin` (its payload is not in it), and by kind cut short or with
/// a byte after it.
fn sectioned_refused(sectioned: &[u8], empty: &mut HgIndex, store: &mut ContentStore) {
  use crate::import::record::{self, Replay};
  assert!(matches!(
    Replay::begin(sectioned, empty, store),
    Err(record::Refused::Version { version: 6 })
  ));
  for cut in 0..sectioned.len() {
    assert!(
      Replay::begin_sectioned(&sectioned[..cut]).is_err(),
      "cut at {cut}"
    );
  }
  let mut trailing = sectioned.to_vec();
  trailing.push(0);
  assert!(matches!(
    Replay::begin_sectioned(&trailing),
    Err(record::Refused::Trailing)
  ));
}

/// A-767 C4 (a push landed on the changeset log: its `Record` section and its `Payload` section, the changegroup held
/// once). Do: take stock 7.2's bundle through the intake; write its sectioned record (`record::write_push_record`) and
/// replay it with the changegroup as its payload (`Replay::begin_sectioned`, a step at a time); replay the A-729 v2
/// record of the same push too. Expect the sectioned record a few dozen bytes, never the changegroup; both replays the
/// intake's fork row for row; the sectioned record refused by `Replay::begin` (its payload is not in it), and refused by
/// kind cut short or with a byte after it, nothing held after.
#[test]
fn a_pushs_sectioned_record_and_payload_replay_as_its_whole_record_does() {
  use crate::import::record::{self, Replay};
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let (mut fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let revisions = intaken.kept + intaken.passed_over;
  let sectioned = record::write_push_record(1 << 20, part.version);
  assert!(sectioned.len() < 64, "{} bytes", sectioned.len());
  let mut by_sections = HgIndex::new();
  let mut replay = Replay::begin_sectioned(&sectioned).unwrap();
  loop {
    match replay
      .step_sectioned(part.payload.as_slice(), &mut by_sections, &mut store)
      .unwrap()
    {
      record::Progress::More => {}
      record::Progress::Done => break,
      record::Progress::Wanted(range) => panic!("a whole payload wanted {range:?}"),
      record::Progress::Store => replay.answer_from_fork(&store),
    }
  }
  replay.finish(&mut by_sections, &mut store).unwrap();
  let whole = record::write_changegroup(1 << 20, (part.version, &part.payload), revisions).unwrap();
  let mut by_whole = HgIndex::new();
  record::replay(&whole, &mut by_whole, &mut store).unwrap();
  let expected = rows(&mut fork, &store);
  assert_eq!(rows(&mut by_sections, &store), expected);
  assert_eq!(rows(&mut by_whole, &store), expected);
  let held = store.len();
  let mut empty = HgIndex::new();
  sectioned_refused(&sectioned, &mut empty, &mut store);
  assert_eq!(store.len(), held, "a refused replay held something");
  for index in [by_sections, by_whole, fork, index, empty] {
    index.release(&mut store).unwrap();
  }
}

/// A-767 C4 (the register's reference to a push's changeset). Do: write the reference of stock 7.2's push as changeset
/// 5, read it back, and hand it to `Replay::begin`. Expect it read back as written (the room, the changegroup's
/// version, its payload named by the BLAKE3 of the changegroup's bytes and their length, the sequence), its record the
/// sectioned head; a cut or a byte after it not read as a reference; and `Replay::begin` refusing it by version, its
/// payload being the log's.
#[test]
fn a_pushs_reference_names_its_changeset_and_payload_by_identity() {
  use crate::import::record::{self, Reference, Replay};
  let part = stock();
  let bytes = record::write_push_reference(
    1 << 20,
    (part.version, record::PayloadName::of(&part.payload)),
    5,
  );
  let read = record::reference_of(&bytes).unwrap();
  assert_eq!(
    read,
    Reference {
      room: 1 << 20,
      version: part.version,
      payload: *blake3::hash(&part.payload).as_bytes(),
      len: u64::try_from(part.payload.len()).unwrap(),
      sequence: 5,
      made: None,
    }
  );
  assert_eq!(
    read.record(),
    record::write_push_record(1 << 20, part.version)
  );
  for cut in 0..bytes.len() {
    assert_eq!(record::reference_of(&bytes[..cut]), None, "cut at {cut}");
  }
  let mut trailing = bytes.clone();
  trailing.push(0);
  assert_eq!(record::reference_of(&trailing), None);
  let mut store = store();
  let mut index = HgIndex::new();
  assert!(matches!(
    Replay::begin(&bytes, &mut index, &mut store),
    Err(record::Refused::Version { version: 7 })
  ));
}

/// Takes `part` into a fork of `index` from a window filled `piece` bytes at a time (A-767 C1, the piece-reading
/// intake): framed first, each want put in from the changegroup's bytes, then a step at a time, each want put in. The
/// fork, what was brought, how many wants were met, and the most bytes the window held at once.
fn intake_from_pieces(
  part: &ChangegroupPart,
  index: &mut HgIndex,
  store: &mut ContentStore,
  piece: usize,
) -> (HgIndex, Intaken, u64, u64) {
  use crate::framing::{Collect, Framed, Framing, Halt, Source, Window};
  let whole = part.payload.as_slice();
  let mut window = Window::new(Source::len(whole));
  let (mut wants, mut most) = (0_u64, 0_u64);
  let fill =
    |window: &mut Window, range: core::ops::Range<u64>, wants: &mut u64, most: &mut u64| {
      *wants += 1;
      window.keep_from(range.start);
      while window.end() < range.end {
        let from = usize::try_from(window.end()).unwrap();
        let to = (from + piece).min(whole.len());
        window.put(&whole[from..to], &mut room()).unwrap();
      }
      *most = (*most).max(window.held());
    };
  let mut framing = Framing::new(part.version, false);
  let mut framed = Framed::default();
  loop {
    let mut sink = Collect {
      framed: &mut framed,
      admission: &mut room(),
    };
    match framing.step(&window, &mut sink) {
      Ok(true) => {}
      Ok(false) => break,
      Err(Halt::Wanted(wanted)) => fill(&mut window, wanted.range, &mut wants, &mut most),
      Err(Halt::Refused(refusal)) => panic!("{refusal:?}"),
    }
  }
  let mut intake = Intake::begin_framed(framed, index, store, u64::MAX).unwrap();
  loop {
    match intake.step(&window, store, &mut room()).unwrap() {
      Stepped::More => {}
      Stepped::Done => break,
      Stepped::Wanted(range) => fill(&mut window, range, &mut wants, &mut most),
      Stepped::Store => intake.answer_from_fork(store),
    }
  }
  let (fork, intaken) = intake.finish().ok().unwrap();
  (fork, intaken, wants, most)
}

/// A-767 C1 (the piece-reading intake; R2: a replay holding no payload whole). Do: take stock 7.2's push whole, and
/// again from a window filled 64 bytes at a time. Expect the same fork row for row and the same texts kept, each named
/// at the same place; the window wanted bytes, and held at most its longest delta and a header past a piece, never the
/// whole changegroup.
#[test]
fn a_changegroup_taken_from_pieces_keeps_what_the_whole_one_keeps() {
  let part = stock();
  let mut whole_store = store();
  let mut whole_index = HgIndex::new();
  let (mut whole_fork, whole_intaken, _) =
    intake(&part, &mut whole_index, &mut whole_store, &mut room()).unwrap();
  let mut piece_store = store();
  let mut piece_index = HgIndex::new();
  let (mut piece_fork, piece_intaken, wants, most) =
    intake_from_pieces(&part, &mut piece_index, &mut piece_store, 64);
  assert_eq!(
    rows(&mut piece_fork, &piece_store),
    rows(&mut whole_fork, &whole_store)
  );
  assert_eq!(piece_intaken, whole_intaken);
  assert!(wants > 1, "the window wanted bytes {wants} times");
  let longest = whole_intaken
    .texts
    .iter()
    .map(|kept| kept.place.end - kept.place.start)
    .max()
    .unwrap_or(0);
  let header = crate::read::to_u64(part.version.header_len() + 8);
  assert!(
    most <= longest + header + 64,
    "held {most} of {} at once",
    part.payload.len()
  );
  assert!(most < crate::read::to_u64(part.payload.len()));
}

/// A-767 C1 (R2: a replay holding no payload whole). Do: write stock 7.2's push's sectioned record and replay it with
/// its payload read from a window filled 64 bytes at a time (`Replay::step_sectioned`, each want put in from the
/// payload). Expect the fork row for row the whole intake's, and the window never holding the whole payload: at most
/// its longest delta and a chunk's header past a piece.
#[test]
fn a_pushs_changeset_replays_from_its_payload_a_piece_at_a_time() {
  use crate::framing::{Source, Window};
  use crate::import::record::{self, Progress, Replay};
  let part = stock();
  let whole = part.payload.as_slice();
  let mut store = store();
  let mut index = HgIndex::new();
  let (mut fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  let sectioned = record::write_push_record(1 << 20, part.version);
  let mut by_pieces = HgIndex::new();
  let mut replay = Replay::begin_sectioned(&sectioned).unwrap();
  let mut window = Window::new(Source::len(whole));
  let (mut wants, mut most) = (0_u64, 0_u64);
  loop {
    match replay
      .step_sectioned(&window, &mut by_pieces, &mut store)
      .unwrap()
    {
      Progress::More => {}
      Progress::Done => break,
      Progress::Store => replay.answer_from_fork(&store),
      Progress::Wanted(range) => {
        wants += 1;
        window.keep_from(range.start);
        while window.end() < range.end {
          let from = usize::try_from(window.end()).unwrap();
          window
            .put(&whole[from..(from + 64).min(whole.len())], &mut room())
            .unwrap();
        }
        most = most.max(window.held());
      }
    }
  }
  replay.finish(&mut by_pieces, &mut store).unwrap();
  assert_eq!(rows(&mut by_pieces, &store), rows(&mut fork, &store));
  assert!(wants > 1, "wanted {wants} times");
  let longest = intaken
    .texts
    .iter()
    .map(|kept| kept.place.end - kept.place.start)
    .max()
    .unwrap_or(0);
  let header = crate::read::to_u64(part.version.header_len() + 8);
  assert!(
    most <= longest + header + 64,
    "held {most} of {}",
    whole.len()
  );
  for index in [by_pieces, fork, index] {
    index.release(&mut store).unwrap();
  }
}

/// A changeset a test made: its node, its two parents, its manifest text and its changelog entry.
type Made = (Node, Node, Node, Vec<u8>, Vec<u8>);

/// The changesets of `decoded` whose delta's base is neither the null node nor the changeset before it: the bases an
/// intake does not hold as the text it kept last, so rebuilds from the fork (a manifest's and a file revision's are read
/// over the fork's rows a window at a time since C1 (2), never rebuilt whole).
fn bases_not_kept_last(decoded: &crate::changegroup::Changegroup<'_>) -> u64 {
  let groups = [decoded.group(&decoded.changelog)];
  groups
    .iter()
    .map(|group| {
      let mut previous = crate::NULL_NODE;
      group
        .iter()
        .filter(|revision| {
          let far = revision.base != crate::NULL_NODE && revision.base != previous;
          previous = revision.node;
          far
        })
        .count() as u64
    })
    .sum()
}

/// Main's ruling of 2026-11-21 05:12 (c), red first (w-perf's profile of hg-src's first push, base 94c1696bb: 57% of the
/// shard's time in checking each new manifest's files, which rebuilt the manifest's text and its first parent's from
/// their chains, two whole texts a manifest, the push's memory 5.8 GiB at its end). Do: take stock 7.2's bundle through
/// the intake. Expect a whole text rebuilt from the fork's chains only for a changeset delta whose base is not the text
/// kept just before it (a manifest's and a file revision's base read over the fork's rows a window at a time since C1
/// (2)); none to check a new manifest's files, which reads the lines its delta wrote (14 rebuilt before, two a manifest).
#[test]
fn a_pushs_intake_rebuilds_a_text_only_for_a_base_it_does_not_hold() {
  let part = stock();
  let decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  let mut index = HgIndex::new();
  let mut store = store();
  let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  assert!(!intaken.changesets.is_empty(), "{intaken:?}");
  assert!(
    intaken.rebuilt <= bases_not_kept_last(&decoded),
    "rebuilt {} exceeded non-adjacent bases {}",
    intaken.rebuilt,
    bases_not_kept_last(&decoded)
  );
  assert_eq!(
    intaken.rebuilt, 0,
    "manifest BaseCache serves intra-push non-adjacent bases without chain rebuilds"
  );
  fork.release(&mut store).unwrap();
}

/// Multi-shard batch intake oracle: `prepare_batch` + `verify_batch_item` + `apply_batch` over
/// stock 7.2's bundle must execute batched verification non-vacuously and produce byte-identical
/// `Intaken` records, `KeptText` BLAKE3 identities/bases/places, and reconstructed revision texts
/// as the serial `Intake::step` path.
#[test]
fn batched_intake_matches_serial_intake_byte_for_byte() {
  let part = stock();
  let mut serial_index = HgIndex::new();
  let mut serial_store = store();
  let (serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_index, &mut serial_store, &mut room()).unwrap();

  let mut batch_index = HgIndex::new();
  let mut batch_store = store();
  let mut batch_room = room();
  let mut taking = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut batch_index,
    &mut batch_store,
    &mut batch_room,
  )
  .unwrap();
  let mut batches = 0_usize;
  let mut batched_items = 0_usize;
  loop {
    if let Some(work) = taking.prepare_batch(
      part.payload.as_slice(),
      &batch_store,
      &batch_room,
      (1 << 20, 64, 4),
    ) {
      batches += 1;
      batched_items += work.len();
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking
        .apply_batch(&mut batch_store, &mut batch_room, done)
        .unwrap();
      continue;
    }
    match taking
      .step(part.payload.as_slice(), &mut batch_store, &mut batch_room)
      .unwrap()
    {
      Stepped::More => {}
      Stepped::Done => break,
      other => panic!("unexpected step outcome: {other:?}"),
    }
  }
  let (batch_fork, batch_intaken) = taking.finish().ok().unwrap();
  assert!(batches > 0 && batched_items > 0, "expected batched work");
  assert_eq!(batch_intaken.changesets, serial_intaken.changesets);
  assert_eq!(batch_intaken.kept, serial_intaken.kept);
  assert_eq!(batch_intaken.bytes, serial_intaken.bytes);
  assert_eq!(batch_intaken.texts, serial_intaken.texts);
  for rev in 0..serial_fork.len(&serial_store, Log::Manifest) {
    assert_eq!(
      batch_fork.revision_text(&batch_store, Log::Manifest, rev),
      serial_fork.revision_text(&serial_store, Log::Manifest, rev),
      "manifest rev {rev} text mismatch"
    );
  }
  serial_fork.release(&mut serial_store).unwrap();
  batch_fork.release(&mut batch_store).unwrap();
}

/// Main's ruling of 2026-11-21 05:12 (a), the refusal side (hostile input): a new manifest's files are checked from
/// the lines its delta wrote, so a manifest naming a file revision nobody holds is still refused. Do: take stock 7.2's
/// bundle through the intake with every file group left out, its manifests naming file revisions neither the
/// repository nor the push holds. Expect it refused `MissingFile`.
#[test]
fn a_manifest_naming_a_file_revision_nobody_holds_is_refused() {
  let part = stock();
  let mut decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  decoded.files.clear();
  let mut payload = Vec::new();
  decoded.encode(&mut payload).unwrap();
  let fileless = ChangegroupPart {
    payload,
    ..part.clone()
  };
  let mut index = HgIndex::new();
  let mut store = store();
  let refused = intake(&fileless, &mut index, &mut store, &mut room()).err();
  assert!(
    matches!(
      refused,
      Some(Refused::Unverified(Unverified::MissingFile { .. }))
    ),
    "{refused:?}"
  );
}

/// A line of changesets' last changeset, manifest and each file revision's node with its text, for a push after it.
pub(crate) type PushedLine = (Node, Node, Vec<(Node, Vec<u8>)>);

/// One file `f` whose revisions are pushed as `deltas` name them (each its text and the revision it is a delta against,
/// none for the null base), each in a changeset of its own on one line of changesets after `parent` (`after`: the
/// changeset, manifest and file revisions before them, empty for a first push): the changegroup in version 03, and the
/// line's last changeset, manifest and each file revision's node, for a push after it.
pub(crate) fn file_push(
  texts: &[(&[u8], Option<usize>)],
  after: (Node, Node, &[(Node, Vec<u8>)]),
) -> (Vec<u8>, PushedLine) {
  use crate::changegroup::{self as cg, Revision, Version};
  use crate::{NULL_NODE, delta, node};
  let hex = |node: &Node| {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(node, &mut out);
    out
  };
  let (mut changeset, mut manifest, before) = after;
  let mut files: Vec<(Node, Vec<u8>)> = before.to_vec();
  let mut changesets = Vec::new();
  let mut manifests = Vec::new();
  let mut revisions = Vec::new();
  for (text, base) in texts {
    let p1 = files.last().map_or(NULL_NODE, |(node, _)| *node);
    let file = node::compute(&p1, &NULL_NODE, text).unwrap();
    let manifest_text = [&b"f\0"[..], &hex(&file), b"\n"].concat();
    let manifest_node = node::compute(&manifest, &NULL_NODE, &manifest_text).unwrap();
    let changeset_text = [&hex(&manifest_node)[..], b"\ntest\n0 0\nf\n\nchange"].concat();
    let changeset_node = node::compute(&changeset, &NULL_NODE, &changeset_text).unwrap();
    changesets.push((changeset_node, changeset, changeset_text));
    manifests.push((manifest_node, manifest, manifest_text, changeset_node));
    let base = base.map(|at| files[at].clone());
    revisions.push((file, p1, text.to_vec(), base, changeset_node));
    files.push((file, text.to_vec()));
    (changeset, manifest) = (changeset_node, manifest_node);
  }
  let whole = |(node, p1, link): (Node, Node, Node), text: &[u8], out: &mut Vec<u8>| {
    let revision = Revision {
      node,
      p1,
      p2: NULL_NODE,
      base: NULL_NODE,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: text,
      sidedata: None,
    };
    cg::put_revision_whole(&revision, Version::V03, out).unwrap();
  };
  let mut out = Vec::new();
  for (node, p1, text) in &changesets {
    whole((*node, *p1, *node), text, &mut out);
  }
  cg::put_end(&mut out);
  for (node, p1, text, link) in &manifests {
    whole((*node, *p1, *link), text, &mut out);
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  cg::put_name(b"f", &mut out).unwrap();
  for (node, p1, text, base, link) in &revisions {
    match base {
      None => whole((*node, *p1, *link), text, &mut out),
      Some((base, base_text)) => {
        let mut data = Vec::new();
        delta::encode_lines(base_text, text, &mut data).unwrap();
        let revision = Revision {
          node: *node,
          p1: *p1,
          p2: NULL_NODE,
          base: *base,
          link: *link,
          flags: 0,
          info: None,
          protocol_flags: 0,
          data: &data,
          sidedata: None,
        };
        cg::put_revision(&revision, Version::V03, &mut out).unwrap();
      }
    }
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  (out, (changeset, manifest, files))
}

/// Takes `payload`, a changegroup of version 03, into a fork of `index`, each store want answered with `given` where
/// given, else from the fork's own texts (the tests keep no changeset store): the fork, what was brought, and how many
/// times the store was asked.
fn taken_answering(
  payload: &[u8],
  (index, store): (&mut HgIndex, &mut ContentStore),
  given: Option<&[u8]>,
) -> (HgIndex, Intaken, u64) {
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, payload),
    index,
    store,
    &mut room(),
  )
  .unwrap();
  let mut asked = 0;
  loop {
    match intake.step(payload, store, &mut room()).unwrap() {
      Stepped::More => {}
      Stepped::Done => break,
      Stepped::Wanted(range) => panic!("a whole changegroup wanted {range:?}"),
      Stepped::Store => {
        asked += 1;
        match given {
          Some(text) => intake.answer_text(Some(text.to_vec())),
          None => intake.answer_from_fork(store),
        }
      }
    }
  }
  let (fork, intaken) = intake.finish().ok().unwrap();
  (fork, intaken, asked)
}

/// [`taken_answering`] from the fork's own texts.
fn taken_counting(
  payload: &[u8],
  index: &mut HgIndex,
  store: &mut ContentStore,
) -> (HgIndex, Intaken, u64) {
  taken_answering(payload, (index, store), None)
}

/// Goal 93, C1 (2) (a file delta's base read from the fork's rows, a window at a time; it replaces main's rulings (b1)
/// and (b2): the push's own deltas rebuilt and its own texts cached). Do: push one file's four revisions, the third and
/// the fourth each a delta against a revision before the one kept last (a merge's base, as generaldelta sends one); then
/// let the first revision's bytes go, as a landing does, and push a fifth revision as a delta against it. Expect every
/// text read back as it was pushed; the first push's bases read from the fork, nothing rebuilt and nothing asked; and
/// the let-go base asked of the store once, brought back, read, and let go again once its revision is taken (red before:
/// held for good, a landed base's bytes back in memory a push).
#[test]
fn a_file_delta_base_before_the_last_text_is_read_from_the_forks_rows() {
  let texts: [(&[u8], Option<usize>); 4] = [
    (b"a\n", None),
    (b"a\nb\n", Some(0)),
    (b"a\nc\n", Some(0)),
    (b"a\nb\nd\n", Some(1)),
  ];
  let (payload, after) = file_push(&texts, (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let mut store = store();
  let (fork, first, first_asks) = taken_counting(&payload, &mut HgIndex::new(), &mut store);
  assert_eq!(
    (first.kept, first.base_store_reads, first_asks),
    (12, 0, 0),
    "every base read from the fork's rows: four changesets, manifests and file revisions kept"
  );
  let read_back: Vec<(Node, Vec<u8>)> = after
    .2
    .iter()
    .map(|(node, _)| {
      let rev = fork.rev(&store, Log::File(b"f"), node).unwrap();
      (
        *node,
        fork.revision_text(&store, Log::File(b"f"), rev).unwrap(),
      )
    })
    .collect();
  assert_eq!(read_back, after.2, "every text read back as it was pushed");
  let (first_node, first_text) = after.2.first().cloned().unwrap();
  let first_rev = fork.rev(&store, Log::File(b"f"), &first_node).unwrap();
  let row = fork.revision(&store, Log::File(b"f"), first_rev).unwrap();
  assert!(
    store.let_go_object(&row.bytes) > 0,
    "the first revision's bytes let go"
  );
  let mut fork = fork;
  let (second, _) = file_push(&[(b"a\ne\n", Some(0))], (after.0, after.1, &after.2));
  let (_, landed, landed_asks) = taken_answering(
    &second,
    (&mut fork, &mut store),
    Some(first_text.as_slice()),
  );
  assert_eq!(
    (landed.kept, landed.base_store_reads, landed_asks),
    (3, 1, 1),
    "the let-go base asked of the store once"
  );
  assert_eq!(
    store.object_bytes(&row.bytes, u64::try_from(first_text.len()).unwrap()),
    None,
    "the base brought back for its revision let go again after it"
  );
}

/// A-767 C1 (the push spin w-balance found: a 64 MiB file revision hashed and kept in one intake step spun its shard past
/// the watchdog). Do: take a push of one file revision three and a half content windows long and a delta over it, once
/// into a store whose window is the tests' (4 KiB) and once into one whose window holds the whole text. Expect the same
/// rows either way; with the small window, both revisions taken over several steps and no step hashing or keeping more
/// than one window; with the large one, none spread. Red before: one step took the whole text.
#[test]
fn a_revision_longer_than_a_window_is_taken_a_window_a_step() {
  let window = 1 << 12;
  let long: Vec<u8> = (0..window * 7 / 2)
    .map(|at| u8::try_from(at % 251).unwrap())
    .collect();
  let mut edited = long.clone();
  edited.extend_from_slice(b"\nand a line more\n");
  let texts: [(&[u8], Option<usize>); 2] = [(&long, None), (&edited, Some(0))];
  let (payload, _) = file_push(&texts, (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let take = |window: usize| {
    let mut store = ContentStore::new(1 << 30, window).unwrap();
    let (mut fork, intaken, _) = taken_counting(&payload, &mut HgIndex::new(), &mut store);
    (rows(&mut fork, &store), intaken)
  };
  let (small_rows, small) = take(window);
  let (large_rows, large) = take(window * 8);
  assert_eq!(small_rows, large_rows, "the same rows either way");
  assert_eq!(small.spread, 2, "both file revisions spread over steps");
  assert!(
    small.longest_step_bytes <= u64::try_from(window).unwrap(),
    "no step past a window: {}",
    small.longest_step_bytes
  );
  assert_eq!(large.spread, 0);
  assert_eq!(small.kept, large.kept);
}

/// Goal 93, C1 (2) (main's order of 2026-11-24 16:10: the push intake keeping no whole text; main's r618 reading: a long
/// revision rebuilt into one buffer, its pending steps half the 57k intake's time). Do: take a push of one file revision
/// three and a half content windows long and a delta over it into a store of the tests' window (4 KiB). Expect no more
/// than two windows of text held at once (`Intaken::most_text_held`): the window being made
/// and the window of its base being read. Red before: the whole rebuilt text, its base and the text kept last.
#[test]
fn a_long_revision_is_rebuilt_holding_no_more_than_two_windows_of_text() {
  let window = 1 << 12;
  let long: Vec<u8> = (0..window * 7 / 2)
    .map(|at| u8::try_from(at % 251).unwrap())
    .collect();
  let mut edited = long.clone();
  edited.extend_from_slice(b"\nand a line more\n");
  let texts: [(&[u8], Option<usize>); 2] = [(&long, None), (&edited, Some(0))];
  let (payload, _) = file_push(&texts, (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let mut store = ContentStore::new(1 << 30, window).unwrap();
  let (_, intaken, _) = taken_counting(&payload, &mut HgIndex::new(), &mut store);
  assert!(
    intaken.most_text_held <= u64::try_from(2 * window).unwrap(),
    "at most two windows of text held at once: {}",
    intaken.most_text_held
  );
}

/// Whether `refused` is the intake past its admission ([`Refused::past_admission`]).
fn past_admission(refused: &Refused) -> bool {
  refused.past_admission().is_some()
}

/// `part` taken a step at a time within one admission of `first` bytes, as a push's slices take it; each step refused
/// past its admission taken again in an admission grown by `first`, carrying what the push already holds (what the
/// shared room wait gives an intake, main 01a20182's ruling of 2026-11-22 03:03): the fork, what was brought, and the
/// steps refused and taken again.
fn intake_growing(
  part: &ChangegroupPart,
  (index, store): (&mut HgIndex, &mut ContentStore),
  first: u64,
) -> (HgIndex, Intaken, u64) {
  let mut admitted = first;
  let mut retaken = 0u64;
  // The framing first: nothing is held before it, so a begin past its admission begins again in a grown room.
  let (mut intake, mut admission) = loop {
    let mut admission = Admission::new(admitted);
    match Intake::begin((part.version, &part.payload), index, store, &mut admission) {
      Ok(intake) => break (intake, admission),
      Err(refused) => {
        assert!(
          past_admission(&refused),
          "only past its admission: {refused:?}"
        );
        admitted += first;
        retaken += 1;
      }
    }
  };
  loop {
    match intake.step(&part.payload, store, &mut admission) {
      Ok(Stepped::Store) => intake.answer_from_fork(store),
      Ok(stepped) if more(&stepped) => {}
      Ok(_) => break,
      Err(refused) => {
        assert!(
          past_admission(&refused),
          "only past its admission: {refused:?}"
        );
        let held = admitted - admission.left();
        admitted += first;
        admission = Admission::new(admitted);
        admission.charge(held).unwrap();
        retaken += 1;
      }
    }
  }
  let (fork, intaken) = finished(intake);
  (fork, intaken, retaken)
}

/// Main 01a20182's order of 2026-11-22 03:03 (w-interop's find on ubuntu: stock 7.2's push of hg's whole history
/// refused `Delta { log: Manifests, .. PastAdmission { asked: 73365, left: 50646 } }`, the push's own earlier deltas
/// having spent its one admission). Do: take the stock changegroup once within room enough and note what it held; then
/// take it within a quarter, a half and all but a byte of that, each step refused past its admission taken again in a
/// grown admission. Expect each to end with the same rows and the same brought as the take with room enough, at least one
/// step taken again for each, and every refusal one past the admission: a step refused leaves the intake where it was.
#[test]
fn a_step_refused_past_its_admission_is_taken_again_whole_in_a_grown_room() {
  let part = stock();
  let mut whole_store = store();
  let mut empty = HgIndex::new();
  let mut ample = Admission::new(1 << 30);
  let (mut whole_fork, whole_brought, _) =
    intake(&part, &mut empty, &mut whole_store, &mut ample).unwrap();
  let whole_rows = rows(&mut whole_fork, &whole_store);
  let held = (1u64 << 30) - ample.left();
  for first in [held / 4, held / 2, held - 1] {
    let mut store = store();
    let mut empty = HgIndex::new();
    let (mut fork, brought, retaken) = intake_growing(&part, (&mut empty, &mut store), first);
    assert!(retaken > 0, "a room of {first} for {held} refused a step");
    assert_eq!(
      rows(&mut fork, &store),
      whole_rows,
      "the rows of room enough, room {first}"
    );
    assert_eq!(
      brought, whole_brought,
      "what room enough brought, room {first}"
    );
  }
}

/// Main 01a20182's ruling (a) of 2026-11-22 04:23 (a push admitted its known need up front). Do: begin the stock
/// changegroup within room enough, note what the begin charged, ask the intake its bookkeeping (`Intake::bookkeeping`),
/// then take it whole and note what its steps left charged. Expect what the steps kept no more than the bookkeeping
/// told, and the bookkeeping more than nothing: the push's need, known before a revision is taken, covers what it keeps.
#[test]
fn an_intakes_bookkeeping_covers_what_its_steps_keep() {
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = Admission::new(1 << 30);
  let mut intake = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap();
  let after_begin = admission.left();
  let told = intake.bookkeeping();
  loop {
    match intake
      .step(&part.payload, &mut store, &mut admission)
      .unwrap()
    {
      Stepped::Store => intake.answer_from_fork(&store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  let kept = after_begin - admission.left();
  assert!(told > 0, "a push keeps something");
  assert!(kept <= told, "kept {kept} of the {told} told");
  finished(intake);
}

/// Format: the bytes of the stock changegroup a segment is cut at in [`an_intake_cuts_its_kept_texts_into_segments`]:
/// small, so the stock push cuts into several.
const SEGMENT_BYTES: u64 = 256;

/// Main 01a20182's ruling (b1) of 2026-11-22 04:44 (a push lands as a run of segment changesets; it holds one segment's
/// kept texts at a time). Do: take the stock changegroup whole once without cutting and once cut at [`SEGMENT_BYTES`],
/// taking each segment as it is cut and the rest once every unit is taken. Expect more than one segment; the segments'
/// texts, each place moved back by its slice's start, the texts the uncut take kept, in order; each text's place within
/// its slice; every log's kept revisions covered by the segments' ranges with none twice; what each charged more than
/// nothing; and the cut take bringing no texts of its own.
#[test]
fn an_intake_cuts_its_kept_texts_into_segments() {
  let part = stock();
  let mut whole_store = store();
  let mut empty = HgIndex::new();
  let (_, whole, _) = intake(&part, &mut empty, &mut whole_store, &mut room()).unwrap();
  let (segments, cut) = cut_take(&part, SEGMENT_BYTES);
  assert!(segments.len() > 1, "{} segments", segments.len());
  assert!(
    cut.texts.is_empty(),
    "the cut take holds no texts of its own"
  );
  assert_eq!(
    segments_texts(&segments),
    whole.texts,
    "the segments' texts the uncut take's"
  );
  assert_each_revision_once(&segments);
}

/// `part` taken whole into an empty index, cut at `bound`: each segment taken as it is cut, the rest once every unit is
/// taken; the segments and what the take brought.
fn cut_take(part: &ChangegroupPart, bound: u64) -> (Vec<PushSegment>, Intaken) {
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut taking = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap()
  .cutting(bound);
  let mut segments = Vec::new();
  loop {
    let stepped = taking
      .step(&part.payload, &mut store, &mut admission)
      .unwrap();
    segments.extend(std::iter::from_fn(|| taking.take_segment()));
    match stepped {
      Stepped::Store => taking.answer_from_fork(&store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  taking.cut_rest();
  segments.extend(std::iter::from_fn(|| taking.take_segment()));
  let (_, cut) = finished(taking);
  (segments, cut)
}

/// The texts of `segments`, in order, each place moved back by its slice's start; each segment charged more than
/// nothing, and each place within its slice.
fn segments_texts(segments: &[PushSegment]) -> Vec<KeptText> {
  let mut texts = Vec::new();
  for segment in segments {
    assert!(segment.charged > 0);
    let len = segment.slice.end - segment.slice.start;
    for kept in &segment.texts {
      assert!(kept.place.end <= len, "a text's place within its slice");
      let mut whole_place = kept.clone();
      whole_place.place =
        kept.place.start + segment.slice.start..kept.place.end + segment.slice.start;
      texts.push(whole_place);
    }
  }
  texts
}

/// Every log's kept revisions covered by `segments`' ranges, each once and in order.
fn assert_each_revision_once(segments: &[PushSegment]) {
  let mut covered: std::collections::BTreeMap<String, Vec<u32>> = std::collections::BTreeMap::new();
  for (log, first, end) in segments.iter().flat_map(|segment| &segment.ranges) {
    covered
      .entry(format!("{log:?}"))
      .or_default()
      .extend(*first..*end);
  }
  for (log, revisions) in covered {
    let mut sorted = revisions.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
      sorted, revisions,
      "{log}'s kept revisions each once, in order"
    );
  }
}

/// Main 01a20182's order of 2026-11-22 05:04 (a push whose keeping and a step's least room are past its repository's
/// ceiling is refused typed at its begin, never waited for): the sound lower bound on a step's room the framing tells.
/// Do: begin stock 7.2's changegroup and read its widest full text; take it whole. Expect the widest text a delta
/// against the null base carries (its one hunk's insert) among the decoded revisions, more than nothing, and no more than
/// the longest text a step rebuilt and charged.
#[test]
fn an_intakes_widest_full_text_is_the_least_room_a_step_of_it_takes() {
  let part = stock();
  let decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  let mut groups = vec![
    decoded.group(&decoded.changelog),
    decoded.group(&decoded.manifests),
  ];
  groups.extend(
    decoded
      .files
      .iter()
      .map(|group| decoded.group(&group.revisions)),
  );
  let expected = groups
    .iter()
    .flat_map(|group| group.iter())
    .filter(|revision| revision.base == crate::NULL_NODE)
    .map(|revision| {
      (revision.data.len() as u64).saturating_sub(crate::delta::HUNK_HEADER_LEN as u64)
    })
    .max()
    .unwrap();
  let mut store = store();
  let mut index = HgIndex::new();
  let begun = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut room(),
  )
  .unwrap();
  let widest = begun.widest_full_text();
  begun.abandon(&mut store).unwrap();
  assert!(widest > 0, "stock 7.2's bundle carries whole texts");
  assert_eq!(widest, expected, "the widest whole text the framing tells");
  let (fork, intaken, _) = intake(&part, &mut index, &mut store, &mut room()).unwrap();
  assert!(
    widest <= intaken.longest_step_bytes,
    "{widest} past the longest text a step charged, {}",
    intaken.longest_step_bytes
  );
  fork.release(&mut store).unwrap();
}

/// Main 01a20182's ruling (b1) of 2026-11-22 04:44 (a push's segment changeset's `Record`: record v8, its rows by
/// identity, as an import's segment's). Do: take stock 7.2's changegroup into an empty index cut at [`SEGMENT_BYTES`],
/// writing each segment's record as it is cut and the rest's once every unit is taken; replay the records in order into
/// another empty index over the same content store. Expect more than one record, each a push's; and the replayed
/// index the intake's fork row for row.
#[test]
fn a_pushs_segment_records_replay_in_order_to_its_forks_rows() {
  let part = stock();
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut taking = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap()
  .cutting(SEGMENT_BYTES);
  let mut records = Vec::new();
  let mut recorded = |taking: &mut Intake, store: &ContentStore| {
    while let Some(segment) = taking.take_segment() {
      records.push(whole_record(taking, &segment, 1 << 20, store));
    }
  };
  loop {
    let stepped = taking
      .step(&part.payload, &mut store, &mut admission)
      .unwrap();
    recorded(&mut taking, &store);
    match stepped {
      Stepped::Store => taking.answer_from_fork(&store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  taking.cut_rest();
  recorded(&mut taking, &store);
  let (mut fork, _) = finished(taking);
  assert!(records.len() > 1, "{} records", records.len());
  let mut replayed = HgIndex::new();
  for bytes in &records {
    crate::import::record::replay(bytes, &mut replayed, &mut store).unwrap();
  }
  assert_eq!(rows(&mut replayed, &store), rows(&mut fork, &store));
  replayed.release(&mut store).unwrap();
  fork.release(&mut store).unwrap();
}

/// A changegroup 03 of a line of `n` changesets, the `k`th adding file `f{k}`, its manifest listing every file so far
/// and sent whole against the null base (a full snapshot each), as a whole-history push of a revlog storing snapshots
/// sends them; every revision whole.
fn snapshots_push(n: usize) -> Vec<u8> {
  let paths: Vec<String> = (0..n).map(|k| format!("f{k:03}")).collect();
  adding_files(Line::default(), &paths).0
}

/// Where a line of changesets ends: its last changeset and manifest, and the manifest's lines.
#[derive(Clone, Debug, Default)]
struct Line {
  /// The last changeset.
  changeset: Node,
  /// Its manifest.
  manifest: Node,
  /// The manifest's lines.
  lines: Vec<Vec<u8>>,
}

/// A changegroup 03 of a changeset for each of `paths` after `after`, each adding its file (one whole revision, its
/// text naming its path) to the manifest before it, the manifest sent whole against the null base; and where the line
/// then ends.
fn adding_files(after: Line, paths: &[String]) -> (Vec<u8>, Line) {
  use crate::changegroup::{self as cg, Revision, Version};
  use crate::{NULL_NODE, node};
  let hex = |node: &Node| {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(node, &mut out);
    out
  };
  let whole = |(node, p1, link): (Node, Node, Node), text: &[u8], out: &mut Vec<u8>| {
    let revision = Revision {
      node,
      p1,
      p2: NULL_NODE,
      base: NULL_NODE,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: text,
      sidedata: None,
    };
    cg::put_revision_whole(&revision, Version::V03, out).unwrap();
  };
  let mut line = after;
  let (mut changesets, mut manifests, mut files) = (Vec::new(), Vec::new(), Vec::new());
  for path in paths {
    let path = path.as_bytes().to_vec();
    let text = [b"file ", &path[..], b"\n"].concat();
    let file = node::compute(&NULL_NODE, &NULL_NODE, &text).unwrap();
    line
      .lines
      .push([&path[..], b"\0", &hex(&file), b"\n"].concat());
    line.lines.sort();
    let manifest_text = line.lines.concat();
    let manifest_node = node::compute(&line.manifest, &NULL_NODE, &manifest_text).unwrap();
    let changeset_text = [
      &hex(&manifest_node)[..],
      b"\ntest\n0 0\n",
      &path,
      b"\n\nchange",
    ]
    .concat();
    let changeset_node = node::compute(&line.changeset, &NULL_NODE, &changeset_text).unwrap();
    changesets.push((changeset_node, line.changeset, changeset_text));
    manifests.push((manifest_node, line.manifest, manifest_text, changeset_node));
    files.push((path, file, text, changeset_node));
    (line.changeset, line.manifest) = (changeset_node, manifest_node);
  }
  let mut out = Vec::new();
  for (node, p1, text) in &changesets {
    whole((*node, *p1, *node), text, &mut out);
  }
  cg::put_end(&mut out);
  for (node, p1, text, link) in &manifests {
    whole((*node, *p1, *link), text, &mut out);
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  files.sort_by(|left, right| left.0.cmp(&right.0));
  for (path, node, text, link) in &files {
    cg::put_name(path, &mut out).unwrap();
    whole((*node, NULL_NODE, *link), text, &mut out);
    cg::put_end(&mut out);
  }
  cg::put_end(&mut out);
  (out, line)
}

/// What taking `payload` (a changegroup 03) whole into an empty index kept charged to its admission past its begin, and
/// what its bookkeeping told at the begin.
fn kept_and_told(payload: &[u8]) -> (u64, u64) {
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap();
  let (after_begin, told) = (admission.left(), intake.bookkeeping());
  while more(&intake.step(payload, &mut store, &mut admission).unwrap()) {}
  let (fork, _) = finished(intake);
  fork.release(&mut store).unwrap();
  (after_begin - admission.left(), told)
}

/// Main 01a20182's order of 2026-11-22 05:13 (w-interop's whole-history push of hg: 1.37 GB held, the bulk each whole or
/// null-base manifest's every line, kept for the files' check once a snapshot). Do: take a line of 60 changesets whose
/// manifests are each a full snapshot, then of 120. Expect what the intake kept, and what its bookkeeping told, to grow
/// with the changesets (twice the line, less than three times the keeping): each manifest's (path, node) kept once
/// across the push, never a copy a snapshot (which grows with their square, four times); and the bookkeeping covering
/// the keeping. Red before: a snapshot's every line kept.
#[test]
fn a_push_of_many_whole_manifest_snapshots_keeps_one_copy_of_their_entries() {
  let (short_kept, short_told) = kept_and_told(&snapshots_push(60));
  let (long_kept, long_told) = kept_and_told(&snapshots_push(120));
  println!("kept {short_kept} then {long_kept}, told {short_told} then {long_told}");
  assert!(
    long_kept <= long_told,
    "kept {long_kept} of {long_told} told"
  );
  assert!(
    long_kept * 2 < short_kept * 5 && long_told * 2 < short_told * 5,
    "kept {short_kept} then {long_kept}, told {short_told} then {long_told}: past linear in the changesets"
  );
}

/// `payload`, a changegroup 03, taken into a fork of `index` cut at every kept text, each segment's record written as it
/// is cut and the rest's once every unit is taken, each store want answered from the fork; the records, and the fork,
/// which holds their contents (as a push's fork holds them to its entry), and what the take brought.
fn segment_records_over(
  payload: &[u8],
  index: &mut HgIndex,
  store: &mut ContentStore,
) -> (Vec<Vec<u8>>, HgIndex, Intaken) {
  let mut admission = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload),
    index,
    store,
    &mut admission,
  )
  .unwrap()
  .cutting(1);
  let mut records = Vec::new();
  let mut recorded = |taking: &mut Intake, store: &ContentStore| {
    while let Some(segment) = taking.take_segment() {
      records.push(whole_record(taking, &segment, 1 << 20, store));
    }
  };
  loop {
    let stepped = taking.step(payload, store, &mut admission).unwrap();
    recorded(&mut taking, store);
    match stepped {
      Stepped::More => {}
      Stepped::Store => taking.answer_from_fork(store),
      _ => break,
    }
  }
  taking.cut_rest();
  recorded(&mut taking, store);
  let (fork, intaken) = finished(taking);
  (records, fork, intaken)
}

/// Main 01a20182's ruling of 2026-11-22 06:57 (a push lands its segments apart from its repository's turn, which it
/// takes only for its entry's commit, so another push may land between its segments and its entry). Do: land a line of
/// four changesets, each adding a file; over it, cut a push of three more into segments and write their records; land
/// another push of one changeset over the same line meanwhile; replay the first push's records onto the index as that
/// left it. Expect every manifest the first push brought held and reading as its fork read it (some kept as a delta
/// against the manifest before it, A-729), though the other push's manifest now stands before it. Red before: a record
/// kept a manifest's stored delta by its base's number, the one before it, which the other push's manifest took.
#[test]
fn a_pushs_segments_replay_onto_an_index_another_push_moved_their_bases_by_node() {
  let names =
    |range: core::ops::Range<usize>| range.map(|k| format!("f{k:03}")).collect::<Vec<_>>();
  let (first, line) = adding_files(Line::default(), &names(0..4));
  let mut store = store();
  let (mut index, _, _) = taken_counting(&first, &mut HgIndex::new(), &mut store);
  let held = index.len(&store, Log::Manifest);
  let (pushed, _) = adding_files(line.clone(), &names(4..7));
  let (other, _) = adding_files(line, &names(9..10));
  let (records, fork, _) = segment_records_over(&pushed, &mut index, &mut store);
  assert!(records.len() > 1, "{} records", records.len());
  let (moved, _, _) = taken_counting(&other, &mut index, &mut store);
  core::mem::replace(&mut index, moved)
    .release(&mut store)
    .unwrap();
  for bytes in &records {
    crate::import::record::replay(bytes, &mut index, &mut store).unwrap();
  }
  let mut deltas = 0;
  for rev in held..fork.len(&store, Log::Manifest) {
    let row = fork.revision(&store, Log::Manifest, rev).expect("its row");
    deltas += usize::from(row.base != crate::index::NONE);
    let at = index.rev(&store, Log::Manifest, &row.node).expect("held");
    assert_eq!(
      index.revision_text(&store, Log::Manifest, at),
      fork.revision_text(&store, Log::Manifest, rev),
      "manifest {rev}, replayed at {at}"
    );
  }
  assert!(deltas > 0, "the push kept a manifest as a delta");
  index.release(&mut store).unwrap();
  fork.release(&mut store).unwrap();
}

/// Main 01a20182's ruling of 2026-11-22 07:32 (staging: a push's fork made stale by another push's landing is re-based
/// before its entry, and a restart replays its segments' records over the index as it stood: the two must agree). Do:
/// over a line of four changesets each adding a file, cut a push of three more into segments and write their records;
/// land another push of one changeset over the same line; re-base the first push's fork onto the index that left
/// (`Rebase`), and, apart, replay its records onto the same index. Expect the two indexes row for row the same, the
/// re-based one holding the push.
#[test]
fn a_stale_forks_re_base_and_its_segments_replay_make_the_same_index() {
  let names =
    |range: core::ops::Range<usize>| range.map(|k| format!("f{k:03}")).collect::<Vec<_>>();
  let (first, line) = adding_files(Line::default(), &names(0..4));
  let mut store = store();
  let (mut index, _, _) = taken_counting(&first, &mut HgIndex::new(), &mut store);
  let (pushed, _) = adding_files(line.clone(), &names(4..7));
  let (other, _) = adding_files(line, &names(9..10));
  let (records, stale, intaken) = segment_records_over(&pushed, &mut index, &mut store);
  let (moved, _, _) = taken_counting(&other, &mut index, &mut store);
  core::mem::replace(&mut index, moved)
    .release(&mut store)
    .unwrap();
  let mut replayed = index.fork(&mut store).unwrap();
  for bytes in &records {
    crate::import::record::replay(bytes, &mut replayed, &mut store).unwrap();
  }
  let rebase = super::Rebase::begin(stale, &intaken, &mut index, &mut store)
    .ok()
    .unwrap();
  let (mut rebased, again) = rebased(rebase, &mut store);
  assert_eq!(again.changesets.len(), 3, "{again:?}");
  assert_eq!(rows(&mut rebased, &store), rows(&mut replayed, &store));
  for held in [rebased, replayed, index] {
    held.release(&mut store).unwrap();
  }
}

/// Goal 93 (main's ruling of 2026-11-23 16:29: attribute a push's long steps by the kind of unit each takes;
/// `crates/hg/examples/intake_steps.rs` reads it). Do: take stock 7.2's bundle a step at a time, reading before each
/// step the kind of unit it takes. Expect the kinds in the intake's order, each a run with no kind coming back once
/// left: the changelog, the manifests, the files, the manifests' presence, the files', then done; and every step's kind
/// one of those (no merge: the stock bundle seals nothing in the tests' window).
#[test]
fn each_step_names_the_kind_of_unit_it_takes_in_the_intakes_order() {
  let part = stock();
  let (mut index, mut store) = (HgIndex::new(), store());
  let mut admission = room();
  let mut intake = Intake::begin(
    (part.version, &part.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap();
  let mut kinds: Vec<&'static str> = Vec::new();
  loop {
    let unit = intake.unit();
    if kinds.last() != Some(&unit) {
      kinds.push(unit);
    }
    match intake
      .step(&part.payload, &mut store, &mut admission)
      .unwrap()
    {
      Stepped::Store => intake.answer_from_fork(&store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  kinds.push(intake.unit());
  assert_eq!(
    kinds,
    [
      "changelog",
      "manifest",
      "file",
      "manifests-present",
      "files-present",
      "done"
    ]
  );
  let (fork, _) = finished(intake);
  fork.release(&mut store).unwrap();
}

/// `segment`'s record, written by `intake` a step at a time to its end (as the daemon writes it, a turn's steps at a time).
fn whole_record(
  intake: &Intake,
  segment: &PushSegment,
  room: u64,
  store: &ContentStore,
) -> Vec<u8> {
  let mut writer = intake.record_writer(segment, room).unwrap();
  while intake.record_step(&mut writer, store).unwrap() {}
  writer.finish().unwrap()
}

/// Bundle and raw revision texts built by [`unlanded_manifest_jump_bundle`].
struct JumpBundle {
  payload: Vec<u8>,
  changesets: std::collections::BTreeMap<Node, Vec<u8>>,
  manifests: std::collections::BTreeMap<Node, Vec<u8>>,
}

/// One landed revision entry: its content identity and full text.
type LandedRow = ([u8; 32], Vec<u8>);

/// Simulated landed changeset store for [`a_manifest_delta_on_an_unlanded_segment_base_over_a_let_go_ancestor_resolves`].
#[derive(Default)]
struct SimulatedLandedDisk {
  by_log_node: std::collections::BTreeMap<(Vec<u8>, Node), LandedRow>,
  by_id: std::collections::BTreeMap<[u8; 32], Vec<u8>>,
  let_go_manifests: usize,
}

impl SimulatedLandedDisk {
  /// Records and lets go `seg` while fewer than 2 manifests have landed.
  fn land_segment(&mut self, seg: &PushSegment, bundle: &mut JumpBundle, store: &mut ContentStore) {
    if self.let_go_manifests >= 2 {
      return;
    }
    for kept in &seg.texts {
      let raw = if kept.path == super::MANIFEST_PATH {
        bundle.manifests.remove(&kept.node)
      } else {
        bundle.changesets.get(&kept.node).cloned()
      };
      if let Some(raw) = raw {
        self.by_id.insert(kept.identity, raw.clone());
        self
          .by_log_node
          .insert((kept.path.clone(), kept.node), (kept.identity, raw));
      }
    }
    for c in &seg.contents {
      if c.path == super::MANIFEST_PATH {
        self.let_go_manifests += 1;
      }
      for id in c.identities() {
        let _ = store.let_go_object_landed(id, &|_| None);
      }
    }
  }

  /// Answers `intake`'s pending store wants strictly from landed segments.
  fn answer(&self, intake: &mut Intake) {
    use crate::render::{StoreWants, StoredPlace, StoredRevision, Want};
    while let Some(want) = intake.wants().cloned() {
      match want {
        Want::Rows { logs } => {
          let rows = logs
            .into_iter()
            .map(|(path, nodes)| {
              nodes
                .into_iter()
                .map(|n| {
                  self
                    .by_log_node
                    .get(&(path.clone(), n))
                    .map(|(id, raw)| StoredRevision {
                      text: *id,
                      base: None,
                      place: StoredPlace {
                        payload: *id,
                        offset: 0,
                        len: raw.len() as u64,
                        chunk: false,
                      },
                    })
                })
                .collect()
            })
            .collect();
          intake.give_rows(rows);
        }
        Want::Texts { texts, .. } => {
          let found = texts
            .into_iter()
            .filter_map(|id| self.by_id.get(&id).cloned())
            .collect();
          intake.give_texts(found);
        }
        Want::Chunks { .. } => panic!("unexpected chunks want"),
      }
    }
  }
}

/// Builds a 5-revision cg03 bundle where m0..m3 are whole manifests (stored as deltas in HgIndex)
/// and m4 is encoded as a changegroup delta referencing m2 (jumping back over m3).
fn unlanded_manifest_jump_bundle() -> JumpBundle {
  use crate::changegroup::{self as cg, Revision, Version};
  use crate::{NULL_NODE, delta, node};
  let hex = |n: &Node| {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(n, &mut out);
    out
  };
  let whole = |(n, p1, link): (Node, Node, Node), text: &[u8], out: &mut Vec<u8>| {
    let rev = Revision {
      node: n,
      p1,
      p2: NULL_NODE,
      base: NULL_NODE,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: text,
      sidedata: None,
    };
    cg::put_revision_whole(&rev, Version::V03, out).unwrap();
  };
  let mut lines_vec: Vec<Vec<u8>> = (0..20)
    .map(|i| {
      let body = format!("init-{i}\n").into_bytes();
      let fnode = node::compute(&NULL_NODE, &NULL_NODE, &body).unwrap();
      [format!("base{i:02}").as_bytes(), b"\0", &hex(&fnode), b"\n"].concat()
    })
    .collect();
  let mut files_to_send: Vec<(Vec<u8>, Node, Vec<u8>, Node)> = Vec::new();
  let (mut cs_list, mut mf_list) = (Vec::new(), Vec::new());
  let (mut prev_cs, mut prev_mf) = (NULL_NODE, NULL_NODE);
  for step in 0..5usize {
    let path = format!("step{step}.txt").into_bytes();
    let body = format!("step-{step}\n").into_bytes();
    let fnode = node::compute(&NULL_NODE, &NULL_NODE, &body).unwrap();
    if step == 0 {
      for i in 0..20 {
        let bp = format!("base{i:02}").into_bytes();
        let bb = format!("init-{i}\n").into_bytes();
        let bn = node::compute(&NULL_NODE, &NULL_NODE, &bb).unwrap();
        files_to_send.push((bp, bn, bb, NULL_NODE));
      }
    }
    lines_vec.push([&path[..], b"\0", &hex(&fnode), b"\n"].concat());
    lines_vec.sort();
    let mf_text = lines_vec.concat();
    let mf_node = node::compute(&prev_mf, &NULL_NODE, &mf_text).unwrap();
    let cs_text = [&hex(&mf_node)[..], b"\ntest\n0 0\n", &path, b"\n\nstep"].concat();
    let cs_node = node::compute(&prev_cs, &NULL_NODE, &cs_text).unwrap();
    if step == 0 {
      for item in &mut files_to_send {
        item.3 = cs_node;
      }
    }
    files_to_send.push((path, fnode, body, cs_node));
    cs_list.push((cs_node, prev_cs, cs_text));
    mf_list.push((mf_node, prev_mf, mf_text, cs_node));
    (prev_cs, prev_mf) = (cs_node, mf_node);
  }
  let mut payload = Vec::new();
  for (n, p1, text) in &cs_list {
    whole((*n, *p1, *n), text, &mut payload);
  }
  cg::put_end(&mut payload);
  for (idx, (n, p1, text, link)) in mf_list.iter().enumerate() {
    if idx == 4 {
      let mut patch = Vec::new();
      delta::encode_lines(&mf_list[2].2, text, &mut patch).unwrap();
      let rev = Revision {
        node: *n,
        p1: *p1,
        p2: NULL_NODE,
        base: mf_list[2].0,
        link: *link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &patch,
        sidedata: None,
      };
      cg::put_revision(&rev, Version::V03, &mut payload).unwrap();
    } else {
      whole((*n, *p1, *link), text, &mut payload);
    }
  }
  cg::put_end(&mut payload);
  cg::put_end(&mut payload);
  files_to_send.sort_by(|a, b| a.0.cmp(&b.0));
  for (path, n, body, link) in &files_to_send {
    cg::put_name(path, &mut payload).unwrap();
    whole((*n, NULL_NODE, *link), body, &mut payload);
    cg::put_end(&mut payload);
  }
  cg::put_end(&mut payload);
  JumpBundle {
    payload,
    changesets: cs_list.into_iter().map(|(n, _, t)| (n, t)).collect(),
    manifests: mf_list.into_iter().map(|(n, _, t, _)| (n, t)).collect(),
  }
}

/// Goal 93 C1 (1) / Wave 5C regression test: a manifest delta in an unlanded segment whose base
/// was also added in that same unlanded segment (not `self.last`), resting on a delta chain whose
/// ancestor was landed and let go in an earlier segment. Do: cut Segment 1 after `m1`, simulate
/// landing Segment 1 into `vcs_disk` and letting go its manifest windows, then continue taking
/// `m2`, `m3`, and `m4` (where `m4` deltas against unlanded `m2`) while answering `StoreWants`
/// strictly from landed segments. Expect intake to walk back to the landed let-go ancestor `m1`,
/// fetch `m1` from `vcs_disk`, apply `m2`'s resident delta, and accept the entire push.
#[test]
fn a_manifest_delta_on_an_unlanded_segment_base_over_a_let_go_ancestor_resolves() {
  let mut bundle = unlanded_manifest_jump_bundle();
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, &bundle.payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap()
  .cutting(2_000);
  let mut disk = SimulatedLandedDisk::default();
  loop {
    let stepped = intake
      .step(&bundle.payload, &mut store, &mut admission)
      .expect("intake must resolve unlanded delta over let-go ancestor");
    while let Some(seg) = intake.take_segment() {
      disk.land_segment(&seg, &mut bundle, &mut store);
    }
    match stepped {
      Stepped::More => {}
      Stepped::Store => disk.answer(&mut intake),
      Stepped::Done => break,
      Stepped::Wanted(_) => panic!("payload is whole"),
    }
  }
  assert!(
    disk.let_go_manifests > 0,
    "at least one manifest was let go"
  );
  let (fork, intaken) = finished(intake);
  assert_eq!(intaken.changesets.len(), 5);
  fork.release(&mut store).unwrap();
}

/// Goal 93, C1 (1) P4 (main's ruling of 2026-11-23 20:53: the changelog's and the manifests' texts off the content
/// store, the push's intake reading one not at hand through the changeset store). Do: take stock 7.2's bundle into a
/// repository; make a changeset over its tip (`push::made`, its revisions whole against the null base, as a client's
/// push of one changeset); save every changeset's and manifest's text; let go every object those rows name; take the
/// made changegroup into a fork of the repository through the intake, its asks of a log's text answered from what was
/// saved (a file's from the fork). Expect: objects let go; the intake done, the made changeset in its fork; the
/// manifest it is kept as a delta against asked of the store (`Intaken::log_texts_asked`). Red before: refused
/// `Unread`, the previous manifest read from the content store (the edge red's `Index(Unread { rev: 5 })`).
#[test]
fn a_pushs_intake_reads_a_manifest_let_go_from_the_changeset_store() {
  use crate::push::made::{Authored, CHANGEGROUP_VERSION, Change, changegroup, made};
  use std::collections::BTreeMap;
  let mut store = store();
  let mut empty = HgIndex::new();
  let (mut repository, _, _) = intake(&stock(), &mut empty, &mut store, &mut room()).unwrap();
  let tip = {
    let len = repository.len(&store, Log::Changelog);
    repository.changeset(&store, len - 1).unwrap().node
  };
  let authored = Authored {
    user: b"Client <c@example.com>",
    seconds: 1,
    branch: b"default",
    message: b"one more",
  };
  let change = [Change {
    path: b"one-more.txt",
    after: Some((b"one more\n", crate::manifest::Flag::Regular)),
    copied_from: None,
  }];
  let verified = made(
    &crate::push::held::IndexHeld::new(&repository, &store),
    tip,
    &change,
    &authored,
    &mut room(),
  )
  .unwrap();
  let payload = changegroup(&verified, &mut room()).unwrap();
  let mut saved: BTreeMap<(Vec<u8>, Node), Vec<u8>> = BTreeMap::new();
  let mut objects = Vec::new();
  for rev in 0..repository.len(&store, Log::Changelog) {
    let row = repository.changeset(&store, rev).unwrap();
    let text = store.object_bytes(&row.text, row.len).unwrap();
    saved.insert((super::CHANGELOG_PATH.to_vec(), row.node), text);
    objects.push(row.text);
  }
  for rev in 0..repository.len(&store, Log::Manifest) {
    let row = repository.revision(&store, Log::Manifest, rev).unwrap();
    let text = repository
      .revision_text(&store, Log::Manifest, rev)
      .unwrap();
    saved.insert((super::MANIFEST_PATH.to_vec(), row.node), text);
    objects.push(row.bytes);
  }
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  let mut intake = Intake::begin(
    (CHANGEGROUP_VERSION, &payload),
    &mut repository,
    &mut store,
    &mut room(),
  )
  .unwrap();
  let mut admission = room();
  loop {
    match intake.step(&payload, &mut store, &mut admission).unwrap() {
      Stepped::Store => match intake.asked_text() {
        Some(asked) if saved.contains_key(&asked) => intake.answer_text(saved.get(&asked).cloned()),
        _ => intake.answer_from_fork(&store),
      },
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  let (mut fork, intaken) = finished(intake);
  let made_node = verified.changesets[0].node;
  assert!(
    fork.rev(&store, Log::Changelog, &made_node).is_some(),
    "the made changeset taken"
  );
  assert!(intaken.log_texts_asked > 0, "a manifest asked of the store");
  let _ = fork.rows();
}

/// The stock bundle taken into a repository and a made changeset over its tip taken into a fork of it (a client's push
/// of one changeset); every changeset's and manifest's text of the repository saved by (log path, node) and the objects
/// their rows name let go: the repository, the push's fork and what it brought, and what was saved.
#[allow(clippy::type_complexity)]
fn a_push_over_a_let_go_repository(
  store: &mut ContentStore,
) -> (
  HgIndex,
  HgIndex,
  Intaken,
  std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>>,
) {
  use crate::push::made::{Authored, Change, changegroup, made};
  let mut empty = HgIndex::new();
  let (mut repository, _, _) = intake(&stock(), &mut empty, store, &mut room()).unwrap();
  let tip = {
    let len = repository.len(store, Log::Changelog);
    repository.changeset(store, len - 1).unwrap().node
  };
  let authored = Authored {
    user: b"Client <c@example.com>",
    seconds: 1,
    branch: b"default",
    message: b"one more",
  };
  let change = [Change {
    path: b"one-more.txt",
    after: Some((b"one more\n", crate::manifest::Flag::Regular)),
    copied_from: None,
  }];
  let verified = made(
    &crate::push::held::IndexHeld::new(&repository, store),
    tip,
    &change,
    &authored,
    &mut room(),
  )
  .unwrap();
  let payload = changegroup(&verified, &mut room()).unwrap();
  let mut pushing = Intake::begin(
    (crate::push::made::CHANGEGROUP_VERSION, &payload),
    &mut repository,
    store,
    &mut room(),
  )
  .unwrap();
  let mut admission = room();
  loop {
    match pushing.step(&payload, store, &mut admission).unwrap() {
      Stepped::Store => pushing.answer_from_fork(store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  let (pushed, intaken) = finished(pushing);
  let mut saved = std::collections::BTreeMap::new();
  let mut objects = Vec::new();
  for rev in 0..repository.len(store, Log::Changelog) {
    let row = repository.changeset(store, rev).unwrap();
    saved.insert(
      (super::CHANGELOG_PATH.to_vec(), row.node),
      store.object_bytes(&row.text, row.len).unwrap(),
    );
    objects.push(row.text);
  }
  for rev in 0..repository.len(store, Log::Manifest) {
    let row = repository.revision(store, Log::Manifest, rev).unwrap();
    saved.insert(
      (super::MANIFEST_PATH.to_vec(), row.node),
      repository.revision_text(store, Log::Manifest, rev).unwrap(),
    );
    objects.push(row.bytes);
  }
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  (repository, pushed, intaken, saved)
}

/// Goal 93, C1 (1) (main's ruling of 2026-11-24 02:55: a stale re-base reads a manifest's text not at hand through the
/// changeset store, as the intake does). Do: push a made changeset over the stock bundle's repository into a fork; let
/// go every changeset's and manifest's object of the repository; re-base the push's fork onto the repository, its asks
/// answered from what was saved. Expect: the push's changeset re-based into the new fork, its manifest's text the same
/// as in the stale fork, and texts asked of the store. Red before: refused, the push's manifest kept as a delta against
/// the repository's tip, whose text was let go (`record::kept` reading its chain).
#[test]
fn a_stale_re_base_reads_a_manifest_let_go_from_the_changeset_store() {
  let mut store = store();
  let (mut repository, stale, intaken, saved) = a_push_over_a_let_go_repository(&mut store);
  let manifest_rev = stale.len(&store, Log::Manifest) - 1;
  let expected = stale
    .revision_text_over(
      &store,
      Log::Manifest,
      manifest_rev,
      &saved_manifests(&saved),
    )
    .unwrap();
  let mut rebase = super::Rebase::begin(stale, &intaken, &mut repository, &mut store)
    .ok()
    .unwrap();
  loop {
    match rebase.step(&mut store).unwrap() {
      Stepped::More => {}
      Stepped::Store => {
        let asked = rebase.asked_text().unwrap();
        rebase.answer_text(saved.get(&asked).cloned());
      }
      _ => break,
    }
  }
  let (fork, again) = rebase.finish(&mut store).unwrap();
  assert!(again.log_texts_asked > 0, "texts asked of the store");
  let made_node = intaken.changesets[0];
  assert!(
    fork.rev(&store, Log::Changelog, &made_node).is_some(),
    "the push re-based"
  );
  let rev = fork.len(&store, Log::Manifest) - 1;
  assert_eq!(
    fork.revision_text_over(&store, Log::Manifest, rev, &saved_manifests(&saved)),
    Some(expected)
  );
}

/// The manifests' texts of `saved`, by node.
fn saved_manifests(
  saved: &std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>>,
) -> Vec<(Node, Vec<u8>)> {
  saved
    .iter()
    .filter(|((path, _), _)| path == super::MANIFEST_PATH)
    .map(|((_, node), text)| (*node, text.clone()))
    .collect()
}

/// Goal 93, C1 (1), a guard (main's ruling of 2026-11-24 03:05): a push's segment record names each revision by its
/// contents' identities (`record::write_identity_revision`), reading no text, so it is written whole over a repository
/// whose changesets' and manifests' texts were let go. Do: push a made changeset over the stock bundle's repository into
/// a fork; let go every changeset's and manifest's object of the repository; write the push's segment record of every
/// revision it kept, a step at a time. Expect it written whole. Kept so the invariant holds if that writer ever reads a
/// text: it would be refused `Unreadable` here.
#[test]
fn a_pushs_segment_record_is_written_whole_over_let_go_logs() {
  use crate::import::record::{Source, Writer};
  let mut store = store();
  let (_repository, pushed, intaken, _) = a_push_over_a_let_go_repository(&mut store);
  let ranges: Vec<(Log<'_>, u32, u32)> = intaken
    .logs
    .iter()
    .map(|(log, first)| (super::log_named(log), *first, u32::MAX))
    .collect();
  let mut writer = Writer::begin_segment(Source::Push, &ranges, 1 << 20, false).unwrap();
  while writer.step(&pushed, &store).unwrap() {}
  assert!(writer.finish().is_some(), "the record written whole");
}

/// A made changeset's push over `index`'s tip (`change` its one file), taken into a fork of it: the fork and what it
/// brought.
fn made_push(index: &mut HgIndex, store: &mut ContentStore, change: &[u8]) -> (HgIndex, Intaken) {
  use crate::push::made::{Authored, CHANGEGROUP_VERSION, Change, changegroup, made};
  let tip = {
    let len = index.len(store, Log::Changelog);
    index.changeset(store, len - 1).unwrap().node
  };
  let authored = Authored {
    user: b"Client <c@example.com>",
    seconds: 1,
    branch: b"default",
    message: change,
  };
  let changes = [Change {
    path: change,
    after: Some((change, crate::manifest::Flag::Regular)),
    copied_from: None,
  }];
  let verified = made(
    &crate::push::held::IndexHeld::new(index, store),
    tip,
    &changes,
    &authored,
    &mut room(),
  )
  .unwrap();
  let payload = changegroup(&verified, &mut room()).unwrap();
  let mut pushing =
    Intake::begin((CHANGEGROUP_VERSION, &payload), index, store, &mut room()).unwrap();
  let mut admission = room();
  loop {
    match pushing.step(&payload, store, &mut admission).unwrap() {
      Stepped::Store => pushing.answer_from_fork(store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  finished(pushing)
}

/// `pushed`'s segment record (a push's, naming identities) of every revision `intaken` names.
fn segment_record(pushed: &HgIndex, intaken: &Intaken, store: &ContentStore) -> Vec<u8> {
  use crate::import::record::{Source, Writer};
  let ranges: Vec<(Log<'_>, u32, u32)> = intaken
    .logs
    .iter()
    .map(|(log, first)| (super::log_named(log), *first, u32::MAX))
    .collect();
  let mut writer = Writer::begin_segment(Source::Push, &ranges, 1 << 20, false).unwrap();
  while writer.step(pushed, store).unwrap() {}
  writer.finish().unwrap()
}

/// Every changeset's and manifest's text `indexes` hold, by (log path, node), saved, then every object their rows name
/// let go: what was saved.
fn saved_and_let_go(
  indexes: &[&HgIndex],
  store: &mut ContentStore,
) -> std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>> {
  let mut saved = std::collections::BTreeMap::new();
  let mut objects = Vec::new();
  for index in indexes {
    for rev in 0..index.len(store, Log::Changelog) {
      let row = index.changeset(store, rev).unwrap();
      if let Some(text) = store.object_bytes(&row.text, row.len) {
        saved.insert((super::CHANGELOG_PATH.to_vec(), row.node), text);
      }
      objects.push(row.text);
    }
    for rev in 0..index.len(store, Log::Manifest) {
      let row = index.revision(store, Log::Manifest, rev).unwrap();
      if let Some(text) = index.revision_text(store, Log::Manifest, rev) {
        saved.insert((super::MANIFEST_PATH.to_vec(), row.node), text);
      }
      objects.push(row.bytes);
    }
  }
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  saved
}

/// `record` replayed into `index` a step at a time, every ask answered from `saved`: what was replayed, and each ask's
/// log path with how many texts it asked.
fn replayed_answering(
  record: &[u8],
  index: &mut HgIndex,
  store: &mut ContentStore,
  saved: &std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>>,
) -> (crate::import::record::Replayed, Vec<(Vec<u8>, usize)>) {
  use crate::import::record::Replay;
  let mut replay = Replay::begin(record, index, store).unwrap();
  let mut asks = Vec::new();
  while replay.step(record, store).unwrap() {
    if let Some((path, nodes)) = replay.asked_texts()
      && replay.asking()
    {
      let texts = nodes
        .iter()
        .map(|node| saved.get(&(path.clone(), *node)).cloned())
        .collect();
      asks.push((path, nodes.len()));
      replay.answer_texts(texts);
    }
  }
  (replay.finish(index, store).unwrap(), asks)
}

/// Goal 93, C1 (1) (3)(a) (main's ruling of 2026-11-24 03:17: a replay reads the changesets' texts let go once landed
/// from the changeset store, batched). Do: take the stock bundle into a repository and a made changeset's push into a
/// fork of it; write the push's segment record (identities, base by node); let go every changeset's and manifest's
/// object, the push's too, as a restart finds them after the let-go; replay the record over the repository, the
/// store's asks answered from what was saved. Expect: the push's changeset replayed into the repository; texts asked
/// (`Replayed::texts_asked`, the counter main's round reads). Red before: refused `Unheld`, the changeset's text read
/// from the content store by its identity.
#[test]
fn a_replay_reads_a_changesets_text_let_go_from_the_changeset_store() {
  let mut store = store();
  let mut empty = HgIndex::new();
  let (mut repository, _, _) = intake(&stock(), &mut empty, &mut store, &mut room()).unwrap();
  let (pushed, intaken) = made_push(&mut repository, &mut store, b"one-more.txt");
  let record = segment_record(&pushed, &intaken, &store);
  let saved = saved_and_let_go(&[&repository, &pushed], &mut store);
  let (replayed, asks) = replayed_answering(&record, &mut repository, &mut store, &saved);
  assert!(replayed.texts_asked > 0, "texts asked of the store");
  assert!(
    asks.iter().any(|(path, _)| path == super::CHANGELOG_PATH),
    "a changeset's text asked: {asks:?}"
  );
  assert!(
    repository
      .rev(&store, Log::Changelog, &intaken.changesets[0])
      .is_some(),
    "the push's changeset replayed"
  );
  let _ = pushed;
}

/// Goal 93, C1 (1) (3)(b): a replay over an index another push moved meanwhile keeps a manifest again against the one
/// the index holds last, its base's text and that one's read from the changeset store. Do: take the stock bundle into
/// a repository; take one made changeset's push into a fork and write its segment record; land another made changeset
/// into the repository meanwhile; let go every changeset's and manifest's object; replay the first push's record over
/// the moved repository, its asks answered from what was saved. Expect: the first push's changeset replayed, its
/// manifest's text the one it was pushed with; texts asked. Red before: refused `Unread`, its manifest kept again over
/// a base and a previous manifest let go.
#[test]
fn a_replay_over_a_moved_index_reads_its_manifests_let_go_from_the_changeset_store() {
  let mut store = store();
  let mut empty = HgIndex::new();
  let (mut repository, _, _) = intake(&stock(), &mut empty, &mut store, &mut room()).unwrap();
  let (pushed, intaken) = made_push(&mut repository, &mut store, b"first.txt");
  let record = segment_record(&pushed, &intaken, &store);
  let manifest = pushed.len(&store, Log::Manifest) - 1;
  let expected = pushed
    .revision_text(&store, Log::Manifest, manifest)
    .unwrap();
  let (mut moved, _) = made_push(&mut repository, &mut store, b"meanwhile.txt");
  let saved = saved_and_let_go(&[&repository, &pushed, &moved], &mut store);
  let (replayed, _) = replayed_answering(&record, &mut moved, &mut store, &saved);
  assert!(replayed.texts_asked > 0, "texts asked of the store");
  let rev = moved
    .rev(
      &store,
      Log::Manifest,
      &pushed
        .revision(&store, Log::Manifest, manifest)
        .unwrap()
        .node,
    )
    .unwrap();
  let manifests: Vec<(Node, Vec<u8>)> = saved
    .iter()
    .filter(|((path, _), _)| path == super::MANIFEST_PATH)
    .map(|((_, node), text)| (*node, text.clone()))
    .collect();
  assert_eq!(
    moved.revision_text_over(&store, Log::Manifest, rev, &manifests),
    Some(expected)
  );
}

/// The entries a manifest's delta wrote and its check's refusal, found as its text streams a `piece` at a time
/// (`manifest::Checking` and `delta::Written`): what a manifest taken a window a step reads.
fn streamed_entries(
  text: &[u8],
  revision: &crate::changegroup::Revision<'_>,
  piece: usize,
) -> Result<Vec<(Vec<u8>, Node)>, crate::manifest::Refusal> {
  let every = revision.is_full_text() || revision.base == crate::NULL_NODE;
  let mut checking = crate::manifest::Checking::default();
  let mut written = crate::delta::Written::default();
  let mut found = Vec::new();
  for chunk in text.chunks(piece.max(1)) {
    checking.update(chunk, &mut |range, entry| {
      if every || written.touches(revision.data, range).unwrap() {
        found.push((entry.path.to_vec(), entry.node));
      }
      Ok(())
    })?;
  }
  checking.finish()?;
  Ok(found)
}

/// Goal 93, C1 (2) (main's ruling (B) of 2026-11-24: a manifest taken a window a step; its check and its written entries
/// found as it streams). Do: over manifests and their deltas (line diffs adding, changing and removing entries at the
/// front, middle and end; a whole text; an empty manifest; hostile texts: unended, unsorted, a bad line), read each text
/// fed 1, 7, 64 bytes and whole at a time. Expect the entries the delta wrote, every piece size, equal to those the
/// whole-text reader finds (`written_entries`), and every refusal `manifest::decode`'s.
#[test]
fn a_manifest_read_as_it_streams_finds_what_its_whole_text_finds() {
  use crate::changegroup::Revision;
  let line = |path: &str, seed: u8| {
    let mut out = path.as_bytes().to_vec();
    out.push(0);
    out.extend(core::iter::repeat_n(
      b"0123456789abcdef"[usize::from(seed % 16)],
      40,
    ));
    out.push(b'\n');
    out
  };
  let manifest = |entries: &[(&str, u8)]| -> Vec<u8> {
    entries
      .iter()
      .flat_map(|(path, seed)| line(path, *seed))
      .collect()
  };
  let base = manifest(&[("a", 1), ("b/c", 2), ("d", 3), ("e/f/g", 4), ("z", 5)]);
  let texts = [
    manifest(&[("a", 9), ("b/c", 2), ("d", 3), ("e/f/g", 4), ("z", 5)]),
    manifest(&[
      ("a", 1),
      ("b/c", 2),
      ("c", 7),
      ("d", 3),
      ("e/f/g", 4),
      ("z", 5),
    ]),
    manifest(&[("a", 1), ("b/c", 2), ("e/f/g", 4), ("z", 5)]),
    manifest(&[
      ("a", 1),
      ("b/c", 2),
      ("d", 3),
      ("e/f/g", 4),
      ("z", 6),
      ("zz", 8),
    ]),
    manifest(&[("0", 1), ("a", 1), ("b/c", 3), ("d", 3), ("z", 5)]),
    Vec::new(),
  ];
  let node = [7; 20];
  for text in &texts {
    let mut delta = Vec::new();
    crate::delta::encode_lines(&base, text, &mut delta).unwrap();
    let mut whole = Vec::new();
    crate::delta::encode_full_text(text, &mut whole).unwrap();
    for (data, base_node) in [(&delta, [1; 20]), (&whole, crate::NULL_NODE)] {
      let revision = Revision {
        node,
        p1: [1; 20],
        p2: crate::NULL_NODE,
        base: base_node,
        link: node,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data,
        sidedata: None,
      };
      let expected = super::written_entries(text, &revision).unwrap();
      for piece in [1, 7, 64, text.len().max(1)] {
        assert_eq!(
          streamed_entries(text, &revision, piece),
          Ok(expected.clone()),
          "a piece of {piece}"
        );
      }
    }
  }
  let mut unsorted = manifest(&[("b", 1)]);
  unsorted.extend(line("a", 2));
  let mut unended = manifest(&[("a", 1)]);
  unended.pop();
  let hostile = [
    unsorted,
    unended,
    b"not a manifest line\n".to_vec(),
    b"\n".to_vec(),
  ];
  let revision = Revision {
    node,
    p1: crate::NULL_NODE,
    p2: crate::NULL_NODE,
    base: crate::NULL_NODE,
    link: node,
    flags: 0,
    info: None,
    protocol_flags: 0,
    data: &[],
    sidedata: None,
  };
  for text in &hostile {
    let expected = crate::manifest::decode(text).err();
    assert!(expected.is_some(), "a hostile text refused whole");
    for piece in [1, 7, 64, text.len().max(1)] {
      assert_eq!(
        streamed_entries(text, &revision, piece).err(),
        expected,
        "a piece of {piece}"
      );
    }
  }
}

/// A push of `commits` into an empty repository, each its parents' places among those before it (a merge's two) and the
/// text of file `f` it makes, beside `padding` files `p/NNN` the first commit brings and none changes, so every manifest
/// is long and each differs from its first parent's by `f`'s line: the changegroup in version 03, as stock 7.2 sends a
/// generaldelta repository's (each changeset and padding file whole; each manifest and each revision of `f` a delta
/// against its first parent's, the first whole), and each commit's manifest's text in order.
fn dag_push(commits: &[([Option<usize>; 2], &[u8])], padding: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
  use crate::changegroup::{self as cg, Revision, Version};
  use crate::{NULL_NODE, delta, node};
  let hex = |node: &Node| {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(node, &mut out);
    out
  };
  let pads: Vec<(Vec<u8>, Vec<u8>, Node)> = (0..padding)
    .map(|at| {
      let path = format!("p/{at:04}").into_bytes();
      let text = format!("padding file {at}\n").into_bytes();
      let file = node::compute(&NULL_NODE, &NULL_NODE, &text).unwrap();
      (path, text, file)
    })
    .collect();
  let mut made: Vec<Made> = Vec::new();
  let mut out = Vec::new();
  let (mut manifests, mut files) = (Vec::new(), Vec::new());
  for (at, (parents, text)) in commits.iter().enumerate() {
    let of = |parent: Option<usize>| parent.and_then(|parent| made.get(parent));
    let (first, second) = (of(parents[0]), of(parents[1]));
    let node_of = |made: Option<&Made>, pick: usize| {
      made.map_or(NULL_NODE, |made| [made.0, made.1, made.2][pick])
    };
    let file = node::compute(&node_of(first, 2), &node_of(second, 2), text).unwrap();
    let mut manifest_text = [&b"f\0"[..], &hex(&file), b"\n"].concat();
    for (path, _, pad) in &pads {
      manifest_text.extend_from_slice(&[&path[..], b"\0", &hex(pad), b"\n"].concat());
    }
    let manifest = node::compute(&node_of(first, 1), &node_of(second, 1), &manifest_text).unwrap();
    let changeset_text = [
      &hex(&manifest)[..],
      format!("\ntest\n0 0\nf\n\ncommit {at}").as_bytes(),
    ]
    .concat();
    let changeset =
      node::compute(&node_of(first, 0), &node_of(second, 0), &changeset_text).unwrap();
    let whole = Revision {
      node: changeset,
      p1: node_of(first, 0),
      p2: node_of(second, 0),
      base: NULL_NODE,
      link: changeset,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: &changeset_text,
      sidedata: None,
    };
    cg::put_revision_whole(&whole, Version::V03, &mut out).unwrap();
    let based = |pick: usize, text: &[u8]| -> (Node, Vec<u8>) {
      match first {
        None => {
          let mut data = Vec::new();
          delta::encode_full_text(text, &mut data).unwrap();
          (NULL_NODE, data)
        }
        Some(first) => {
          let base_text = if pick == 1 { &first.3 } else { &first.4 };
          let mut data = Vec::new();
          delta::encode_lines(base_text, text, &mut data).unwrap();
          ([first.0, first.1, first.2][pick], data)
        }
      }
    };
    let (manifest_base, manifest_data) = based(1, &manifest_text);
    manifests.push((
      manifest,
      node_of(first, 1),
      node_of(second, 1),
      manifest_base,
      manifest_data,
      changeset,
    ));
    let (file_base, file_data) = based(2, text);
    files.push((
      file,
      node_of(first, 2),
      node_of(second, 2),
      file_base,
      file_data,
      changeset,
    ));
    made.push((changeset, manifest, file, manifest_text, text.to_vec()));
  }
  cg::put_end(&mut out);
  let put = |(node, p1, p2, base, data, link): &(Node, Node, Node, Node, Vec<u8>, Node),
             out: &mut Vec<u8>| {
    let revision = Revision {
      node: *node,
      p1: *p1,
      p2: *p2,
      base: *base,
      link: *link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data,
      sidedata: None,
    };
    cg::put_revision(&revision, Version::V03, out).unwrap();
  };
  for manifest in &manifests {
    put(manifest, &mut out);
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  cg::put_name(b"f", &mut out).unwrap();
  for file in &files {
    put(file, &mut out);
  }
  cg::put_end(&mut out);
  let first_changeset = made.first().map_or(NULL_NODE, |made| made.0);
  for (path, text, pad) in &pads {
    cg::put_name(path, &mut out).unwrap();
    let mut data = Vec::new();
    delta::encode_full_text(text, &mut data).unwrap();
    put(
      &(*pad, NULL_NODE, NULL_NODE, NULL_NODE, data, first_changeset),
      &mut out,
    );
    cg::put_end(&mut out);
  }
  cg::put_end(&mut out);
  (out, made.into_iter().map(|made| made.3).collect())
}

/// Goal 93, C1 (2) (main's ruling (B): a manifest base read in ranges over its chain, never whole). Do: push eight
/// commits on a line, each changing file `f` beside 40 padding files, so each manifest is kept as a delta against the
/// one before it ([`dag_push`]); read
/// every manifest of the fork through its chain (`chain_read::Chain`) front to back in pieces of 1, 7 and 64 bytes,
/// and again in pieces with gaps skipped between them. Expect each text the index's own (`HgIndex::revision_text`), and
/// each skipped read the same bytes at the same places; at least one chain more than its whole text.
#[test]
fn a_manifest_chain_read_in_ranges_is_its_text() {
  use crate::delta::BaseRead;
  use crate::push::chain_read::{Chain, Reading};
  use crate::read::to_u64;
  let commits: Vec<([Option<usize>; 2], Vec<u8>)> = (0..8)
    .map(|at: usize| {
      (
        [at.checked_sub(1), None],
        format!("f at {at}\n").into_bytes(),
      )
    })
    .collect();
  let commits: Vec<([Option<usize>; 2], &[u8])> = commits
    .iter()
    .map(|(parents, text)| (*parents, text.as_slice()))
    .collect();
  let (payload, _) = dag_push(&commits, 40);
  let mut store = store();
  let (fork, _, _) = taken_counting(&payload, &mut HgIndex::new(), &mut store);
  let mut longest_chain = 0usize;
  for rev in 0..fork.len(&store, Log::Manifest) {
    let text = fork.revision_text(&store, Log::Manifest, rev).unwrap();
    let chain = Chain::of(&fork, &store, rev, Default::default()).unwrap();
    assert_eq!(chain.len(), to_u64(text.len()));
    longest_chain = longest_chain.max(usize::from(chain.held() > 0));
    for piece in [1usize, 7, 64] {
      let mut cursor = crate::push::chain_read::Cursor::default();
      let mut reading = Reading {
        chain: &chain,
        cursor: &mut cursor,
        store: &store,
      };
      let mut read = Vec::new();
      let mut at = 0u64;
      while at < reading.len() {
        let n = usize::try_from(reading.len() - at).unwrap().min(piece);
        reading.read_into(at, n, &mut read).unwrap();
        at += to_u64(n);
      }
      assert_eq!(read, text, "manifest {rev} in pieces of {piece}");
      let mut cursor = crate::push::chain_read::Cursor::default();
      let mut reading = Reading {
        chain: &chain,
        cursor: &mut cursor,
        store: &store,
      };
      let mut at = 0u64;
      while at < reading.len() {
        let n = usize::try_from(reading.len() - at).unwrap().min(piece);
        let mut got = Vec::new();
        reading.read_into(at, n, &mut got).unwrap();
        let from = usize::try_from(at).unwrap();
        assert_eq!(got, text[from..from + n], "manifest {rev} at {at}");
        at += to_u64(n) * 2;
      }
    }
  }
  assert_eq!(
    longest_chain, 1,
    "a manifest kept as a delta over its chain"
  );
}

/// Each manifest's text the fork reads back, in log order.
fn manifest_texts(fork: &HgIndex, store: &ContentStore) -> Vec<Vec<u8>> {
  (0..fork.len(store, Log::Manifest))
    .map(|rev| fork.revision_text(store, Log::Manifest, rev).unwrap())
    .collect()
}

/// Goal 93, C1 (2) (main's ruling (B') of 2026-11-24, its red and oracle 1). Do: push 12 commits on a line, each changing
/// file `f` beside 300 padding files, so each manifest is several of the tests' windows long (4 KiB), sent as a delta
/// against the one before. Expect every manifest's text read back as it was made, and the text the intake held at once
/// within four windows and three lines (the window it makes, the one it hashes, and its diff's base and run: a window and
/// a line each). Red before: each manifest rebuilt whole beside its base's text and the text kept last.
#[test]
fn a_line_of_long_manifests_is_taken_within_the_window_bound() {
  let commits: Vec<([Option<usize>; 2], Vec<u8>)> = (0..12)
    .map(|at: usize| {
      (
        [at.checked_sub(1), None],
        format!("f at {at}\n").into_bytes(),
      )
    })
    .collect();
  let commits: Vec<([Option<usize>; 2], &[u8])> = commits
    .iter()
    .map(|(parents, text)| (*parents, text.as_slice()))
    .collect();
  let (payload, texts) = dag_push(&commits, 300);
  let window = 1 << 12;
  assert!(texts[0].len() > 3 * window, "a manifest of several windows");
  let mut store = ContentStore::new(1 << 30, window).unwrap();
  let (fork, intaken, _) = taken_counting(&payload, &mut HgIndex::new(), &mut store);
  assert_eq!(
    manifest_texts(&fork, &store),
    texts,
    "each manifest as made"
  );
  let line = texts[0]
    .split(|byte| *byte == b'\n')
    .map(<[u8]>::len)
    .max()
    .unwrap()
    + 1;
  let bound = u64::try_from(4 * window + 3 * line).unwrap();
  assert!(
    intaken.most_text_held <= bound,
    "held {} of text at once, past {bound}",
    intaken.most_text_held
  );
  assert_eq!(
    intaken.manifests_kept_whole_bytes,
    u64::try_from(texts[0].len()).unwrap(),
    "only the first kept whole"
  );
}

/// Goal 93, C1 (2) (main's ruling (B'), oracle 1, merges): a merge's manifest is a delta against its first parent's,
/// which is not the manifest the fork holds last, so its row is its diff against that last one. Do: push two branches
/// off a root, each changing `f` beside 40 padding files, merged twice; then replay the push's segment records into
/// another index. Expect every manifest's text read back as it was made, the merges kept as diffs (nothing kept whole but
/// the root), and the replay's rows the fork's, row for row.
#[test]
fn a_merge_heavy_push_keeps_its_manifests_as_diffs_and_replays_to_its_rows() {
  let commits: [([Option<usize>; 2], &[u8]); 8] = [
    ([None, None], b"root\n"),
    ([Some(0), None], b"left 1\n"),
    ([Some(0), None], b"right 1\n"),
    ([Some(1), Some(2)], b"merged 1\n"),
    ([Some(1), None], b"left 2\n"),
    ([Some(2), None], b"right 2\n"),
    ([Some(5), Some(4)], b"merged 2\n"),
    ([Some(6), Some(3)], b"merged both\n"),
  ];
  let (payload, texts) = dag_push(&commits, 40);
  let mut store = store();
  let mut index = HgIndex::new();
  let mut admission = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, &payload),
    &mut index,
    &mut store,
    &mut admission,
  )
  .unwrap()
  .cutting(SEGMENT_BYTES);
  let mut records = Vec::new();
  loop {
    let stepped = taking.step(&payload, &mut store, &mut admission).unwrap();
    while let Some(segment) = taking.take_segment() {
      records.push(whole_record(&taking, &segment, 1 << 20, &store));
    }
    match stepped {
      Stepped::Store => taking.answer_from_fork(&store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  taking.cut_rest();
  while let Some(segment) = taking.take_segment() {
    records.push(whole_record(&taking, &segment, 1 << 20, &store));
  }
  let (mut fork, intaken) = finished(taking);
  assert_eq!(
    manifest_texts(&fork, &store),
    texts,
    "each manifest as made"
  );
  assert_eq!(
    intaken.manifests_kept_whole_bytes,
    u64::try_from(texts[0].len()).unwrap(),
    "nothing kept whole but the root"
  );
  let mut replayed = HgIndex::new();
  for bytes in &records {
    crate::import::record::replay(bytes, &mut replayed, &mut store).unwrap();
  }
  assert_eq!(rows(&mut replayed, &store), rows(&mut fork, &store));
  replayed.release(&mut store).unwrap();
  fork.release(&mut store).unwrap();
}

/// Takes `payload` cut into segments, each segment landed (its windows let go as a durable segment's are, by
/// `let_go_object_landed` with no pin of its own) once revision `held` is kept, so it lands while `held` sits kept and not
/// landed; where `pinned`, the push's kept revisions pinned unlanded in the store as the server pins them
/// (`push::pins::Counted`), a segment's own unpinned just before its let-go. What it came to.
fn taken_landing_after(
  payload: &[u8],
  store: &mut ContentStore,
  (held, pinned): (Node, bool),
) -> Landing {
  let mut index = HgIndex::new();
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, payload),
    &mut index,
    store,
    &mut room(),
  )
  .unwrap()
  .cutting(SEGMENT_BYTES);
  let mut counted = crate::push::pins::Counted::default();
  let mut taken: Vec<super::PushSegment> = Vec::new();
  let refused = loop {
    let stepped = match intake.step(payload, store, &mut room()) {
      Ok(stepped) => stepped,
      Err(refused) => break Some(refused),
    };
    if pinned {
      counted.count_kept(store, &intake).unwrap();
    }
    landed_once_kept(
      &mut intake,
      store,
      (&mut counted, &mut taken),
      (held, pinned),
    );
    match stepped {
      Stepped::Store => intake.answer_from_fork(store),
      stepped if more(&stepped) => {}
      _ => break None,
    }
  };
  counted.release(store);
  assert!(counted.is_empty(), "nothing left pinned after the push");
  match refused {
    Some(refused) => Landing::Refused(refused),
    None => {
      let (fork, _) = intake.finish().ok().unwrap();
      fork.release(store).unwrap();
      Landing::Taken
    }
  }
}

/// What [`taken_landing_after`] came to.
#[derive(Debug)]
enum Landing {
  /// The push taken whole.
  Taken,
  /// The push refused.
  Refused(Refused),
}

/// [`taken_landing_after`]'s landing: the segments `intake` cut taken into `taken`, and all of them landed once revision
/// `held` is kept (each let go as a durable segment's is, its own pins given back first where `pinned`).
fn landed_once_kept(
  intake: &mut Intake,
  store: &mut ContentStore,
  (counted, taken): (
    &mut crate::push::pins::Counted,
    &mut Vec<super::PushSegment>,
  ),
  (held, pinned): (Node, bool),
) {
  while let Some(segment) = intake.take_segment() {
    taken.push(segment);
  }
  // Landed only once `held` is kept: its segment's let-go runs while it sits kept and not landed.
  if !intake.kept_contents().any(|kept| kept.node == held) {
    return;
  }
  for segment in taken.drain(..) {
    if pinned {
      counted.count_out(store, &segment.contents);
    }
    for contents in &segment.contents {
      for identity in contents.identities() {
        store.let_go_object_landed(identity, &|_| None);
      }
    }
  }
}

/// Main's ruling of 2026-11-24 (the 57k push at 2ed3eb139 refused `UnknownDeltaBase` on `i18n/da.po`; w-perf's scene,
/// red first). Do: push three revisions of one file cut into segments: A over a window long, B a delta keeping A's first
/// window and changing its tail, C a delta on B; land A's segment while B sits kept and not landed (its windows let go as
/// a durable segment's are), once without the push's pins and once with them. Expect, without them, the push refused
/// `UnknownDeltaBase` for B (the window B shares with A gone with A's let-go, and B on no store); with them, the push taken
/// whole, the shared window kept (the store's `kept_unlanded` moved), and nothing left pinned after.
#[test]
fn a_landed_segments_let_go_never_takes_a_window_a_kept_revision_shares() {
  let window: Vec<u8> = (0..WINDOW)
    .map(|at| u8::try_from(at % 251).unwrap())
    .collect();
  let a = [&window[..], b"\nthe tail of a\n"].concat();
  let b = [&window[..], b"\nthe tail of b, changed\n"].concat();
  let c = [&window[..], b"\nthe tail of c, changed again\n"].concat();
  let texts: [(&[u8], Option<usize>); 3] = [(&a, None), (&b, Some(0)), (&c, Some(1))];
  let (payload, pushed) = file_push(&texts, (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let b_node = pushed.2[1].0;
  let mut store = store();
  let refused = taken_landing_after(&payload, &mut store, (b_node, false));
  assert!(
    matches!(
      refused,
      Landing::Refused(Refused::Unverified(Unverified::UnknownDeltaBase { node, base, .. })) if node == b_node && base == b_node
    ),
    "without the pins, the push refused for B: {refused:?}"
  );
  let mut store = self::store();
  let taken = taken_landing_after(&payload, &mut store, (b_node, true));
  assert!(
    matches!(taken, Landing::Taken),
    "with the pins, the push taken whole: {taken:?}"
  );
  assert!(
    store.counters().kept_unlanded > 0,
    "a window the push still named kept from the let-go"
  );
  assert_eq!(
    store.counters().pinned_away,
    0,
    "no kept revision's window found let go as it was pinned"
  );
}

/// Main's 57k push at 2dd25afe6 (2026-11-25: 615,194 intake slices, 5 min 13 s of the daemon's CPU 10 minutes in, against
/// 93.5 s for the whole push before ruling (B)). Do: take a push of one file's [`PIN_REVISIONS`] revisions, a delta each
/// on the one before, cut at a bound past the whole push (every revision kept in the one open segment until the end),
/// a step at a time, pinning what each step kept as the server does after each slice. Expect: each kept revision looked
/// at once, its pins taken once; the pins given back at the end. Red before: every kept revision looked at again after
/// every step, the push's revisions times its steps.
#[test]
fn a_pushs_pins_look_at_each_kept_revision_once_whatever_its_steps() {
  let texts: Vec<Vec<u8>> = (0..PIN_REVISIONS)
    .map(|at| {
      format!("revision {at} of the file\n")
        .repeat(4)
        .into_bytes()
    })
    .collect();
  let listed: Vec<(&[u8], Option<usize>)> = texts
    .iter()
    .enumerate()
    .map(|(at, text)| (text.as_slice(), at.checked_sub(1)))
    .collect();
  let (payload, _) = file_push(&listed, (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let mut store = store();
  let mut index = HgIndex::new();
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut index,
    &mut store,
    &mut room(),
  )
  .unwrap()
  .cutting(u64::MAX);
  let mut counted = crate::push::pins::Counted::default();
  let mut steps = 0_u64;
  loop {
    let stepped = intake.step(&payload, &mut store, &mut room()).unwrap();
    counted.count_kept(&mut store, &intake).unwrap();
    steps += 1;
    if !more(&stepped) {
      break;
    }
  }
  let kept = intake.kept_contents().count() as u64;
  assert!(
    kept >= PIN_REVISIONS as u64 && steps > kept / 2,
    "{kept} kept over {steps} steps"
  );
  assert_eq!(counted.visited(), kept, "each kept revision looked at once");
  counted.release(&mut store);
  assert!(counted.is_empty());
}

/// Shape: the revisions of [`a_pushs_pins_look_at_each_kept_revision_once_whatever_its_steps`]'s push.
const PIN_REVISIONS: usize = 64;

/// w-interop's matrix at 29221d5ab (stock 7.2.4's merge-push and rebase-push refused `UnknownDeltaBase { log: Manifests }`
/// on the manifest of a changeset the same push carried before the merge; main's order of 2026-11-25). Do: over the
/// stock bundle's repository, push a changeset its manifest a client's delta (so the repository's tip manifest is kept
/// as a delta, as a pushed repository's is); let go every changeset's and manifest's object of that repository, as its
/// landing does; push two more in one changegroup, each manifest a client's delta on the one before, its asks answered
/// as the server answers them, from the changeset store alone. Expect: both taken, the second's manifest read over the
/// first's (kept by this push, a delta on the let-go tip's), the chain's let-go link asked of the store. Red before:
/// refused `UnknownDeltaBase` for the first's manifest on itself: it was asked of the store, which keeps no row of a
/// revision the push has not landed.
#[test]
fn a_pushs_manifest_reads_one_the_same_push_kept_over_a_let_go_chain() {
  let mut store = store();
  let mut empty = HgIndex::new();
  let (stock_repository, _, _) = intake(&stock(), &mut empty, &mut store, &mut room()).unwrap();
  let made_over = |index: &HgIndex, store: &ContentStore, parent: Node, path: &[u8]| {
    let authored = crate::push::made::Authored {
      user: b"Client <c@example.com>",
      seconds: 1,
      branch: b"default",
      message: b"a line",
    };
    crate::push::made::made(
      &crate::push::held::IndexHeld::new(index, store),
      parent,
      &[crate::push::made::Change {
        path,
        after: Some((path, crate::manifest::Flag::Regular)),
        copied_from: None,
      }],
      &authored,
      &mut room(),
    )
    .unwrap()
  };
  let tip = |index: &HgIndex, store: &ContentStore| {
    let len = index.len(store, Log::Changelog);
    index.changeset(store, len - 1).unwrap().node
  };
  let tip_text = |index: &HgIndex, store: &ContentStore| {
    let rev = index.len(store, Log::Manifest) - 1;
    let row = index.revision(store, Log::Manifest, rev).unwrap();
    (
      row.node,
      index.revision_text(store, Log::Manifest, rev).unwrap(),
    )
  };
  let mut base = stock_repository;
  let first = made_over(&base, &store, tip(&base, &store), b"first.txt");
  let (node, text) = tip_text(&base, &store);
  let mut repository = taken_as_sent(
    &mut base,
    &mut store,
    &manifests_as_deltas(&first, (node, &text)),
  );
  let second = made_over(&repository, &store, first.changesets[0].node, b"second.txt");
  let on_second = {
    let (node, text) = tip_text(&repository, &store);
    let payload = manifests_as_deltas(&second, (node, &text));
    // A fork of the repository (an intake never changes its index): the third made over the second.
    taken_as_sent(&mut repository, &mut store, &payload)
  };
  let third = made_over(&on_second, &store, second.changesets[0].node, b"third.txt");
  let both = crate::push::verify::Verified::of(
    [second.changesets.clone(), third.changesets.clone()].concat(),
    [second.manifests.clone(), third.manifests.clone()].concat(),
    [second.files.clone(), third.files.clone()].concat(),
  );
  let (node, text) = tip_text(&repository, &store);
  let payload = manifests_as_deltas(&both, (node, &text));
  let saved = saved_and_let_go_logs(&repository, &mut store);
  let (taken, asked) = taken_from_the_store_alone(&mut repository, &mut store, (&payload, &saved));
  let (fork, intaken) =
    taken.unwrap_or_else(|refused| panic!("both changesets taken: {refused:?}"));
  for node in [second.changesets[0].node, third.changesets[0].node] {
    assert!(
      fork.rev(&store, Log::Changelog, &node).is_some(),
      "{node:?} taken"
    );
  }
  assert!(
    asked > 0 && intaken.log_texts_asked > 0,
    "the let-go link asked of the store"
  );
}

/// `payload` taken into a fork of `index` whole, every ask of the store answered from the fork: the fork.
fn taken_as_sent(index: &mut HgIndex, store: &mut ContentStore, payload: &[u8]) -> HgIndex {
  let mut taking = Intake::begin(
    (crate::push::made::CHANGEGROUP_VERSION, payload),
    index,
    store,
    &mut room(),
  )
  .unwrap();
  loop {
    match taking.step(payload, store, &mut room()).unwrap() {
      Stepped::Store => taking.answer_from_fork(store),
      stepped if more(&stepped) => {}
      _ => break,
    }
  }
  finished(taking).0
}

/// The changeset store's texts of landed revisions, by log path and node: what a test's stand-in answers.
type Saved = std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>>;

/// `payload` taken into a fork of `index`, each ask of a log's text answered as the server answers it, from the changeset
/// store alone (`saved`: the landed revisions' texts, by log path and node), another ask from the fork: the fork and what
/// was taken, or the refusal; and the log texts asked.
fn taken_from_the_store_alone(
  index: &mut HgIndex,
  store: &mut ContentStore,
  (payload, saved): (&[u8], &Saved),
) -> (Result<(HgIndex, Intaken), Refused>, u64) {
  let mut taking = Intake::begin(
    (crate::push::made::CHANGEGROUP_VERSION, payload),
    index,
    store,
    &mut room(),
  )
  .unwrap();
  let mut asked = 0_u64;
  let mut admission = room();
  loop {
    match taking.step(payload, store, &mut admission) {
      Ok(Stepped::Store) => match taking.asked_text() {
        Some(text) => {
          asked += 1;
          taking.answer_text(saved.get(&text).cloned());
        }
        None => taking.answer_from_fork(store),
      },
      Ok(stepped) if more(&stepped) => {}
      Ok(_) => return (Ok(finished(taking)), asked),
      Err(refused) => return (Err(refused), asked),
    }
  }
}

/// `verified`'s changegroup as a client sends a line of them (7.2's packer, generaldelta): its changesets and files whole,
/// each manifest a delta against the one before (the first against `tip`, the repository's, whose text is given), one
/// hunk replacing the whole base.
fn manifests_as_deltas(verified: &crate::push::verify::Verified, tip: (Node, &[u8])) -> Vec<u8> {
  use crate::changegroup::{self as cg, Revision};
  let version = crate::push::made::CHANGEGROUP_VERSION;
  let revision = |arrived: &crate::push::verify::Arrived, base: Node, data: &[u8]| -> Vec<u8> {
    let mut out = Vec::new();
    let revision = Revision {
      node: arrived.node,
      p1: arrived.p1,
      p2: arrived.p2,
      base,
      link: arrived.link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data,
      sidedata: None,
    };
    if base == crate::NULL_NODE {
      cg::put_revision_whole(&revision, version, &mut out).unwrap();
    } else {
      cg::put_revision(&revision, version, &mut out).unwrap();
    }
    out
  };
  let mut out = Vec::new();
  for arrived in &verified.changesets {
    out.extend(revision(arrived, crate::NULL_NODE, &arrived.text));
  }
  cg::put_end(&mut out);
  let (mut base, mut base_len) = (tip.0, tip.1.len());
  for arrived in &verified.manifests {
    let mut delta = Vec::new();
    for field in [0, base_len, arrived.text.len()] {
      delta.extend_from_slice(&u32::try_from(field).unwrap().to_be_bytes());
    }
    delta.extend_from_slice(&arrived.text);
    out.extend(revision(arrived, base, &delta));
    (base, base_len) = (arrived.node, arrived.text.len());
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  for (path, revisions) in &verified.files {
    cg::put_name(path, &mut out).unwrap();
    for arrived in revisions {
      out.extend(revision(arrived, crate::NULL_NODE, &arrived.text));
    }
    cg::put_end(&mut out);
  }
  cg::put_end(&mut out);
  out
}

/// Every changeset's and manifest's text of `repository` saved by (log path, node), and the objects their rows name let
/// go: what the changeset store would answer of them once landed.
fn saved_and_let_go_logs(
  repository: &HgIndex,
  store: &mut ContentStore,
) -> std::collections::BTreeMap<(Vec<u8>, Node), Vec<u8>> {
  let mut saved = std::collections::BTreeMap::new();
  let mut objects = Vec::new();
  for rev in 0..repository.len(store, Log::Changelog) {
    let row = repository.changeset(store, rev).unwrap();
    saved.insert(
      (super::CHANGELOG_PATH.to_vec(), row.node),
      store.object_bytes(&row.text, row.len).unwrap(),
    );
    objects.push(row.text);
  }
  for rev in 0..repository.len(store, Log::Manifest) {
    let row = repository.revision(store, Log::Manifest, rev).unwrap();
    saved.insert(
      (super::MANIFEST_PATH.to_vec(), row.node),
      repository.revision_text(store, Log::Manifest, rev).unwrap(),
    );
    objects.push(row.bytes);
  }
  let let_go: u64 = objects
    .iter()
    .map(|object| store.let_go_object(object))
    .sum();
  assert!(let_go > 0, "objects let go");
  saved
}

/// A-767 C1 (docs/bugs/2026-11-25-a-made-changeset-over-a-let-go-parent-was-never-made.md, siblings: main's ruling A2 of
/// 2026-11-26). Do: push one file's first revision into a fork; let its bytes go, as a landing lets a landed text go;
/// write the record of a second push whose revision is a delta against the first, holding its changegroup whole
/// (`record::write_changegroup`), and replay it whole over the fork (`record::replay`). Expect the replay refused as a
/// whole replay refuses a want of the store it cannot wait on (`Refused::StoreWanted`), the ask left pending for a replay
/// that waits. Red before: a `#[cfg(test)]` arm answered the want from the fork's own texts, so the tests saw
/// `UnknownDeltaBase` where production refuses `StoreWanted`.
#[test]
fn a_whole_records_replay_wanting_a_base_let_go_is_refused_as_production_refuses_it() {
  use crate::import::record;
  let (first, after) = file_push(&[(b"a\n", None)], (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let mut store = store();
  let (mut fork, _, _) = taken_counting(&first, &mut HgIndex::new(), &mut store);
  let (node, _) = after.2.first().cloned().unwrap();
  let rev = fork.rev(&store, Log::File(b"f"), &node).unwrap();
  let row = fork.revision(&store, Log::File(b"f"), rev).unwrap();
  assert!(
    store.let_go_object(&row.bytes) > 0,
    "the first revision's bytes let go"
  );
  let (second, _) = file_push(&[(b"a\nb\n", Some(0))], (after.0, after.1, &after.2));
  let whole =
    record::write_changegroup(1 << 20, (crate::changegroup::Version::V03, &second), 3).unwrap();
  let refused = record::replay(&whole, &mut fork, &mut store).err();
  assert!(
    matches!(refused, Some(record::Refused::StoreWanted)),
    "{refused:?}"
  );
  fork.release(&mut store).unwrap();
}

/// Shape: the changesets of the landing-cadence push's line, each adding a file, so its later manifests pass a window
/// ([`WINDOW`]) and are taken over several steps.
const LINE: usize = 80;
/// Shape: the steps a push of [`LINE`] changesets may take before the harness calls it a livelock: far past what it
/// takes (a few steps a revision).
const LINE_STEPS: u64 = 200_000;

/// A line of `count` changesets over `repository`'s tip, each over the one before and adding a file of its own, every
/// manifest a client's delta: the line's revisions, with the repository's tip manifest they rest on.
fn a_line_over(
  repository: &mut HgIndex,
  store: &mut ContentStore,
  count: usize,
) -> crate::push::verify::Verified {
  let authored = crate::push::made::Authored {
    user: b"Client <c@example.com>",
    seconds: 1,
    branch: b"default",
    message: b"a line",
  };
  let len = repository.len(store, Log::Changelog);
  let mut parent = repository.changeset(store, len - 1).unwrap().node;
  let mut on: Option<HgIndex> = None;
  let mut line: Vec<crate::push::verify::Verified> = Vec::new();
  for at in 0..count {
    let path = format!("files/a-file-of-the-line-number-{at:04}.txt").into_bytes();
    let index = on.as_ref().unwrap_or(repository);
    let made = crate::push::made::made(
      &crate::push::held::IndexHeld::new(index, store),
      parent,
      &[crate::push::made::Change {
        path: &path,
        after: Some((&path, crate::manifest::Flag::Regular)),
        copied_from: None,
      }],
      &authored,
      &mut room(),
    )
    .unwrap();
    let rev = index.len(store, Log::Manifest) - 1;
    let tip = (
      index.revision(store, Log::Manifest, rev).unwrap().node,
      index.revision_text(store, Log::Manifest, rev).unwrap(),
    );
    let payload = manifests_as_deltas(&made, (tip.0, &tip.1));
    let next = match on.as_mut() {
      Some(previous) => taken_as_sent(previous, store, &payload),
      None => taken_as_sent(repository, store, &payload),
    };
    on = Some(next);
    parent = made.changesets[0].node;
    line.push(made);
  }
  crate::push::verify::Verified::of(
    line
      .iter()
      .flat_map(|made| made.changesets.clone())
      .collect(),
    line
      .iter()
      .flat_map(|made| made.manifests.clone())
      .collect(),
    line.iter().flat_map(|made| made.files.clone()).collect(),
  )
}

/// What [`pushed_landing_every`] counted: the store's asks, the steps, and how the push ended.
struct Cadenced {
  /// The asks of a log's text answered from the changeset store.
  asks: u64,
  /// The steps taken.
  steps: u64,
  /// The push taken whole (with what it intook), refused, or still stepping at [`LINE_STEPS`].
  outcome: Result<Intaken, String>,
}

/// A push of a [`LINE`]-changeset line over a repository whose logs' texts were let go once landed, taken as the server
/// drives it: cut into segments at [`SEGMENT_BYTES`], each step's kept revisions pinned, every ask of a log's text
/// answered from the changeset store alone; and every `cadence` steps the segments cut so far landed, each let go as a
/// durable segment's is and its log texts then kept by the changeset store, as between a server's slices.
fn pushed_landing_every(cadence: u64) -> Cadenced {
  let mut store = store();
  let mut empty = HgIndex::new();
  let (mut repository, _, _) = intake(&stock(), &mut empty, &mut store, &mut room()).unwrap();
  let line = a_line_over(&mut repository, &mut store, LINE);
  let rev = repository.len(&store, Log::Manifest) - 1;
  let tip = (
    repository
      .revision(&store, Log::Manifest, rev)
      .unwrap()
      .node,
    repository
      .revision_text(&store, Log::Manifest, rev)
      .unwrap(),
  );
  let payload = manifests_as_deltas(&line, (tip.0, &tip.1));
  let mut saved = saved_and_let_go_logs(&repository, &mut store);
  let texts: Saved = line
    .changesets
    .iter()
    .map(|arrived| {
      (
        (super::CHANGELOG_PATH.to_vec(), arrived.node),
        arrived.text.clone(),
      )
    })
    .chain(line.manifests.iter().map(|arrived| {
      (
        (super::MANIFEST_PATH.to_vec(), arrived.node),
        arrived.text.clone(),
      )
    }))
    .collect();
  let mut taking = Intake::begin(
    (crate::push::made::CHANGEGROUP_VERSION, payload.as_slice()),
    &mut repository,
    &mut store,
    &mut room(),
  )
  .unwrap()
  .cutting(SEGMENT_BYTES);
  let mut counted = crate::push::pins::Counted::default();
  let mut cut: Vec<PushSegment> = Vec::new();
  let (mut asks, mut steps) = (0_u64, 0_u64);
  let mut admission = room();
  let outcome = loop {
    if steps >= LINE_STEPS {
      break Err(format!("still stepping after {steps} steps"));
    }
    let stepped = match taking.step(&payload, &mut store, &mut admission) {
      Ok(stepped) => stepped,
      Err(refused) => break Err(format!("refused: {refused:?}")),
    };
    steps += 1;
    counted.count_kept(&mut store, &taking).unwrap();
    while let Some(segment) = taking.take_segment() {
      cut.push(segment);
    }
    if steps % cadence == 0 {
      land_cut(&mut cut, &mut counted, &mut store, &texts, &mut saved);
    }
    match stepped {
      Stepped::Store => match taking.asked_text() {
        Some(asked) => {
          asks += 1;
          taking.answer_text(saved.get(&asked).cloned());
        }
        None => taking.answer_from_fork(&store),
      },
      stepped if more(&stepped) => {}
      _ => break Ok(finished(taking).1),
    }
  };
  counted.release(&mut store);
  Cadenced {
    asks,
    steps,
    outcome,
  }
}

/// Lands the segments `cut` holds, as a server does between its slices: each counted out of `counted`'s pins, its
/// objects let go as a durable segment's are, and its log texts (found in the line's `texts`) then kept by the
/// changeset store, `saved`.
fn land_cut(
  cut: &mut Vec<PushSegment>,
  counted: &mut crate::push::pins::Counted,
  store: &mut ContentStore,
  texts: &Saved,
  saved: &mut Saved,
) {
  for segment in cut.drain(..) {
    counted.count_out(store, &segment.contents);
    for contents in &segment.contents {
      for identity in contents.identities() {
        store.let_go_object_landed(identity, &|_| None);
      }
      let key = (contents.path.clone(), contents.node);
      if let Some(text) = texts.get(&key) {
        saved.insert(key, text.clone());
      }
    }
  }
}

/// Main's ruling of 2026-11-27 on w-perf's harness (found hunting the 57k hg push's intake hang): a manifest's base
/// asked of the store over its chain's let-go link was refused `UnknownDeltaBase` when a segment landed between the ask
/// and its use and let go a row above the link. A transient refused as final. Do: push a [`LINE`]-changeset line over a
/// repository whose logs were let go once landed, as the server drives it ([`pushed_landing_every`]), landing the
/// segments cut every 2, 3, 5, 8 and 16 steps. Expect at every cadence the push taken whole within [`LINE_STEPS`]
/// steps; the store asked at most twice a log revision; and across them, a base asked again over a row let go since its
/// ask (the counter moves). Red before: refused `UnknownDeltaBase { log: Manifests }` landing every 2 steps, after 3
/// asks and 96 steps (and, at a 120-changeset line, at every cadence from 2 to 16, within 148 to 528 steps); now every
/// cadence taken in 728 to 773 steps, 79 to 119 asks, 6 to 41 of them asked again.
#[test]
fn a_pushs_logs_taken_while_its_segments_land_ask_the_store_a_bounded_number_of_times() {
  let mut reasked = 0;
  for cadence in [2_u64, 3, 5, 8, 16] {
    let pushed = pushed_landing_every(cadence);
    let taken = pushed.outcome.as_ref().map_or((0, 0), |intaken| {
      (intaken.log_texts_asked, intaken.log_texts_reasked)
    });
    println!(
      "landing every {cadence} steps: {} asks, {} steps, {} log texts asked, {} asked again, {}",
      pushed.asks,
      pushed.steps,
      taken.0,
      taken.1,
      pushed
        .outcome
        .as_ref()
        .map_or_else(|why| why.clone(), |_| "taken".to_owned())
    );
    assert!(
      pushed.outcome.is_ok(),
      "landing every {cadence} steps: {:?}",
      pushed.outcome.err()
    );
    assert!(
      pushed.asks <= 4 * LINE as u64,
      "landing every {cadence} steps: {} asks of the store for {} log revisions",
      pushed.asks,
      2 * LINE
    );
    reasked += taken.1;
  }
  assert!(
    reasked > 0,
    "a base asked again over a row let go since its ask"
  );
}

/// Main's 57k hg push hang (2026-11-27: sampled at 4:00 into a hung run, the shard serving the push in
/// `advance_patched` -> `base_brought_back` -> `bring_back_file`, and asking the store `texts_by_tool` between, two
/// asks a slice without end). Do: push a file revision A that carries a metadata block (a copy's), take it into a fork,
/// and let its block's and its bytes' windows go as its landing does; then push B, a delta on A, every ask of the store
/// answered with A's whole text. Expect B taken within four steps a revision and a window of its text, the base brought
/// back (counted) and asked at most twice, asked again at most once. Red before: still stepping at the bound, 16 steps
/// and 11 asks (at a bound of 10,000 steps, 9,995 asks); now 12 steps and one ask: `FileBase::stored` read A's framing
/// through windows that stop at one let go, so its block read as empty and its bytes as that much longer; the read of
/// the bytes at that length failed at every step, the base was asked and brought back, and `patched.base` kept the
/// framing it began with, so it was asked again every step, without end.
#[test]
fn a_file_delta_on_a_base_whose_block_was_let_go_is_taken_after_its_base_is_brought_back() {
  let hex = |byte: u8| -> Vec<u8> { std::iter::repeat_n(byte, 40).collect() };
  let a: Vec<u8> = [
    &b"\x01\ncopy: g\ncopyrev: "[..],
    &hex(b'a'),
    b"\n\x01\n",
    &b"the copied file's line\n".repeat(64),
  ]
  .concat();
  let b: Vec<u8> = [&a[..], b"and one more line\n"].concat();
  let (first, line) = file_push(&[(&a, None)], (crate::NULL_NODE, crate::NULL_NODE, &[]));
  let mut store = store();
  let mut index = HgIndex::new();
  let (mut fork, _, _) = taken_answering(&first, (&mut index, &mut store), None);
  let log = Log::File(b"f");
  let rev = fork.rev(&store, log, &line.2[0].0).unwrap();
  let row = fork.revision(&store, log, rev).unwrap();
  let block = row.block.expect("A's row keeps its metadata block apart");
  for object in [row.bytes, block] {
    let (freed, _) = store.let_go_object_landed(&object, &|_| None);
    assert!(freed > 0, "A's windows let go as its landing lets them go");
  }
  let (second, _) = file_push(&[(&b, Some(0))], (line.0, line.1, &line.2));
  let mut intake = Intake::begin(
    (crate::changegroup::Version::V03, second.as_slice()),
    &mut fork,
    &mut store,
    &mut room(),
  )
  .unwrap();
  // Derived: a step a revision of the push's three (its changeset, manifest and file) and a step a window of B's text,
  // each at most four times over (an ask, its answer, the read again, the stage moved on).
  let bound = 4 * (3 + b.len().div_ceil(WINDOW) as u64);
  let (taken, steps, asked) = stepped_answering(&mut intake, &second, &mut store, (&a, bound));
  println!(
    "a delta on a base whose block was let go: {steps} steps of at most {bound}, the store asked {asked} times"
  );
  assert!(
    taken,
    "B still stepping after {steps} steps, the store asked {asked} times"
  );
  assert!(asked <= 2, "the store asked {asked} times for one base");
  let (fork, intaken) = finished(intake);
  assert!(
    intaken.base_store_reads > 0,
    "the base brought back from the store"
  );
  assert!(
    intaken.base_store_reasked <= 1,
    "the base asked again {} times",
    intaken.base_store_reasked
  );
  fork.release(&mut store).unwrap();
}

/// Steps `intake` over `payload` until it is taken or `bound` steps have passed, every ask of the store answered with
/// `text`: whether it was taken, the steps it took and the store's asks.
fn stepped_answering(
  intake: &mut Intake,
  payload: &[u8],
  store: &mut ContentStore,
  (text, bound): (&[u8], u64),
) -> (bool, u64, u64) {
  let (mut steps, mut asked) = (0_u64, 0_u64);
  let taken = loop {
    if steps >= bound {
      break false;
    }
    steps += 1;
    match intake.step(payload, store, &mut room()).unwrap() {
      Stepped::Store => match intake.asked_text() {
        Some(_) => {
          asked += 1;
          intake.answer_text(Some(text.to_vec()));
        }
        None => intake.answer_from_fork(store),
      },
      stepped if more(&stepped) => {}
      _ => break true,
    }
  };
  (taken, steps, asked)
}

/// Runs `taking` to completion over `payload` using `prepare_batch` + `verify_batch_item` +
/// `apply_batch`, falling back to serial `step` when `prepare_batch` yields none.
fn finish_batched(
  taking: &mut Intake,
  payload: &[u8],
  store: &mut ContentStore,
  batch_room: &mut Admission,
  caps: (u64, usize, usize),
) -> Result<(usize, usize), Refused> {
  let mut batches = 0_usize;
  let mut items = 0_usize;
  loop {
    if let Some(work) = taking.prepare_batch(payload, store, batch_room, caps) {
      batches += 1;
      items += work.len();
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking.apply_batch(store, batch_room, done)?;
      continue;
    }
    match taking.step(payload, store, batch_room)? {
      Stepped::More => {}
      Stepped::Done => return Ok((batches, items)),
      Stepped::Wanted(_) | Stepped::Store => return Ok((batches, items)),
    }
  }
}

/// Runs `Intake` on `payload` using `prepare_batch` + `verify_batch_item` + `apply_batch`, falling
/// back to serial `step` when `prepare_batch` yields none; returns `Ok(Some(...))` on completion.
fn run_batched(
  version: crate::changegroup::Version,
  payload: &[u8],
  index: &mut HgIndex,
  store: &mut ContentStore,
  caps: (u64, usize, usize),
) -> Result<Option<(HgIndex, Intaken, usize, usize)>, Refused> {
  let mut batch_room = room();
  let mut taking = Intake::begin((version, payload), index, store, &mut batch_room)?;
  let (batches, items) = finish_batched(&mut taking, payload, store, &mut batch_room, caps)?;
  Ok(
    taking
      .finish()
      .ok()
      .map(|(fork, intaken)| (fork, intaken, batches, items)),
  )
}

/// Independent oracle assertions for a changegroup with a hostile repeated file group: serial and
/// batched intake must keep the exact same revisions and texts as the clean changegroup without the
/// repeat, while passing over `dup_revs` duplicated revisions.
fn assert_duplicate_file_group_matches_clean_oracle(
  plain_intaken: &super::Intaken,
  serial_intaken: &super::Intaken,
  batch_intaken: &super::Intaken,
  dup_revs: u64,
) {
  assert_eq!(plain_intaken.passed_over, 0);
  assert_eq!(serial_intaken.kept, plain_intaken.kept);
  assert_eq!(batch_intaken.kept, plain_intaken.kept);
  assert_eq!(serial_intaken.texts.len(), plain_intaken.texts.len());
  assert_eq!(batch_intaken.texts.len(), plain_intaken.texts.len());
  assert_eq!(serial_intaken.passed_over, dup_revs);
  assert_eq!(batch_intaken.passed_over, dup_revs);
  assert_eq!(batch_intaken.changesets, serial_intaken.changesets);
  assert_eq!(batch_intaken.texts, serial_intaken.texts);
}

/// S7c1 behavioral test: `repo_empty_at_start()` is true on an empty index and false after a push
/// lands, and a hostile changegroup repeating the same file path in two file groups on an empty
/// repo still deduplicates identically on both serial and batched paths without storing duplicates.
#[test]
fn repo_empty_at_start_flag_and_duplicate_hostile_file_groups_on_empty_repo() {
  let part = stock();
  let mut index = HgIndex::new();
  let mut st = store();
  let mut r = room();
  let first = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut index,
    &mut st,
    &mut r,
  )
  .unwrap();
  assert!(first.repo_empty_at_start());
  drop(first);

  let (mut landed_fork, plain_intaken, _) =
    intake(&part, &mut index, &mut st, &mut room()).unwrap();
  let mut r2 = room();
  let second = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut landed_fork,
    &mut st,
    &mut r2,
  )
  .unwrap();
  assert!(!second.repo_empty_at_start());
  drop(second);
  landed_fork.release(&mut st).unwrap();

  // Hostile duplicate file group: clone the first file group and append it again.
  let mut decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  let duplicate = decoded.files[0].clone();
  let dup_revs = u64::try_from(duplicate.revisions.len()).unwrap();
  assert!(dup_revs > 0);
  decoded.files.push(duplicate);
  let mut dup_payload = Vec::new();
  decoded.encode(&mut dup_payload).unwrap();
  let dup_part = ChangegroupPart {
    payload: dup_payload,
    ..part.clone()
  };

  let mut serial_index = HgIndex::new();
  let mut serial_store = store();
  let (serial_fork, serial_intaken, _) =
    intake(&dup_part, &mut serial_index, &mut serial_store, &mut room()).unwrap();

  let mut batch_index = HgIndex::new();
  let mut batch_store = store();
  let (batch_fork, batch_intaken, batches, items) = run_batched(
    dup_part.version,
    &dup_part.payload,
    &mut batch_index,
    &mut batch_store,
    (1 << 20, 64, 4),
  )
  .unwrap()
  .unwrap();

  assert!(batches > 0 && items > 0);
  assert_duplicate_file_group_matches_clean_oracle(
    &plain_intaken,
    &serial_intaken,
    &batch_intaken,
    dup_revs,
  );
  serial_fork.release(&mut serial_store).unwrap();
  batch_fork.release(&mut batch_store).unwrap();
}

/// S7c2 behavioral test: push-local changelog link validation rejects an unknown link node on both
/// empty and non-empty repositories across both serial and batched intake.
#[test]
fn push_local_link_map_rejects_unknown_link_on_empty_and_non_empty_repos() {
  let part = stock();
  let mut decoded =
    crate::changegroup::Changegroup::decode(&part.payload, part.version, &mut room()).unwrap();
  decoded.revisions[decoded.manifests.start].link = [0x77; 20];
  let mut bad_payload = Vec::new();
  decoded.encode(&mut bad_payload).unwrap();
  let bad_part = ChangegroupPart {
    payload: bad_payload,
    ..part.clone()
  };

  // Empty repo: serial and batched both refuse UnknownLink.
  let mut empty_serial_idx = HgIndex::new();
  let mut empty_serial_st = store();
  assert!(matches!(
    intake(
      &bad_part,
      &mut empty_serial_idx,
      &mut empty_serial_st,
      &mut room()
    ),
    Err(Refused::Unverified(Unverified::UnknownLink { .. }))
  ));

  let mut empty_batch_idx = HgIndex::new();
  let mut empty_batch_st = store();
  assert!(matches!(
    run_batched(
      bad_part.version,
      &bad_part.payload,
      &mut empty_batch_idx,
      &mut empty_batch_st,
      (1 << 20, 64, 4),
    ),
    Err(Refused::Unverified(Unverified::UnknownLink { .. }))
  ));

  // Non-empty repo: seed with stock first, then push a second bundle with a corrupt link.
  let mut seeded_idx = HgIndex::new();
  let mut seeded_st = store();
  let (mut seeded_fork, _, _) =
    intake(&part, &mut seeded_idx, &mut seeded_st, &mut room()).unwrap();
  let (second_payload, _) = file_push(&[(b"extra", None)], ([0; 20], [0; 20], &[]));
  let mut second_cg = crate::changegroup::Changegroup::decode(
    &second_payload,
    crate::changegroup::Version::V03,
    &mut room(),
  )
  .unwrap();
  let file_rev_idx = second_cg.files[0].revisions.start;
  second_cg.revisions[file_rev_idx].link = [0x66; 20];
  let mut bad_second = Vec::new();
  second_cg.encode(&mut bad_second).unwrap();

  assert!(matches!(
    run_batched(
      crate::changegroup::Version::V03,
      &bad_second,
      &mut seeded_fork,
      &mut seeded_st,
      (1 << 20, 64, 4),
    ),
    Err(Refused::Unverified(Unverified::UnknownLink { .. }))
  ));
  seeded_fork.release(&mut seeded_st).unwrap();
}

/// Parallel scatter parity for large multi-window files (`> WINDOW`) and multi-revision file groups
/// split across shards from `at == 0`: batched intake must execute non-vacuous batches and produce
/// byte-identical `Intaken`, `KeptText`, and reconstructed file/manifest texts as serial intake.
#[test]
fn batched_intake_handles_multi_window_files_and_splits_large_multi_rev_file_groups() {
  let base_len = WINDOW * 2 + 137;
  let mut texts: Vec<Vec<u8>> = Vec::with_capacity(6);
  for rev in 0..6_usize {
    let mut buf = vec![b'a' + u8::try_from(rev).unwrap(); base_len];
    let mark = format!("rev-{rev:04}\n");
    buf[rev * 128..rev * 128 + mark.len()].copy_from_slice(mark.as_bytes());
    texts.push(buf);
  }
  let specs: Vec<(&[u8], Option<usize>)> = texts
    .iter()
    .enumerate()
    .map(|(idx, bytes)| (bytes.as_slice(), idx.checked_sub(1)))
    .collect();
  let (payload, _) = file_push(&specs, ([0; 20], [0; 20], &[]));
  let part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: payload.clone(),
    ..stock()
  };

  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut batch_idx = HgIndex::new();
  let mut batch_st = store();
  let (batch_fork, batch_intaken, batches, items) = run_batched(
    crate::changegroup::Version::V03,
    &payload,
    &mut batch_idx,
    &mut batch_st,
    (1 << 20, 64, 4),
  )
  .unwrap()
  .unwrap();

  assert!(
    batches >= 3 && items >= 12,
    "expected batched changelog, manifest, and multi-window file revs: batches={batches} items={items}"
  );
  assert_eq!(batch_intaken.changesets, serial_intaken.changesets);
  assert_eq!(batch_intaken.kept, serial_intaken.kept);
  assert_eq!(batch_intaken.bytes, serial_intaken.bytes);
  assert_eq!(batch_intaken.texts, serial_intaken.texts);
  for rev in 0..serial_fork.len(&serial_st, Log::File(b"f")) {
    assert_eq!(
      batch_fork.revision_text(&batch_st, Log::File(b"f"), rev),
      serial_fork.revision_text(&serial_st, Log::File(b"f"), rev),
      "file rev {rev} text mismatch"
    );
  }
  serial_fork.release(&mut serial_st).unwrap();
  batch_fork.release(&mut batch_st).unwrap();
}

/// Regression test for the `self.last` destruction bug: taking a manifest through the serial
/// `manifest_stage` path must preserve `self.last` so subsequent manifests immediately resume
/// multi-shard `prepare_batch` instead of falling back permanently to serial intake.
#[test]
fn serial_manifest_finish_preserves_last_so_subsequent_manifests_batch() {
  let specs: Vec<(&[u8], Option<usize>)> = vec![
    (b"line 0\n", None),
    (b"line 0\nline 1\n", Some(0)),
    (b"line 0\nline 1\nline 2\n", Some(1)),
    (b"line 0\nline 1\nline 2\nline 3\n", Some(2)),
    (b"line 0\nline 1\nline 2\nline 3\nline 4\n", Some(3)),
  ];
  let (payload, _) = file_push(&specs, ([0; 20], [0; 20], &[]));
  let part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: payload.clone(),
    ..stock()
  };

  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut idx = HgIndex::new();
  let mut st = store();
  let mut r = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut r,
  )
  .unwrap();

  // Step serially through all changelogs and the first manifest revision.
  while taking.stage_tag() != super::StageTag::Manifests {
    assert_eq!(
      taking.step(&payload, &mut st, &mut r).unwrap(),
      Stepped::More
    );
  }
  let mut manifest_steps = 0_usize;
  while taking.in_serial_work() || manifest_steps == 0 {
    assert_eq!(
      taking.step(&payload, &mut st, &mut r).unwrap(),
      Stepped::More
    );
    manifest_steps += 1;
  }

  // Immediately after serial manifest rev 0 finishes, `prepare_batch` MUST take the remaining 4 manifests.
  let work = taking
    .prepare_batch(&payload, &st, &r, (1 << 20, 64, 4))
    .expect("remaining manifests must batch immediately after serial manifest_finish");
  assert!(
    work.len() >= 4,
    "expected remaining 4 manifests in batch, got {}",
    work.len()
  );
  let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
  taking.apply_batch(&mut st, &mut r, done).unwrap();
  finish_batched(&mut taking, &payload, &mut st, &mut r, (1 << 20, 64, 4)).unwrap();
  let (batch_fork, batch_intaken) = taking.finish().ok().unwrap();
  assert_eq!(batch_intaken.changesets, serial_intaken.changesets);
  assert_eq!(batch_intaken.kept, serial_intaken.kept);
  assert_eq!(batch_intaken.texts, serial_intaken.texts);
  serial_fork.release(&mut serial_st).unwrap();
  batch_fork.release(&mut st).unwrap();
}

/// Admission accounting for push-local sets (`known_changesets`, `known_manifests`,
/// `prior_file_paths`): an empty-repo push charges within `Intake::bookkeeping()`, and passed-over
/// revisions on a duplicate push refuse `PastAdmission` when remaining admission cannot cover their
/// `known_changesets`/`known_manifests` entries.
#[test]
fn push_local_sets_charge_admission_within_bookkeeping() {
  let part = stock();
  let mut empty_idx = HgIndex::new();
  let mut empty_st = store();
  let mut empty_room = Admission::new(1 << 30);
  let mut empty_intake = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut empty_idx,
    &mut empty_st,
    &mut empty_room,
  )
  .unwrap();
  let empty_after_begin = empty_room.left();
  let empty_told = empty_intake.bookkeeping();
  while more(
    &empty_intake
      .step(&part.payload, &mut empty_st, &mut empty_room)
      .unwrap(),
  ) {}
  let empty_kept = empty_after_begin - empty_room.left();
  assert!(
    empty_kept <= empty_told,
    "empty kept {empty_kept} past bookkeeping {empty_told}"
  );
  let (mut landed_fork, _) = finished(empty_intake);

  // Re-taking the exact same changegroup on the landed repo must charge `known_changesets` /
  // `known_manifests` / `held_changesets` on `record_passed_over`, refusing `PastAdmission` with
  // zero remaining room after begin.
  let mut tight_room = Admission::new(1 << 30);
  let mut replay = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut landed_fork,
    &mut empty_st,
    &mut tight_room,
  )
  .unwrap();
  let mut zero_room = Admission::new(0);
  let refused = replay.step(&part.payload, &mut empty_st, &mut zero_room);
  assert!(
    refused
      .as_ref()
      .is_err_and(|err| err.past_admission().is_some()),
    "passed-over revision must charge admission and refuse PastAdmission at zero room: {refused:?}"
  );
  replay.abandon(&mut empty_st).unwrap();
  landed_fork.release(&mut empty_st).unwrap();
}

/// Unpacked delta-expansion bounding in `prepare_file_groups_batch`: a multi-revision file whose
/// raw deltas are small (~13 KiB) but whose reconstructed texts expand past `shard_share` /
/// `max_bytes` (~192 KiB) must split into `BatchWork::FileRev` items bounded by `max_bytes`
/// instead of shipping an unbounded `FileGroupWork` to a single shard.
#[test]
fn prepare_file_groups_batch_splits_delta_expanding_multi_rev_files() {
  let base_len = 12 * 1024;
  let mut texts: Vec<Vec<u8>> = Vec::with_capacity(16);
  for rev in 0..16_usize {
    let mut buf = vec![b'x'; base_len];
    let mark = format!("rev-{rev:04}\n");
    buf[rev * 32..rev * 32 + mark.len()].copy_from_slice(mark.as_bytes());
    texts.push(buf);
  }
  let specs: Vec<(&[u8], Option<usize>)> = texts
    .iter()
    .enumerate()
    .map(|(idx, bytes)| (bytes.as_slice(), idx.checked_sub(1)))
    .collect();
  let (payload, _) = file_push(&specs, ([0; 20], [0; 20], &[]));

  let mut idx = HgIndex::new();
  let mut st = store();
  let mut r = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut r,
  )
  .unwrap();
  // Advance past changelog and manifests to `Stage::Files { file: 0, at: 0 }`.
  while taking.stage_tag() != super::StageTag::File(0) {
    assert_eq!(
      taking.step(&payload, &mut st, &mut r).unwrap(),
      Stepped::More
    );
  }
  // `max_bytes = 64 KiB` across 4 shards (`shard_share = 16 KiB` floored at window); raw deltas
  // are ~13 KiB, while unpacked texts are ~192 KiB > `max_bytes`.
  let batch = taking
    .prepare_batch(&payload, &st, &r, (64 * 1024, 256, 4))
    .expect("expanding multi-rev file must still batch via FileRev split");
  assert!(
    batch
      .iter()
      .all(|item| matches!(item, super::BatchWork::FileRevChain(_))),
    "delta-expanding multi-rev file must split into FileRevChain items, not one FileGroup"
  );
  let rev_count: usize = batch
    .iter()
    .map(|item| match item {
      super::BatchWork::FileRevChain(work) => work.len(),
      _ => 0,
    })
    .sum();
  assert!(
    rev_count < 16,
    "64 KiB budget must bound unpacked FileRevChain revision count below all 16 x 12 KiB revs, got {}",
    rev_count
  );
  taking.abandon(&mut st).unwrap();
}

/// Drives `pipe_intake` to completion using deterministic double-buffered pipelining, returning
/// `(cursor_hits, cursor_misses, saw_tip_nodes)`.
fn drive_w7_pipelined_intake(
  pipe_intake: &mut Intake,
  payload: &[u8],
  pipe_st: &mut ContentStore,
  pipe_room: &mut Admission,
  limits: (u64, usize, usize),
) -> (usize, usize, bool) {
  let mut pipelined: Option<(
    super::NextBatchCursor,
    Vec<super::BatchDone>,
    Option<super::NextBatchCursor>,
  )> = None;
  let mut cursor_hits = 0usize;
  let mut cursor_misses = 0usize;
  let mut saw_tip_nodes = false;
  loop {
    while pipe_intake.step_merge(pipe_st).unwrap() {}
    if pipe_intake.in_files_stage() && !saw_tip_nodes {
      saw_tip_nodes = !pipe_intake.tip_file_nodes(pipe_st, 8).is_empty();
    }
    let next = take_next_pipelined_batch(
      pipe_intake,
      payload,
      (pipe_st, pipe_room, limits),
      &mut pipelined,
      (&mut cursor_hits, &mut cursor_misses),
    );
    if let Some((done, next_cursor)) = next {
      if let Some(cursor) = next_cursor
        && let Some((next_work, after_cursor)) =
          pipe_intake.prepare_batch_from_cursor(payload, pipe_st, pipe_room, &cursor, limits)
      {
        let next_done: Vec<_> = next_work
          .into_iter()
          .map(super::verify_batch_item)
          .collect();
        pipelined = Some((cursor, next_done, after_cursor));
      }
      pipe_intake.apply_batch(pipe_st, pipe_room, done).unwrap();
      continue;
    }
    match pipe_intake.step(payload, pipe_st, pipe_room).unwrap() {
      Stepped::More => {}
      Stepped::Done => return (cursor_hits, cursor_misses, saw_tip_nodes),
      other => panic!("unexpected serial step outcome: {other:?}"),
    }
  }
}

/// Consumes a matching pipelined batch or prepares a fresh batch for `drive_w7_pipelined_intake`.
fn take_next_pipelined_batch(
  pipe_intake: &Intake,
  payload: &[u8],
  (pipe_st, pipe_room, limits): (&ContentStore, &Admission, (u64, usize, usize)),
  pipelined: &mut Option<(
    super::NextBatchCursor,
    Vec<super::BatchDone>,
    Option<super::NextBatchCursor>,
  )>,
  (hits, misses): (&mut usize, &mut usize),
) -> Option<(Vec<super::BatchDone>, Option<super::NextBatchCursor>)> {
  if let Some((expected, done, next_cursor)) = pipelined.take() {
    if pipe_intake.matches_cursor(&expected) {
      *hits += 1;
      return Some((done, next_cursor));
    }
    *misses += 1;
  }
  pipe_intake
    .prepare_batch_pipelined(payload, pipe_st, pipe_room, limits)
    .map(|(work, next_cursor)| {
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      (done, next_cursor)
    })
}

/// W7-HG-PUSH: Do: drive a multi-commit, multi-file, multi-revision changegroup through
/// deterministic double-buffered pipelining (`prepare_batch_pipelined` -> `prepare_batch_from_cursor`
/// -> `step_merge` -> `matches_cursor` -> `apply_batch`) with small item caps so multiple cursor
/// handoffs occur in Changelog, Manifests, FileGroups, and FileRevs, and compare against serial
/// `Intake::step`.
/// Expect: zero cursor mismatches, >0 pipelined cursor handoffs, and bit-exact identical
/// `changesets`, `kept`, and `texts` (including base identities) vs serial intake.
#[test]
fn w7_deterministic_pipelined_cursor_matches_serial_with_zero_discards() {
  let part = stock();
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let mut serial_room = Admission::new(1 << 30);
  let mut serial_intake = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut serial_idx,
    &mut serial_st,
    &mut serial_room,
  )
  .unwrap();
  while more(
    &serial_intake
      .step(&part.payload, &mut serial_st, &mut serial_room)
      .unwrap(),
  ) {}
  let (serial_fork, serial_intaken) = finished(serial_intake);

  let mut pipe_idx = HgIndex::new();
  let mut pipe_st = store();
  let mut pipe_room = Admission::new(1 << 30);
  let mut pipe_intake = Intake::begin(
    (part.version, part.payload.as_slice()),
    &mut pipe_idx,
    &mut pipe_st,
    &mut pipe_room,
  )
  .unwrap();

  let (cursor_hits, cursor_misses, saw_tip_nodes) = drive_w7_pipelined_intake(
    &mut pipe_intake,
    part.payload.as_slice(),
    &mut pipe_st,
    &mut pipe_room,
    (256 * 1024, 3, 4),
  );
  let (pipe_fork, pipe_intaken) = finished(pipe_intake);
  assert!(
    cursor_hits > 0,
    "expected deterministic pipelined cursor handoffs"
  );
  assert_eq!(
    cursor_misses, 0,
    "deterministic pipelined cursor must never mismatch"
  );
  assert!(
    saw_tip_nodes,
    "multi-rev stock changegroup should expose tip file nodes"
  );
  assert_eq!(pipe_intaken.changesets, serial_intaken.changesets);
  assert_eq!(pipe_intaken.kept, serial_intaken.kept);
  assert_eq!(pipe_intaken.texts, serial_intaken.texts);
  serial_fork.release(&mut serial_st).unwrap();
  pipe_fork.release(&mut pipe_st).unwrap();
}

/// Asserts bit-exact parity of `batch` intake metadata and every file revision text vs `serial`.
fn assert_file_intake_parity(
  label: &str,
  (batch_fork, batch_st, batch_intaken): (&HgIndex, &ContentStore, &Intaken),
  (serial_fork, serial_st, serial_intaken): (&HgIndex, &ContentStore, &Intaken),
) {
  assert_eq!(
    batch_intaken.changesets, serial_intaken.changesets,
    "{label}"
  );
  assert_eq!(batch_intaken.kept, serial_intaken.kept, "{label}");
  assert_eq!(batch_intaken.bytes, serial_intaken.bytes, "{label}");
  assert_eq!(batch_intaken.texts, serial_intaken.texts, "{label}");
  for rev in 0..serial_fork.len(serial_st, Log::File(b"f")) {
    assert_eq!(
      batch_fork.revision_text(batch_st, Log::File(b"f"), rev),
      serial_fork.revision_text(serial_st, Log::File(b"f"), rev),
      "{label}: file rev {rev} text mismatch"
    );
  }
}

/// Drives batched intake over `payload` and returns `(fork, intaken, file_groups, file_revs)`.
fn run_batched_counting_file_work(
  label: &str,
  payload: &[u8],
  index: &mut HgIndex,
  st: &mut ContentStore,
  caps: (u64, usize, usize),
) -> (HgIndex, Intaken, usize, usize) {
  let mut batch_room = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload),
    index,
    st,
    &mut batch_room,
  )
  .unwrap();
  let (mut file_groups, mut file_revs) = (0usize, 0usize);
  loop {
    while taking.step_merge(st).unwrap() {}
    if let Some(work) = taking.prepare_batch(payload, st, &batch_room, caps) {
      file_groups += work
        .iter()
        .filter(|item| matches!(item, super::BatchWork::FileGroup(_)))
        .count();
      file_revs += work
        .iter()
        .filter(|item| matches!(item, super::BatchWork::FileRevChain(_)))
        .count();
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking.apply_batch(st, &mut batch_room, done).unwrap();
      continue;
    }
    match taking.step(payload, st, &mut batch_room).unwrap() {
      Stepped::More => {}
      Stepped::Done => break,
      other => panic!("{label}: unexpected serial step: {other:?}"),
    }
  }
  let (fork, intaken) = finished(taking);
  (fork, intaken, file_groups, file_revs)
}

/// Counts `BatchWork::FileGroup` and `BatchWork::FileRev` items across a batched intake run,
/// asserting bit-exact parity against serial `Intake::step`.
fn assert_file_batch_case_matches_serial(
  label: &str,
  specs: &[(&[u8], Option<usize>)],
  caps: (u64, usize, usize),
  (want_groups, want_revs): (bool, bool),
) {
  let (payload, _) = file_push(specs, ([0; 20], [0; 20], &[]));
  let part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: payload.clone(),
    ..stock()
  };
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();
  let mut batch_idx = HgIndex::new();
  let mut batch_st = store();
  let (batch_fork, batch_intaken, file_groups, file_revs) =
    run_batched_counting_file_work(label, &payload, &mut batch_idx, &mut batch_st, caps);
  assert_eq!(
    file_groups > 0,
    want_groups,
    "{label}: expected file_groups={want_groups}, got {file_groups}"
  );
  assert_eq!(
    file_revs > 0,
    want_revs,
    "{label}: expected file_revs={want_revs}, got {file_revs}"
  );
  assert_file_intake_parity(
    label,
    (&batch_fork, &batch_st, &batch_intaken),
    (&serial_fork, &serial_st, &serial_intaken),
  );
  serial_fork.release(&mut serial_st).unwrap();
  batch_fork.release(&mut batch_st).unwrap();
}

/// Checks `matches_cursor_stage` vs `matches_cursor` after one applied batch, draining segments
/// and merges and incrementing `(segment_gates, merge_gates, aligned)`.
fn check_cursor_stage_gates(
  taking: &mut Intake,
  st: &mut ContentStore,
  cursor: &super::NextBatchCursor,
  stale: Option<&super::NextBatchCursor>,
  counts: &mut (usize, usize, usize),
) {
  if let Some(prev) = stale {
    assert!(!taking.matches_cursor_stage(prev));
  }
  if taking.has_segment() {
    assert!(taking.matches_cursor_stage(cursor) && !taking.matches_cursor(cursor));
    counts.0 += 1;
  }
  if taking.merging() {
    assert!(taking.matches_cursor_stage(cursor) && !taking.matches_cursor(cursor));
    counts.1 += 1;
  }
  while taking.take_segment().is_some() {}
  while taking.step_merge(st).unwrap() {}
  assert!(taking.matches_cursor_stage(cursor) && taking.matches_cursor(cursor));
  counts.2 += 1;
}

/// Exercises `matches_cursor_stage` vs `matches_cursor` when `has_segment()` and `merging()` are
/// true (plus a mismatched cursor), verifying non-vacuously that both gates fired.
fn assert_cursor_stage_vs_ready_on_segments_and_merges() {
  // 96 revisions seal >= 2 own index runs (~4 KiB window) so size-tiered `merging()` fires.
  let texts: Vec<Vec<u8>> = (0..96_usize)
    .map(|rev| format!("rev-{rev:03}-payload\n").into_bytes())
    .collect();
  let specs: Vec<(&[u8], Option<usize>)> = texts
    .iter()
    .enumerate()
    .map(|(idx, bytes)| (bytes.as_slice(), idx.checked_sub(1)))
    .collect();
  let (payload, _) = file_push(&specs, ([0; 20], [0; 20], &[]));
  let mut idx = HgIndex::new();
  let mut st = store();
  let mut r = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut r,
  )
  .unwrap()
  .cutting(1);
  let mut counts = (0usize, 0usize, 0usize);
  let mut first_cursor = None;
  loop {
    while taking.take_segment().is_some() {}
    while taking.step_merge(&mut st).unwrap() {}
    if let Some((work, next_cursor)) =
      taking.prepare_batch_pipelined(&payload, &st, &r, (64 * 1024, 2, 4))
    {
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking.apply_batch(&mut st, &mut r, done).unwrap();
      if let Some(cursor) = next_cursor {
        check_cursor_stage_gates(
          &mut taking,
          &mut st,
          &cursor,
          first_cursor.as_ref(),
          &mut counts,
        );
        first_cursor.get_or_insert(cursor);
      }
      continue;
    }
    if !more(&taking.step(&payload, &mut st, &mut r).unwrap()) {
      break;
    }
  }
  assert!(
    counts.0 > 0 && counts.1 > 0 && counts.2 > 0,
    "expected segment, merge, and aligned cursor gates to fire: {counts:?}"
  );
  let (fork, _) = finished(taking);
  fork.release(&mut st).unwrap();
}

/// Checks `PrehashedBytes::uses_windows` boundaries and `PrehashedBytes::Windows` base recovery in
/// `materialize_group_base`.
fn assert_uses_windows_and_materialize_windows_base(big_sample: &[u8]) {
  use super::super::commit::PrehashedBytes;

  assert!(
    !PrehashedBytes::uses_windows(0, WINDOW)
      && !PrehashedBytes::uses_windows(WINDOW, WINDOW)
      && PrehashedBytes::uses_windows(WINDOW + 1, WINDOW)
      && !PrehashedBytes::uses_windows(WINDOW + 1, WINDOW + 1)
  );
  let (is_windows, recovered, out_of_range) =
    super::batch::test_materialize_windows_base(big_sample.to_vec(), WINDOW);
  assert!(
    is_windows,
    "multi-window sample must hash as PrehashedBytes::Windows"
  );
  assert_eq!(recovered.as_deref(), Some(big_sample));
  assert_eq!(out_of_range, None);
}

/// Exercises early `FileGroupResume` (`GroupBase::Rev` materialization for both `last` and
/// `cache`), comparing against serial `Intake::step`.
fn assert_early_file_group_resume(big_sample: &[u8]) {
  assert_uses_windows_and_materialize_windows_base(big_sample);
  let specs: &[(&[u8], Option<usize>)] = &[
    (b"alpha\n", None),
    (b"alpha\nbeta\n", Some(0)),
    (b"alpha\nbeta\ngamma\n", Some(1)),
    (b"alpha\ndelta\n", Some(0)),
  ];
  let (payload, _) = file_push(specs, ([0; 20], [0; 20], &[]));
  let part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: payload.clone(),
    ..stock()
  };
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut idx = HgIndex::new();
  let mut st = store();
  let mut r = room();
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut r,
  )
  .unwrap();
  while !taking.in_files_stage() {
    assert!(more(&taking.step(&payload, &mut st, &mut r).unwrap()));
  }
  let mut work = taking
    .prepare_batch(&payload, &st, &r, (64 * 1024, 64, 4))
    .expect("plain file prepares as FileGroup");
  // Rev 0 (6 B) + rev 1 (11 B) = 17 B fits; rev 2 (17 B) exceeds 17 B and forces early resume
  // with `last = GroupBase::Rev(1)` and `cache = { rev0: GroupBase::Rev(0) }`.
  let super::BatchWork::FileGroup(group) = &mut work[0] else {
    panic!("expected BatchWork::FileGroup for early resume test");
  };
  group.cap_group_bytes(17);
  let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
  assert!(
    done[0].has_file_group_resume(),
    "capped FileGroupWork must stop early with FileGroupResume"
  );
  taking.apply_batch(&mut st, &mut r, done).unwrap();
  while more(&taking.step(&payload, &mut st, &mut r).unwrap()) {}
  let (resumed_fork, resumed_intaken) = finished(taking);
  assert_file_intake_parity(
    "early-file-group-resume",
    (&resumed_fork, &st, &resumed_intaken),
    (&serial_fork, &serial_st, &serial_intaken),
  );
  serial_fork.release(&mut serial_st).unwrap();
  resumed_fork.release(&mut st).unwrap();
}

/// W9-HG-STEAL: Do: run batched verification over multi-revision files covering single-window
/// `FileGroup` (metadata-free zero-clone `GroupBase::Rev` AND metadata-bearing `copy:` header
/// `GroupBase::Owned`), multi-window `FileGroup` (`text_len > WINDOW` with
/// `unpacked_cap <= shard_share`), multi-window `FileRev` (`done.hashed_bytes.into_bytes()`
/// recovery), early `FileGroupResume` (`GroupBase::Rev` and `PrehashedBytes::Windows`
/// materialization), and `matches_cursor_stage` vs `matches_cursor` across `has_segment()` and
/// `merging()` states, comparing every stored revision text and `Intaken` record against serial
/// `Intake::step`.
/// Expect: bit-exact parity across all cases, non-vacuous `FileGroup` and `FileRev` batches,
/// early `FileGroupResume` round-trip parity, and exact `matches_cursor_stage` vs `matches_cursor`
/// divergence while segments or merges are pending.
#[test]
fn w9_zero_clone_file_revs_and_groups_match_serial_with_metadata_and_multi_window() {
  let meta_a: Vec<u8> = [
    &b"\x01\ncopy: orig\ncopyrev: "[..],
    &[b'a'; 40],
    b"\n\x01\nline 0\n",
  ]
  .concat();
  let meta_b: Vec<u8> = [&meta_a[..], b"line 1\n"].concat();
  let meta_c: Vec<u8> = [&meta_b[..], b"line 2\n"].concat();
  let big_len = WINDOW * 2 + 173;
  let mut big0 = vec![b'm'; big_len];
  big0[0..8].copy_from_slice(b"bigrev0\n");
  let mut big1 = big0.clone();
  big1[big_len - 8..].copy_from_slice(b"bigrev1\n");
  let mut big2 = big1.clone();
  big2[WINDOW..WINDOW + 8].copy_from_slice(b"bigrev2\n");

  assert_file_batch_case_matches_serial(
    "metadata-single-window",
    &[
      (meta_a.as_slice(), None),
      (meta_b.as_slice(), Some(0)),
      (meta_c.as_slice(), Some(1)),
    ],
    (64 * 1024, 64, 4),
    (true, false),
  );
  assert_file_batch_case_matches_serial(
    "plain-single-window",
    &[
      (b"alpha\n".as_slice(), None),
      (b"alpha\nbeta\n".as_slice(), Some(0)),
      (b"alpha\nbeta\ngamma\n".as_slice(), Some(1)),
      (b"alpha\ndelta\n".as_slice(), Some(0)),
    ],
    (64 * 1024, 64, 4),
    (true, false),
  );
  // Multi-window `FileGroup`: `big_len > WINDOW`, while `unpacked_cap (~34 KiB) <= shard_share (64 KiB)`.
  assert_file_batch_case_matches_serial(
    "multi-window-file-group",
    &[
      (big0.as_slice(), None),
      (big1.as_slice(), Some(0)),
      (big2.as_slice(), Some(1)),
      (big0.as_slice(), Some(0)),
    ],
    (256 * 1024, 64, 4),
    (true, false),
  );
  // Multi-window `FileRev`: `unpacked_cap (~34 KiB) > shard_share (16 KiB)` forces `FileRev` split.
  assert_file_batch_case_matches_serial(
    "multi-window-file-rev",
    &[
      (big0.as_slice(), None),
      (big1.as_slice(), Some(0)),
      (big2.as_slice(), Some(1)),
      (big0.as_slice(), Some(0)),
    ],
    (64 * 1024, 64, 4),
    (false, true),
  );
  assert_cursor_stage_vs_ready_on_segments_and_merges();
  assert_early_file_group_resume(&big0);
}

/// One generated file or manifest revision for [`multi_branch_multi_file_part`].
struct GeneratedRev {
  node: Node,
  p1: Node,
  text: Vec<u8>,
  base: Option<(Node, Vec<u8>)>,
  link: Node,
}

/// Encodes one whole or delta revision into changegroup 03 buffer `out`.
fn encode_generated_rev(rev: &GeneratedRev, out: &mut Vec<u8>) {
  use crate::changegroup::{self as cg, Revision, Version};
  use crate::{NULL_NODE, delta};
  match &rev.base {
    None => {
      let item = Revision {
        node: rev.node,
        p1: rev.p1,
        p2: NULL_NODE,
        base: NULL_NODE,
        link: rev.link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &rev.text,
        sidedata: None,
      };
      cg::put_revision_whole(&item, Version::V03, out).unwrap();
    }
    Some((bnode, btext)) => {
      let mut data = Vec::new();
      delta::encode_lines(btext, &rev.text, &mut data).unwrap();
      let item = Revision {
        node: rev.node,
        p1: rev.p1,
        p2: NULL_NODE,
        base: *bnode,
        link: rev.link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: &data,
        sidedata: None,
      };
      cg::put_revision(&item, Version::V03, out).unwrap();
    }
  }
}

/// Encodes generated changelog, manifest, and file groups into a changegroup 03 payload.
fn encode_multi_branch_payload(
  cs_out: &[GeneratedRev],
  mf_out: &[GeneratedRev],
  file_revs: &[Vec<GeneratedRev>],
) -> Vec<u8> {
  use crate::changegroup as cg;
  let mut out = Vec::new();
  for rev in cs_out {
    encode_generated_rev(rev, &mut out);
  }
  cg::put_end(&mut out);
  for rev in mf_out {
    encode_generated_rev(rev, &mut out);
  }
  cg::put_end(&mut out);
  cg::put_end(&mut out);
  for (f, revs) in file_revs.iter().enumerate() {
    if revs.is_empty() {
      continue;
    }
    let fname = format!("dir/file-{f:02}.txt").into_bytes();
    cg::put_name(&fname, &mut out).unwrap();
    for rev in revs {
      encode_generated_rev(rev, &mut out);
    }
    cg::put_end(&mut out);
  }
  cg::put_end(&mut out);
  out
}

/// Builds manifest text from sorted `(path, node)` pairs for [`multi_branch_multi_file_part`].
fn render_branch_manifest(entries: &[(Vec<u8>, Node)]) -> Vec<u8> {
  let mut mf_text = Vec::new();
  for (path, fnode) in entries {
    mf_text.extend_from_slice(path);
    mf_text.push(0);
    crate::pushkey::encode_hex(fnode, &mut mf_text);
    mf_text.push(b'\n');
  }
  mf_text
}

/// Builds a multi-file, multi-branch (`default`, `feature`, `stable`), multi-snapshot changegroup
/// 03 of `count` commits with alternating branch switches and file updates so manifest sub-chains
/// span non-adjacent bases and encoded `HgIndex` rows exceed `WINDOW` (`SortedRunBuilder` fires).
fn multi_branch_multi_file_part(count: usize, file_count: usize) -> ChangegroupPart {
  use crate::changegroup::Version;
  use crate::{NULL_NODE, node};
  let branches = [&b"default"[..], &b"feature"[..], &b"stable"[..]];
  let mut branch_cs = [NULL_NODE; 3];
  let mut branch_mf = [NULL_NODE; 3];
  let mut branch_files: [Vec<(Vec<u8>, Node)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
  let mut file_revs: Vec<Vec<GeneratedRev>> = (0..file_count).map(|_| Vec::new()).collect();
  let mut cs_out = Vec::new();
  let mut mf_out = Vec::new();
  let mut prev_mf = (NULL_NODE, Vec::new());

  for idx in 0..count {
    let b = idx % branches.len();
    let f = idx % file_count;
    let fname = format!("dir/file-{f:02}.txt").into_bytes();
    let f_p1 = file_revs[f].last().map_or(NULL_NODE, |rev| rev.node);
    let f_prev_text = file_revs[f].last().map(|rev| rev.text.clone());
    let f_text = format!("commit {idx} on branch {b} file {f}\nline-a-{idx}\n").into_bytes();
    let f_node = node::compute(&f_p1, &NULL_NODE, &f_text).unwrap();

    if let Some(pos) = branch_files[b].iter().position(|(p, _)| *p == fname) {
      branch_files[b][pos].1 = f_node;
    } else {
      branch_files[b].push((fname.clone(), f_node));
      branch_files[b].sort_by(|l, r| l.0.cmp(&r.0));
    }
    let mf_text = render_branch_manifest(&branch_files[b]);
    let mf_p1 = branch_mf[b];
    let mf_node = node::compute(&mf_p1, &NULL_NODE, &mf_text).unwrap();

    let cs_p1 = branch_cs[b];
    let mut cs_text = Vec::new();
    crate::pushkey::encode_hex(&mf_node, &mut cs_text);
    cs_text.extend_from_slice(b"\ntest\n0 0");
    if b != 0 {
      cs_text.extend_from_slice(b" branch:");
      cs_text.extend_from_slice(branches[b]);
    }
    cs_text.push(b'\n');
    cs_text.extend_from_slice(&fname);
    cs_text.extend_from_slice(b"\n\ncommit ");
    cs_text.extend_from_slice(idx.to_string().as_bytes());
    let cs_node = node::compute(&cs_p1, &NULL_NODE, &cs_text).unwrap();

    cs_out.push(GeneratedRev {
      node: cs_node,
      p1: cs_p1,
      text: cs_text,
      base: None,
      link: cs_node,
    });
    let mf_base = (idx != 0 && idx % 17 != 0).then(|| prev_mf.clone());
    mf_out.push(GeneratedRev {
      node: mf_node,
      p1: mf_p1,
      text: mf_text.clone(),
      base: mf_base,
      link: cs_node,
    });
    file_revs[f].push(GeneratedRev {
      node: f_node,
      p1: f_p1,
      text: f_text,
      base: f_prev_text.map(|t| (f_p1, t)),
      link: cs_node,
    });
    branch_cs[b] = cs_node;
    branch_mf[b] = mf_node;
    prev_mf = (mf_node, mf_text);
  }
  ChangegroupPart {
    version: Version::V03,
    payload: encode_multi_branch_payload(&cs_out, &mf_out, &file_revs),
    ..stock()
  }
}

/// Runs batched intake (`prepare_batch_pipelined` + `verify_batch_item` + `apply_batch`) over
/// `part` and returns `(fork, intaken, manifest_chains, file_groups)` or the first refusal.
fn run_batched_full(
  part: &ChangegroupPart,
  index: &mut HgIndex,
  st: &mut ContentStore,
  caps: (u64, usize, usize),
) -> Result<(HgIndex, Intaken, usize, usize), Refused> {
  let mut r = room();
  let mut taking = Intake::begin((part.version, part.payload.as_slice()), index, st, &mut r)?;
  let (mut chains, mut groups) = (0usize, 0usize);
  loop {
    while taking.step_merge(st)? {}
    if let Some((work, _)) = taking.prepare_batch_pipelined(&part.payload, st, &r, caps) {
      chains += work
        .iter()
        .filter(|w| matches!(w, super::BatchWork::Manifest(_)))
        .count();
      groups += work
        .iter()
        .filter(|w| matches!(w, super::BatchWork::FileGroup(_)))
        .count();
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking.apply_batch(st, &mut r, done)?;
      continue;
    }
    if taking.step(&part.payload, st, &mut r)? != Stepped::More {
      break;
    }
  }
  let (fork, intaken) = taking
    .finish()
    .map_err(|_| Refused::Unindexed(crate::index::Refused::Unread { rev: 0 }.into()))?;
  Ok((fork, intaken, chains, groups))
}

/// Asserts byte-for-byte parity across every `HgIndex` row and head query between two forks.
fn assert_hg_index_rows_match(
  (batch_fork, batch_st): (&mut HgIndex, &ContentStore),
  (serial_fork, serial_st): (&mut HgIndex, &ContentStore),
) {
  assert_eq!(
    batch_fork.topological_head_nodes(batch_st),
    serial_fork.topological_head_nodes(serial_st)
  );
  assert_eq!(
    batch_fork.branch_heads().head_revs(),
    serial_fork.branch_heads().head_revs()
  );
  let serial_rows: Vec<(Vec<u8>, Vec<u8>)> = serial_fork
    .rows()
    .iter(serial_st)
    .map(|row| (row.key().to_vec(), row.body().to_vec()))
    .collect();
  let batch_rows: Vec<(Vec<u8>, Vec<u8>)> = batch_fork
    .rows()
    .iter(batch_st)
    .map(|row| (row.key().to_vec(), row.body().to_vec()))
    .collect();
  assert_eq!(
    batch_rows, serial_rows,
    "BulkIndexBatch / SortedRunBuilder rows must be byte-for-byte identical to serial Intake"
  );
}

/// W12-A1b (differential byte-parity oracle + non-vacuity for `ManifestChainWork` &
/// `SortedRunBuilder` bulk `HgIndex` intake):
/// Do: push a 140-commit, 8-file, 3-branch (`default`, `feature`, `stable`), multi-snapshot
/// changegroup through BOTH serial `Intake::step` and batched `prepare_batch_pipelined` +
/// `verify_batch_item` + `apply_batch` (`BulkIndexBatch` -> `SortedRunBuilder`).
/// Expect: byte-identical `Intaken`, byte-identical `HgIndex` rows across all tables (changelog,
/// manifest, filelogs, node maps), identical `branch_heads` and `topological_head_nodes`,
/// identical `ContentId`s, AND non-vacuity `sorted_run_hg_rows > 0`, `manifest_chains >= 2`,
/// `file_groups > 0`.
#[test]
fn w12_a1b_bulk_manifest_chain_and_sorted_run_matches_serial_oracle() {
  let part = multi_branch_multi_file_part(140, 8);
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut batch_idx = HgIndex::new();
  let mut batch_st = store();
  let (mut batch_fork, batch_intaken, chains, groups) =
    run_batched_full(&part, &mut batch_idx, &mut batch_st, (1 << 20, 256, 8)).unwrap();

  assert!(batch_intaken.sorted_run_hg_rows > 0 && chains >= 2 && groups >= 8);
  assert_eq!(batch_intaken.changesets, serial_intaken.changesets);
  assert_eq!(batch_intaken.kept, serial_intaken.kept);
  assert_eq!(batch_intaken.bytes, serial_intaken.bytes);
  assert_eq!(batch_intaken.texts, serial_intaken.texts);
  assert_hg_index_rows_match((&mut batch_fork, &batch_st), (&mut serial_fork, &serial_st));
  serial_fork.release(&mut serial_st).unwrap();
  batch_fork.release(&mut batch_st).unwrap();
}

/// Asserts that batched intake and serial `Intake::step` refuse `part` with the exact same
/// `Refused` variant and payload.
fn assert_hostile_batch_matches_serial(label: &str, part: &ChangegroupPart) {
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let serial_err = intake(part, &mut serial_idx, &mut serial_st, &mut room())
    .err()
    .unwrap_or_else(|| panic!("{label}: serial intake must refuse"));

  let mut batch_idx = HgIndex::new();
  let mut batch_st = store();
  let batch_err = run_batched_full(part, &mut batch_idx, &mut batch_st, (1 << 20, 64, 4))
    .err()
    .unwrap_or_else(|| panic!("{label}: batched intake must refuse"));

  assert_eq!(
    batch_err, serial_err,
    "{label}: parallel/batched refusal must match serial refusal exactly"
  );
}

/// W12-A1b (refusal precedence & SHA-1DC / corrupt-manifest / corrupt-delta parity):
/// Do: feed hostile changegroups covering:
///   (a) corrupt mpatch delta inside a manifest sub-chain;
///   (b) corrupt mpatch delta inside a file group;
///   (c) corrupt SHA-1 node hash in changelog, manifest sub-chain, and file group;
///   (d) invalid manifest line (valid SHA-1 over malformed manifest bytes) in a manifest sub-chain;
///   (e) refusal precedence: two distinct faults in the same batch (corrupt delta on rev 2 AND
///       corrupt SHA-1 on rev 4) -> must report the earlier changegroup-order fault;
///   (f) SHA-1DC collision detection parity on SHAttered-1 and SHAttered-2 through `node::Hasher`.
/// Expect: exact `Refused` variant & payload parity between parallel batched and serial paths on
/// every case, and `Err(CollisionAttack)` on both SHAttered vectors.
#[test]
fn w12_a1b_refusal_precedence_corrupt_delta_sha1_manifest_and_sha1dc_parity() {
  let base_part = multi_branch_multi_file_part(12, 4);
  let encode_part = |cg: &crate::changegroup::Changegroup<'_>| {
    let mut payload = Vec::new();
    cg.encode(&mut payload).unwrap();
    ChangegroupPart {
      version: base_part.version,
      payload,
      ..base_part.clone()
    }
  };

  // (a) Corrupt delta inside manifest sub-chain (rev 3).
  let mut cg_mf_delta =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let mf3 = cg_mf_delta.manifests.start + 3;
  cg_mf_delta.revisions[mf3].data = &[0xff, 0xff, 0xff, 0xff, 0x00];
  let mf_delta_part = encode_part(&cg_mf_delta);
  assert_hostile_batch_matches_serial("corrupt-manifest-delta", &mf_delta_part);

  // (b) Corrupt delta inside file group (file 0, rev 1).
  let mut cg_file_delta =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let f0_r1 = cg_file_delta.files[0].revisions.start + 1;
  cg_file_delta.revisions[f0_r1].data = &[0xff, 0xff, 0xff, 0xff, 0x00];
  let file_delta_part = encode_part(&cg_file_delta);
  assert_hostile_batch_matches_serial("corrupt-file-delta", &file_delta_part);

  // (c1) Corrupt SHA-1 hash in changelog (rev 3).
  let mut cg_cs_sha =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let cs3 = cg_cs_sha.changelog.start + 3;
  cg_cs_sha.revisions[cs3].node[0] ^= 0x55;
  let cs_sha_part = encode_part(&cg_cs_sha);
  assert_hostile_batch_matches_serial("corrupt-changelog-sha1", &cs_sha_part);

  // (c2) Corrupt SHA-1 hash in manifest sub-chain (rev 4).
  let mut cg_mf_sha =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let mf4 = cg_mf_sha.manifests.start + 4;
  cg_mf_sha.revisions[mf4].node[0] ^= 0xaa;
  let mf_sha_part = encode_part(&cg_mf_sha);
  assert_hostile_batch_matches_serial("corrupt-manifest-sha1", &mf_sha_part);

  // (c3) Corrupt SHA-1 hash in file group (file 1, rev 1).
  let mut cg_file_sha =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let f1_r1 = cg_file_sha.files[1].revisions.start + 1;
  cg_file_sha.revisions[f1_r1].node[0] ^= 0x33;
  let file_sha_part = encode_part(&cg_file_sha);
  assert_hostile_batch_matches_serial("corrupt-file-sha1", &file_sha_part);

  // (d) Invalid manifest line with valid SHA-1 inside a manifest sub-chain.
  let mut cg_bad_mf =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let bad_line = b"malformed-manifest-line-without-nul\n";
  let bad_mf_idx = cg_bad_mf.manifests.start + 3;
  let p1 = cg_bad_mf.revisions[bad_mf_idx].p1;
  let p2 = cg_bad_mf.revisions[bad_mf_idx].p2;
  let bad_node = crate::node::compute(&p1, &p2, bad_line).unwrap();
  let mut bad_delta = Vec::new();
  crate::delta::encode_full_text(bad_line, &mut bad_delta).unwrap();
  cg_bad_mf.revisions[bad_mf_idx].node = bad_node;
  cg_bad_mf.revisions[bad_mf_idx].base = crate::NULL_NODE;
  cg_bad_mf.revisions[bad_mf_idx].data = &bad_delta;
  let bad_mf_part = encode_part(&cg_bad_mf);
  assert_hostile_batch_matches_serial("invalid-manifest-line", &bad_mf_part);

  // (e) Refusal precedence: corrupt delta on manifest rev 2 AND corrupt SHA-1 on manifest rev 5
  // inside the SAME parallel manifest batch -> must return rev 2's Delta refusal, never rev 5's.
  let mut cg_prec =
    crate::changegroup::Changegroup::decode(&base_part.payload, base_part.version, &mut room())
      .unwrap();
  let mf2 = cg_prec.manifests.start + 2;
  let mf5 = cg_prec.manifests.start + 5;
  cg_prec.revisions[mf2].data = &[0xff, 0xff, 0xff, 0xff, 0x00];
  cg_prec.revisions[mf5].node[0] ^= 0xff;
  let prec_part = encode_part(&cg_prec);
  assert_hostile_batch_matches_serial("refusal-precedence-same-batch", &prec_part);

  // (f) SHA-1DC collision parity on SHAttered-1 and SHAttered-2 through `node::sha1` (the exact
  // SHA-1DC hasher `node::check` uses in both serial `Intake::step` and parallel `verify_batch_item`).
  const SHATTERED_1: &[u8] = include_bytes!("../../fixtures/sha1dc/shattered-1.prefix.bin");
  const SHATTERED_2: &[u8] = include_bytes!("../../fixtures/sha1dc/shattered-2.prefix.bin");
  let expected_sha1 = crate::fixtures::node("f92d74e3874587aaf443d1db961d4e26dde13e9c");
  for vector in [SHATTERED_1, SHATTERED_2] {
    assert_eq!(
      crate::node::sha1(vector),
      Err(crate::node::CollisionAttack {
        sha1: expected_sha1
      }),
      "SHA-1DC must refuse SHAttered collision vector with plain SHA-1"
    );
  }
}

/// Drives `prepare_batch_plan` + `run_compose_task` + `finish` + `verify_batch_item` +
/// `apply_batch` to completion, returning `(fork, intaken, manifest_compose_tasks,
/// filerev_compose_tasks, manifest_sorted_rows)`.
fn run_compose_plan_full(
  part: &ChangegroupPart,
  index: &mut HgIndex,
  st: &mut ContentStore,
  caps: (u64, usize, usize),
) -> Result<(HgIndex, Intaken, usize, usize, u64), Refused> {
  let mut r = room();
  let mut taking = Intake::begin((part.version, part.payload.as_slice()), index, st, &mut r)?;
  let (mut mf_tasks, mut fr_tasks, mut mf_sorted_rows) = (0usize, 0usize, 0u64);
  let mut prev_sorted = 0u64;
  loop {
    while taking.step_merge(st)? {}
    let in_manifests = taking.stage_kind() == "manifests";
    if let Some(prepared) = taking.prepare_batch_plan(&part.payload, st, &r, caps) {
      let (work, _) = match prepared {
        super::PreparedBatch::Ready(batch, cursor) => (batch, cursor),
        super::PreparedBatch::Compose(plan) => {
          let tasks = plan.take_compose_tasks();
          if in_manifests {
            mf_tasks += tasks.len();
          } else {
            fr_tasks += tasks.len();
          }
          let done: Vec<_> = tasks.into_iter().map(super::run_compose_task).collect();
          plan.finish(done).expect("compose plan must materialize")
        }
      };
      let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      taking.apply_batch(st, &mut r, done)?;
      continue;
    }
    let was_manifests = taking.stage_kind() == "manifests";
    let stepped = taking.step(&part.payload, st, &mut r)?;
    if was_manifests && taking.stage_kind() != "manifests" {
      mf_sorted_rows = mf_sorted_rows.saturating_add(
        taking
          .intaken_sorted_run_rows_for_test()
          .saturating_sub(prev_sorted),
      );
      prev_sorted = taking.intaken_sorted_run_rows_for_test();
    } else if !was_manifests {
      prev_sorted = taking.intaken_sorted_run_rows_for_test();
    }
    if stepped != Stepped::More {
      break;
    }
  }
  let (fork, intaken) = taking
    .finish()
    .map_err(|_| Refused::Unindexed(crate::index::Refused::Unread { rev: 0 }.into()))?;
  Ok((fork, intaken, mf_tasks, fr_tasks, mf_sorted_rows))
}

/// Builds a multi-branch generaldelta changegroup 03 with frequent branch switches (`base = p1`
/// across 3 branches plus a mid-history `NULL_NODE` snapshot and a genuine 0-byte empty manifest)
/// so manifest sub-chains exercise intra-chunk branch retention, cross-batch bases, `NodeOnly`
/// anchors, and `SortedRunBuilder` emission.
fn multibranch_generaldelta_manifests_part(count: usize) -> ChangegroupPart {
  use crate::changegroup::Version;
  use crate::{NULL_NODE, node};
  let branches = [&b"default"[..], &b"feature"[..], &b"stable"[..]];
  let mut branch_cs = [NULL_NODE; 3];
  let mut branch_mf = [NULL_NODE; 3];
  let mut branch_mf_text: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
  let mut branch_files: [Vec<(Vec<u8>, Node)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
  let mut file_revs: Vec<Vec<GeneratedRev>> = (0..6).map(|_| Vec::new()).collect();
  let mut cs_out = Vec::new();
  let mut mf_out = Vec::new();
  for idx in 0..count {
    // Switch branches every 5 commits so intra-batch linear runs span 5 deltas (`run_compose_task`).
    let b = (idx / 5) % branches.len();
    let f = idx % 6;
    let fname = format!("dir/file-{f:02}.txt").into_bytes();
    let f_p1 = file_revs[f].last().map_or(NULL_NODE, |rev| rev.node);
    let f_prev_text = file_revs[f].last().map(|rev| rev.text.clone());
    let f_text = format!("def rev_{idx}():\n    return {b}\n").into_bytes();
    let f_node = node::compute(&f_p1, &NULL_NODE, &f_text).unwrap();
    if let Some(pos) = branch_files[b].iter().position(|(p, _)| *p == fname) {
      branch_files[b][pos].1 = f_node;
    } else {
      branch_files[b].push((fname.clone(), f_node));
      branch_files[b].sort_by(|l, r| l.0.cmp(&r.0));
    }
    // Include one genuine 0-byte empty manifest at commit 30 to exercise `ChainAnchor::Full` vs `NodeOnly`.
    let mf_text = if idx == 30 {
      Vec::new()
    } else {
      render_branch_manifest(&branch_files[b])
    };
    let mf_p1 = branch_mf[b];
    let mf_node = node::compute(&mf_p1, &NULL_NODE, &mf_text).unwrap();
    let cs_p1 = branch_cs[b];
    let mut cs_text = Vec::new();
    crate::pushkey::encode_hex(&mf_node, &mut cs_text);
    cs_text.extend_from_slice(b"\ntest\n0 0");
    if b != 0 {
      cs_text.extend_from_slice(b" branch:");
      cs_text.extend_from_slice(branches[b]);
    }
    cs_text.push(b'\n');
    cs_text.extend_from_slice(&fname);
    cs_text.extend_from_slice(b"\n\ncommit ");
    cs_text.extend_from_slice(idx.to_string().as_bytes());
    let cs_node = node::compute(&cs_p1, &NULL_NODE, &cs_text).unwrap();
    cs_out.push(GeneratedRev {
      node: cs_node,
      p1: cs_p1,
      text: cs_text,
      base: None,
      link: cs_node,
    });
    let mf_base = if mf_p1 == NULL_NODE || idx == 30 || idx == 75 {
      None
    } else {
      Some((mf_p1, branch_mf_text[b].clone()))
    };
    mf_out.push(GeneratedRev {
      node: mf_node,
      p1: mf_p1,
      text: mf_text.clone(),
      base: mf_base,
      link: cs_node,
    });
    file_revs[f].push(GeneratedRev {
      node: f_node,
      p1: f_p1,
      text: f_text,
      base: f_prev_text.map(|t| (f_p1, t)),
      link: cs_node,
    });
    branch_cs[b] = cs_node;
    branch_mf[b] = mf_node;
    branch_mf_text[b] = mf_text;
  }
  ChangegroupPart {
    version: Version::V03,
    payload: encode_multi_branch_payload(&cs_out, &mf_out, &file_revs),
    ..stock()
  }
}

/// Asserts `prepare_batch_plan` + `run_compose_task` parity against serial `Intake::step` on a
/// metadata-bearing (`\x01\n`) single-window multi-revision file (`contrib/revsetbenchmarks.py`
/// edge case).
fn assert_compose_metadata_file_parity() {
  let mut meta_revs: Vec<Vec<u8>> = Vec::with_capacity(16);
  let header =
    b"\x01\ncopy: contrib/oldbench.py\ncopyrev: 1111111111111111111111111111111111111111\n\x01\n";
  for rev in 0..16_usize {
    let mut body = Vec::with_capacity(2048);
    if rev == 0 || rev % 5 == 0 {
      body.extend_from_slice(header);
    }
    for line in 0..48_usize {
      body.extend_from_slice(
        format!("bench_rev_{rev:02}_line_{line:02}_payload_padding\n").as_bytes(),
      );
    }
    assert!(body.len() < WINDOW, "test fixture must stay single-window");
    meta_revs.push(body);
  }
  let meta_specs: Vec<(&[u8], Option<usize>)> = meta_revs
    .iter()
    .enumerate()
    .map(|(i, bytes)| {
      let base = match i {
        0 => None,
        8 => Some(0),
        12 => Some(5),
        _ => Some(i - 1),
      };
      (bytes.as_slice(), base)
    })
    .collect();
  let (meta_payload, _) = file_push(&meta_specs, ([0; 20], [0; 20], &[]));
  let meta_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: meta_payload,
    ..stock()
  };

  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_fork, serial_intaken, _) =
    intake(&meta_part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut comp_idx = HgIndex::new();
  let mut comp_st = store();
  let (mut comp_fork, comp_intaken, _, fr_tasks, _) =
    run_compose_plan_full(&meta_part, &mut comp_idx, &mut comp_st, (40 * 1024, 256, 4)).unwrap();

  assert!(
    fr_tasks > 0,
    "non-vacuity: metadata-bearing single-window multi-rev file must run FileRevComposePlan tasks"
  );
  assert_eq!(comp_intaken.changesets, serial_intaken.changesets);
  assert_eq!(comp_intaken.kept, serial_intaken.kept);
  assert_eq!(comp_intaken.bytes, serial_intaken.bytes);
  assert_eq!(comp_intaken.texts, serial_intaken.texts);
  assert_hg_index_rows_match((&mut comp_fork, &comp_st), (&mut serial_fork, &serial_st));
  serial_fork.release(&mut serial_st).unwrap();
  comp_fork.release(&mut comp_st).unwrap();
}

/// Asserts `prepare_batch_plan` + `run_compose_task` parity against serial `Intake::step` on
/// multi-branch generaldelta manifests (including a genuine 0-byte empty manifest) and proves
/// `SortedRunBuilder` engages on manifest batches.
fn assert_compose_multibranch_manifests_parity() {
  let mf_part = multibranch_generaldelta_manifests_part(180);
  let mut mf_serial_idx = HgIndex::new();
  let mut mf_serial_st = store();
  let (mut mf_serial_fork, mf_serial_intaken, _) =
    intake(&mf_part, &mut mf_serial_idx, &mut mf_serial_st, &mut room()).unwrap();

  let mut mf_comp_idx = HgIndex::new();
  let mut mf_comp_st = store();
  let (mut mf_comp_fork, mf_comp_intaken, mf_tasks, _, mf_sorted_rows) = run_compose_plan_full(
    &mf_part,
    &mut mf_comp_idx,
    &mut mf_comp_st,
    (1 << 20, 512, 4),
  )
  .unwrap();

  assert!(
    mf_tasks > 0,
    "non-vacuity: multi-branch manifests must run ManifestComposePlan compose tasks"
  );
  assert!(
    mf_sorted_rows >= 360,
    "non-vacuity: 180 multi-branch manifests (360 L+N rows) must hit SortedRunBuilder, got {mf_sorted_rows}"
  );
  assert_eq!(mf_comp_intaken.changesets, mf_serial_intaken.changesets);
  assert_eq!(mf_comp_intaken.kept, mf_serial_intaken.kept);
  assert_eq!(mf_comp_intaken.bytes, mf_serial_intaken.bytes);
  assert_eq!(mf_comp_intaken.texts, mf_serial_intaken.texts);
  assert_hg_index_rows_match(
    (&mut mf_comp_fork, &mf_comp_st),
    (&mut mf_serial_fork, &mf_serial_st),
  );
  mf_serial_fork.release(&mut mf_serial_st).unwrap();
  mf_comp_fork.release(&mut mf_comp_st).unwrap();
}

/// W12-A1b (`prepare_batch_plan` + `run_compose_task` regression parity + `SortedRunBuilder` on
/// manifests):
///
/// Do: push (1) a metadata-bearing (`\x01\n`) single-window multi-revision file (`FileRevComposePlan`)
/// and (2) a 180-commit multi-branch generaldelta manifest history with an empty manifest
/// (`ManifestComposePlan`) through `prepare_batch_plan` + `run_compose_task` and through serial
/// `Intake::step`.
///
/// Expect: byte-for-byte `HgIndex` row and `Intaken` parity on both cases, `filerev_compose_tasks > 0`
/// on case 1, and both `manifest_compose_tasks > 0` and `manifest_sorted_rows >= 360`
/// (`SortedRunBuilder` engaged on manifests) on case 2.
#[test]
fn w12_a1b_compose_plan_metadata_files_and_multibranch_manifests_match_serial_oracle() {
  assert_compose_metadata_file_parity();
  assert_compose_multibranch_manifests_parity();
}

/// Builds a multi-window single-file changegroup matching `i18n/ja.po`'s overlapping branch-back
/// topology (`rev 8` used by `rev 9` & `rev 11`; `rev 9` used by `rev 10` & `rev 12`; `rev 10`
/// used by `rev 13`), returning `(payload, rev_nodes_and_texts)`.
fn branch_back_multi_window_file_part() -> (ChangegroupPart, Vec<(Node, Vec<u8>)>) {
  let mut texts: Vec<Vec<u8>> = Vec::with_capacity(18);
  for rev in 0..18_usize {
    let size = if matches!(rev, 9 | 10 | 12 | 13..=17) {
      20 * 1024
    } else {
      18 * 1024
    };
    let mut body = Vec::with_capacity(size);
    let mut line = 0_usize;
    while body.len() < size {
      let tag = if line == rev % 16 { rev } else { 0 };
      body.extend_from_slice(format!("po_entry_{line:04}_rev_{tag:02}_padding_line\n").as_bytes());
      line += 1;
    }
    body.truncate(size);
    texts.push(body);
  }
  let specs: Vec<(&[u8], Option<usize>)> = texts
    .iter()
    .enumerate()
    .map(|(rev, bytes)| {
      let base = match rev {
        0 => None,
        11 => Some(8),
        12 => Some(9),
        13 => Some(10),
        _ => Some(rev - 1),
      };
      (bytes.as_slice(), base)
    })
    .collect();
  let (payload, pushed) = file_push(&specs, ([0; 20], [0; 20], &[]));
  let pairs: Vec<(Node, Vec<u8>)> = pushed.2;
  let part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload,
    ..stock()
  };
  (part, pairs)
}

/// Drives pipelined `FileRevComposePlan` (`prepare_batch_plan` + `prepare_batch_plan_from_cursor`)
/// with tight segment cuts and `let_go_object` on landed segments, returning
/// `(fork, intaken, store_reads, cursor_hits)`.
fn drive_segmented_branch_back_compose(
  part: &ChangegroupPart,
  texts_by_node: &std::collections::BTreeMap<Node, Vec<u8>>,
  index: &mut HgIndex,
  st: &mut ContentStore,
) -> (HgIndex, Intaken, usize, usize) {
  let mut r = room();
  let slice_bound = 24 * 1024;
  let resident_bound = 64 * 1024;
  let mut taking = Intake::begin((part.version, part.payload.as_slice()), index, st, &mut r)
    .unwrap()
    .cutting_with_resident(slice_bound, resident_bound);
  taking.set_cache_bound(resident_bound / 2);
  let caps = (64 * 1024, 256, 4);
  let mut store_reads = 0_usize;
  let mut cursor_hits = 0_usize;
  let mut pipelined: Option<(
    super::NextBatchCursor,
    Vec<super::BatchDone>,
    Option<super::NextBatchCursor>,
  )> = None;
  let run_prepared = |prepared: super::PreparedBatch| match prepared {
    super::PreparedBatch::Ready(batch, cursor) => (batch, cursor),
    super::PreparedBatch::Compose(plan) => plan.finish_inline().expect("compose plan"),
  };
  let mut deferred: Vec<crate::filerev::FileContents> = Vec::new();
  let mut evict_segments = |taking: &mut Intake, st: &mut ContentStore| {
    while let Some(seg) = taking.take_segment() {
      let mut next_deferred = Vec::new();
      for entry in core::mem::take(&mut deferred)
        .into_iter()
        .chain(seg.contents)
      {
        if taking.active_file_base_needed(&entry.path, &entry.node) {
          next_deferred.push(entry);
        } else {
          st.let_go_object(&entry.bytes);
          if let Some(block) = &entry.block {
            st.let_go_object(block);
          }
        }
      }
      deferred = next_deferred;
    }
  };
  loop {
    while taking.step_merge(st).unwrap() {}
    evict_segments(&mut taking, st);
    if let Some((expected, done, next_cursor)) = pipelined.take()
      && taking.matches_cursor(&expected)
    {
      cursor_hits += 1;
      taking.apply_batch(st, &mut r, done).unwrap();
      evict_segments(&mut taking, st);
      if let Some(cursor) = next_cursor
        && let Some(prepared) =
          taking.prepare_batch_plan_from_cursor(&part.payload, st, &r, &cursor, caps)
      {
        let (work, after) = run_prepared(prepared);
        let verified: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
        pipelined = Some((cursor, verified, after));
      }
      continue;
    }
    if let Some(prepared) = taking.prepare_batch_plan(&part.payload, st, &r, caps) {
      let (work, next_cursor) = run_prepared(prepared);
      let verified: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
      if let Some(cursor) = next_cursor
        && let Some(next_prep) =
          taking.prepare_batch_plan_from_cursor(&part.payload, st, &r, &cursor, caps)
      {
        let (next_work, after) = run_prepared(next_prep);
        let next_done: Vec<_> = next_work
          .into_iter()
          .map(super::verify_batch_item)
          .collect();
        pipelined = Some((cursor, next_done, after));
      }
      taking.apply_batch(st, &mut r, verified).unwrap();
      evict_segments(&mut taking, st);
      continue;
    }
    match taking.step(&part.payload, st, &mut r).unwrap() {
      Stepped::More => {}
      Stepped::Store => {
        store_reads += 1;
        let (_, node) = taking.asked_text().expect("asked base node");
        taking.answer_text(texts_by_node.get(&node).cloned());
      }
      Stepped::Done => {
        taking.cut_rest();
        evict_segments(&mut taking, st);
        assert!(
          deferred.is_empty(),
          "all active based_later bases must be released by Stepped::Done"
        );
        break;
      }
      Stepped::Wanted(range) => panic!("unexpected want {range:?}"),
    }
  }
  let (fork, intaken) = finished(taking);
  (fork, intaken, store_reads, cursor_hits)
}

/// W12-A1b Root Cause 1 regression (`i18n/ja.po` rev 98 -> 99 -> 100 -> 101 -> 102 branch-back
/// across batch and segment boundaries):
///
/// Do: push an 18-revision multi-window (`18–20 KiB > 4 KiB` window) single-file changegroup
/// whose `rev 8`, `rev 9`, and `rev 10` are overlapping `based_later` delta bases consumed by
/// `rev 11`, `rev 12`, and `rev 13`, driving pipelined `FileRevComposePlan` with segment cuts and
/// immediate `let_go_object` on landed segments.
///
/// Expect: ZERO `Stepped::Store` base reads (`store_reads == 0`, `intaken.base_store_reads == 0`),
/// non-vacuous pipelined `cursor_hits > 0`, and exact `HgIndex` row parity with serial `Intake::step`.
#[test]
fn w12_a1b_branch_back_based_later_file_bases_survive_batch_and_segment_cuts() {
  let (part, pairs) = branch_back_multi_window_file_part();
  let texts_by_node: std::collections::BTreeMap<Node, Vec<u8>> = pairs.into_iter().collect();

  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_fork, serial_intaken, _) =
    intake(&part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut pipe_idx = HgIndex::new();
  let mut pipe_st = store();
  let (mut pipe_fork, pipe_intaken, store_reads, cursor_hits) =
    drive_segmented_branch_back_compose(&part, &texts_by_node, &mut pipe_idx, &mut pipe_st);

  assert!(
    cursor_hits > 0,
    "non-vacuity: pipelined FileRevComposePlan must hit NextBatchCursor across batches"
  );
  assert_eq!(
    store_reads, 0,
    "overlapping branch-back based_later file bases must never fall back to Stepped::Store"
  );
  assert_eq!(pipe_intaken.base_store_reads, 0);
  assert_eq!(pipe_intaken.kept, serial_intaken.kept);
  assert_eq!(pipe_intaken.bytes, serial_intaken.bytes);
  assert_hg_index_rows_match((&mut pipe_fork, &pipe_st), (&mut serial_fork, &serial_st));
  serial_fork.release(&mut serial_st).unwrap();
  pipe_fork.release(&mut pipe_st).unwrap();
}

/// P1-1 RED->GREEN: Incremental multi-commit manifest push (`[M1, M2, M3]` onto a non-empty
/// `HgIndex` already holding `M0`) must record `KeptText.base == Some(blake3(M0))` on `M1`
/// identically to serial `Intake::step` (never silently dropping `base_identity` to `None`).
#[test]
fn p1_1_incremental_manifest_compose_records_fork_base_identity() {
  let f0 = b"file rev 0\n".to_vec();
  let (base_payload, base_line) = file_push(&[(&f0, None)], ([0; 20], [0; 20], &[]));
  let base_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: base_payload,
    ..stock()
  };

  // Seed both serial and compose indexes with commit 0 (`M0`).
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_seed, _, _) =
    intake(&base_part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut comp_idx = HgIndex::new();
  let mut comp_st = store();
  let (mut comp_seed, _, _) = intake(&base_part, &mut comp_idx, &mut comp_st, &mut room()).unwrap();

  // Read M0's exact text and BLAKE3 identity from the seeded index.
  let m0_text = serial_seed
    .revision_text(&serial_st, Log::Manifest, 0)
    .expect("seeded M0 text");
  let m0_id = *blake3::hash(&m0_text).as_bytes();
  let m0_node = base_line.1;

  // Build an incremental 6-commit changegroup whose M1 is a delta against M0 in `fork`,
  // M2..M6 delta linearly so `ManifestComposePlan` runs with `mf_tasks > 0`.
  let f1 = b"file rev 1\n".to_vec();
  let f2 = b"file rev 2\n".to_vec();
  let f3 = b"file rev 3\n".to_vec();
  let f4 = b"file rev 4\n".to_vec();
  let f5 = b"file rev 5\n".to_vec();
  let f6 = b"file rev 6\n".to_vec();
  let (inc_payload, _) = file_push(
    &[
      (&f1, Some(0)),
      (&f2, Some(1)),
      (&f3, Some(2)),
      (&f4, Some(3)),
      (&f5, Some(4)),
      (&f6, Some(5)),
    ],
    (base_line.0, m0_node, &base_line.2),
  );
  // Re-encode the incremental changegroup so M1 has delta base == M0 (matching stock `hg push`
  // incremental delta against existing manifest head M0).
  let mut decoded = crate::changegroup::Changegroup::decode(
    &inc_payload,
    crate::changegroup::Version::V03,
    &mut room(),
  )
  .unwrap();
  let mut m_prev_text = m0_text.clone();
  let mut m_prev_node = m0_node;
  let mf_range = decoded.manifests.clone();
  let mut rewritten_datas: Vec<Vec<u8>> = Vec::new();
  for idx in mf_range.clone() {
    let rev = &decoded.revisions[idx];
    let mut r = room();
    let base_slice: &[u8] = if rev.base == crate::NULL_NODE {
      &[]
    } else {
      &m_prev_text
    };
    let text = crate::delta::apply(base_slice, rev.data, &mut r).unwrap();
    let mut delta = Vec::new();
    crate::delta::encode_lines(&m_prev_text, &text, &mut delta).unwrap();
    rewritten_datas.push(delta);
    m_prev_text = text;
    m_prev_node = rev.node;
  }
  let mut owned_datas: Vec<Vec<u8>> = decoded.revisions.iter().map(|r| r.data.to_vec()).collect();
  let mut prev_node_cursor = m0_node;
  for (offset, idx) in mf_range.enumerate() {
    let node = decoded.revisions[idx].node;
    owned_datas[idx] = core::mem::take(&mut rewritten_datas[offset]);
    decoded.revisions[idx].base = prev_node_cursor;
    prev_node_cursor = node;
  }
  let _ = m_prev_node;
  let rebuilt_revs: Vec<crate::changegroup::Revision<'_>> = decoded
    .revisions
    .iter()
    .enumerate()
    .map(|(i, rev)| crate::changegroup::Revision {
      data: &owned_datas[i],
      ..*rev
    })
    .collect();
  let rebuilt_cg = crate::changegroup::Changegroup {
    version: decoded.version,
    revisions: rebuilt_revs,
    changelog: decoded.changelog,
    manifests: decoded.manifests,
    trees: decoded.trees,
    files: decoded.files,
  };
  let mut rebuilt_payload = Vec::new();
  rebuilt_cg.encode(&mut rebuilt_payload).unwrap();
  let inc_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: rebuilt_payload,
    ..stock()
  };

  let (mut serial_fork, serial_intaken, _) =
    intake(&inc_part, &mut serial_seed, &mut serial_st, &mut room()).unwrap();
  let (mut comp_fork, comp_intaken, mf_tasks, _, _) =
    run_compose_plan_full(&inc_part, &mut comp_seed, &mut comp_st, (1 << 20, 256, 1)).unwrap();

  assert!(
    mf_tasks > 0,
    "non-vacuity: incremental 3-manifest push must run ManifestComposePlan"
  );
  let m1_kept = comp_intaken
    .texts
    .iter()
    .find(|t| t.path == super::MANIFEST_PATH)
    .expect("M1 kept text");
  assert_eq!(
    m1_kept.base,
    Some(m0_id),
    "M1 KeptText.base must preserve fork base M0's BLAKE3 identity"
  );
  assert_eq!(
    comp_intaken.texts, serial_intaken.texts,
    "incremental manifest compose Texts must match serial oracle byte-for-byte"
  );
  assert_eq!(comp_intaken.rebuilt, serial_intaken.rebuilt);
  assert_hg_index_rows_match((&mut comp_fork, &comp_st), (&mut serial_fork, &serial_st));
  for idx in [serial_fork, serial_seed, serial_idx] {
    idx.release(&mut serial_st).unwrap();
  }
  for idx in [comp_fork, comp_seed, comp_idx] {
    idx.release(&mut comp_st).unwrap();
  }
}

/// Linear file chain artifacts for cross-scope pipelining tests.
struct CrossScopeFileChain {
  texts: Vec<Vec<u8>>,
  nodes: Vec<Node>,
  bases: Vec<Node>,
  datas: Vec<Vec<u8>>,
}

/// Encodes a linear file chain, optionally overriding rev 0's delta base with
/// `(stolen_node, stolen_text)` for hostile cross-file tests.
fn build_cross_scope_file_chain(
  count: usize,
  tag: &str,
  pad: &str,
  empty_first: bool,
  stolen_base: Option<(Node, &[u8])>,
) -> CrossScopeFileChain {
  use crate::{NULL_NODE, delta, node};

  let texts: Vec<Vec<u8>> = (0..count)
    .map(|rev| {
      if rev == 0 && empty_first {
        Vec::new()
      } else {
        format!("file_{tag}_rev_{rev}_padding_{pad}\n").into_bytes()
      }
    })
    .collect();
  let mut nodes = Vec::with_capacity(count);
  let mut bases = Vec::with_capacity(count);
  let mut datas = Vec::with_capacity(count);
  for (rev, text) in texts.iter().enumerate() {
    let p1 = nodes.last().copied().unwrap_or(NULL_NODE);
    let item_node = node::compute(&p1, &NULL_NODE, text).unwrap();
    let mut delta_bytes = Vec::new();
    let base = match (rev, stolen_base) {
      (0, Some((stolen_node, stolen_text))) => {
        delta::encode_lines(stolen_text, text, &mut delta_bytes).unwrap();
        stolen_node
      }
      (0, None) => {
        delta::encode_full_text(text, &mut delta_bytes).unwrap();
        NULL_NODE
      }
      _ => {
        delta::encode_lines(&texts[rev - 1], text, &mut delta_bytes).unwrap();
        nodes[rev - 1]
      }
    };
    nodes.push(item_node);
    bases.push(base);
    datas.push(delta_bytes);
  }
  CrossScopeFileChain {
    texts,
    nodes,
    bases,
    datas,
  }
}

/// Changeset and manifest chains referencing a two-file fixture.
struct TwoFileCsMf {
  cs_nodes: Vec<Node>,
  cs_datas: Vec<Vec<u8>>,
  mf_nodes: Vec<Node>,
  mf_datas: Vec<Vec<u8>>,
}

/// Builds 6 changesets + manifests referencing `a_nodes` and `b_nodes`.
fn build_two_file_cs_and_mf(a_nodes: &[Node], b_nodes: &[Node]) -> TwoFileCsMf {
  use crate::{NULL_NODE, delta, node};

  let hex = |n: &Node| -> Vec<u8> {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(n, &mut out);
    out
  };
  let mut cs_nodes = Vec::new();
  let mut cs_datas = Vec::new();
  let mut mf_nodes = Vec::new();
  let mut mf_datas = Vec::new();
  for (idx, a_node) in a_nodes.iter().enumerate() {
    let b_node = b_nodes[idx.min(b_nodes.len() - 1)];
    let mf_text = [&b"a\0"[..], &hex(a_node), b"\nb\0", &hex(&b_node), b"\n"].concat();
    let mf_p1 = mf_nodes.last().copied().unwrap_or(NULL_NODE);
    let mf_node = node::compute(&mf_p1, &NULL_NODE, &mf_text).unwrap();
    let mut mf_delta = Vec::new();
    delta::encode_full_text(&mf_text, &mut mf_delta).unwrap();
    let cs_text = [
      &hex(&mf_node)[..],
      b"\ntest\n0 0\na\nb\n\ncommit ",
      idx.to_string().as_bytes(),
    ]
    .concat();
    let cs_p1 = cs_nodes.last().copied().unwrap_or(NULL_NODE);
    let cs_node = node::compute(&cs_p1, &NULL_NODE, &cs_text).unwrap();
    let mut cs_delta = Vec::new();
    delta::encode_full_text(&cs_text, &mut cs_delta).unwrap();
    cs_nodes.push(cs_node);
    cs_datas.push(cs_delta);
    mf_nodes.push(mf_node);
    mf_datas.push(mf_delta);
  }
  TwoFileCsMf {
    cs_nodes,
    cs_datas,
    mf_nodes,
    mf_datas,
  }
}

/// Appends one linear revision group to `out`, using `bases` when provided or `NULL_NODE` otherwise.
fn append_linear_revisions<'a>(
  out: &mut Vec<crate::changegroup::Revision<'a>>,
  nodes: &[Node],
  bases: Option<&[Node]>,
  links: &[Node],
  datas: &'a [Vec<u8>],
) {
  use crate::NULL_NODE;
  use crate::changegroup::Revision;

  for idx in 0..nodes.len() {
    out.push(Revision {
      node: nodes[idx],
      p1: if idx == 0 { NULL_NODE } else { nodes[idx - 1] },
      p2: NULL_NODE,
      base: bases.map_or(NULL_NODE, |slice| slice[idx]),
      link: links[idx],
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: &datas[idx],
      sidedata: None,
    });
  }
}

/// Builds a two-file changegroup (`"a"` with 6 revisions and `"b"` with 4 revisions) so `"a"`
/// splits across 2 `FileRevComposePlan` batches under a tight budget while `"b"` is either
/// hostile (`hostile_cross_file_base = true`: `"b"` rev 0 delta-bases on `"a"`'s open `last` node)
/// or benign (`false`: both `"a"` rev 0 and `"b"` rev 0 are identical empty `b""` blobs).
fn two_file_cross_scope_part(hostile_cross_file_base: bool) -> (ChangegroupPart, Node) {
  use crate::changegroup::{Changegroup, Group, Version};

  let a_pad = "A".repeat(1200);
  let b_pad = "B".repeat(1500);
  let file_a = build_cross_scope_file_chain(6, "a", &a_pad, !hostile_cross_file_base, None);
  // Cross-file target: `"a"`'s rev 2 (which is `self.taker.last` after `"a"`'s first 3-rev batch).
  let stolen_a_idx = 2_usize;
  let stolen_a_node = file_a.nodes[stolen_a_idx];
  let stolen_base =
    hostile_cross_file_base.then_some((stolen_a_node, file_a.texts[stolen_a_idx].as_slice()));
  let file_b = build_cross_scope_file_chain(4, "b", &b_pad, !hostile_cross_file_base, stolen_base);
  let meta = build_two_file_cs_and_mf(&file_a.nodes, &file_b.nodes);

  let mut revisions = Vec::new();
  append_linear_revisions(
    &mut revisions,
    &meta.cs_nodes,
    None,
    &meta.cs_nodes,
    &meta.cs_datas,
  );
  append_linear_revisions(
    &mut revisions,
    &meta.mf_nodes,
    None,
    &meta.cs_nodes,
    &meta.mf_datas,
  );
  let a_start = revisions.len();
  append_linear_revisions(
    &mut revisions,
    &file_a.nodes,
    Some(&file_a.bases),
    &meta.cs_nodes,
    &file_a.datas,
  );
  let b_start = revisions.len();
  append_linear_revisions(
    &mut revisions,
    &file_b.nodes,
    Some(&file_b.bases),
    &meta.cs_nodes,
    &file_b.datas,
  );

  let cg = Changegroup {
    version: Version::V03,
    revisions,
    changelog: 0..6,
    manifests: 6..12,
    trees: Vec::new(),
    files: vec![
      Group {
        name: b"a",
        revisions: a_start..b_start,
      },
      Group {
        name: b"b",
        revisions: b_start..b_start + file_b.nodes.len(),
      },
    ],
  };
  let mut payload = Vec::new();
  cg.encode(&mut payload).unwrap();
  (
    ChangegroupPart {
      version: Version::V03,
      payload,
      ..stock()
    },
    stolen_a_node,
  )
}

/// Unpacks a `PreparedBatch` inline for single-threaded pipelining tests.
fn unpack_prepared_batch(
  prepared: super::PreparedBatch,
) -> (Vec<super::BatchWork>, Option<super::NextBatchCursor>) {
  match prepared {
    super::PreparedBatch::Ready(work, cursor) => (work, cursor),
    super::PreparedBatch::Compose(plan) => plan.finish_inline().unwrap(),
  }
}

/// Advances `taking` into file `"a"`, applies its first 3-rev `FileRevComposePlan` batch (leaving
/// `self.taker.path == Some(b"a")` and `self.taker.last == Some(a_nodes[2])`), and prepares `"a"`'s
/// final batch returning `(work_a2, cursor_to_b)`.
fn open_file_a_and_prepare_cursor_to_b(
  part: &ChangegroupPart,
  taking: &mut Intake,
  st: &mut ContentStore,
  admission: &mut Admission,
) -> (Vec<super::BatchWork>, super::NextBatchCursor) {
  while !taking.in_files_stage() {
    let _ = taking.step(&part.payload, st, admission).unwrap();
  }
  let prepared_a1 = taking
    .prepare_batch_plan(&part.payload, st, admission, (16 * 1024, 3, 4))
    .expect("batch 1 of file a");
  assert!(
    matches!(prepared_a1, super::PreparedBatch::Compose(_)),
    "non-vacuity: file a batch 1 must use FileRevComposePlan"
  );
  let (work_a1, _) = unpack_prepared_batch(prepared_a1);
  let done_a1: Vec<_> = work_a1.into_iter().map(super::verify_batch_item).collect();
  taking.apply_batch(st, admission, done_a1).unwrap();
  let prepared_a2 = taking
    .prepare_batch_plan(&part.payload, st, admission, (16 * 1024, 3, 4))
    .expect("batch 2 of file a");
  let (work_a2, cursor_to_b) = unpack_prepared_batch(prepared_a2);
  (work_a2, cursor_to_b.expect("cursor from file a to file b"))
}

/// Part (a) of P1-2: hostile `"b"` rev 0 delta-basing on still-open `"a"`'s `last` node MUST NOT
/// produce a batch plan and serial intake MUST refuse `UnknownDeltaBase`.
fn assert_p1_2_hostile_cross_file_base_rejected() {
  let (hostile_part, _stolen_a) = two_file_cross_scope_part(true);
  let mut h_idx = HgIndex::new();
  let mut h_st = store();
  let mut h_room = room();
  let mut taking = Intake::begin(
    (hostile_part.version, hostile_part.payload.as_slice()),
    &mut h_idx,
    &mut h_st,
    &mut h_room,
  )
  .unwrap();
  let (_work_a2, cursor_to_b) =
    open_file_a_and_prepare_cursor_to_b(&hostile_part, &mut taking, &mut h_st, &mut h_room);
  let hostile_b_plan = taking.prepare_batch_plan_from_cursor(
    &hostile_part.payload,
    &h_st,
    &h_room,
    &cursor_to_b,
    (16 * 1024, 4, 4),
  );
  assert!(
    hostile_b_plan.is_none(),
    "hostile file b referencing still-open file a's last node must NOT produce a batch plan"
  );
  taking.abandon(&mut h_st).unwrap();
  let serial_err = intake(&hostile_part, &mut h_idx, &mut h_st, &mut room()).unwrap_err();
  assert!(
    matches!(
      serial_err,
      Refused::Unverified(Unverified::UnknownDeltaBase { .. })
    ),
    "expected UnknownDeltaBase, got {serial_err:?}"
  );
  h_idx.release(&mut h_st).unwrap();
}

/// Part (b) of P1-2: benign `"b"` rev 0 sharing empty-file node (`b""`) already in `"a"`'s
/// `brought` MUST prepare via `FileRevComposePlan` and commit byte-identical to serial intake.
fn assert_p1_2_benign_shared_empty_node_matches_serial() {
  let (benign_part, _) = two_file_cross_scope_part(false);
  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_fork, serial_intaken, _) =
    intake(&benign_part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();

  let mut pipe_idx = HgIndex::new();
  let mut pipe_st = store();
  let mut p_room = room();
  let mut p_taking = Intake::begin(
    (benign_part.version, benign_part.payload.as_slice()),
    &mut pipe_idx,
    &mut pipe_st,
    &mut p_room,
  )
  .unwrap();
  let (work_a2, cursor_b) =
    open_file_a_and_prepare_cursor_to_b(&benign_part, &mut p_taking, &mut pipe_st, &mut p_room);
  let prep_b = p_taking
    .prepare_batch_plan_from_cursor(
      &benign_part.payload,
      &pipe_st,
      &p_room,
      &cursor_b,
      (16 * 1024, 4, 4),
    )
    .expect("benign file b with empty rev 0 matching file a's brought must still prepare via FileRevComposePlan");
  assert!(
    matches!(prep_b, super::PreparedBatch::Compose(_)),
    "non-vacuity: file b must take scan_filerev_plan (Compose) path"
  );
  let (work_b, _) = unpack_prepared_batch(prep_b);
  let done_a2: Vec<_> = work_a2.into_iter().map(super::verify_batch_item).collect();
  let done_b: Vec<_> = work_b.into_iter().map(super::verify_batch_item).collect();
  p_taking
    .apply_batch(&mut pipe_st, &mut p_room, done_a2)
    .unwrap();
  assert!(p_taking.matches_cursor(&cursor_b));
  p_taking
    .apply_batch(&mut pipe_st, &mut p_room, done_b)
    .unwrap();
  loop {
    match p_taking
      .step(&benign_part.payload, &mut pipe_st, &mut p_room)
      .unwrap()
    {
      Stepped::More => {}
      Stepped::Done => break,
      other => panic!("unexpected {other:?}"),
    }
  }
  let (mut pipe_fork, pipe_intaken) = finished(p_taking);
  assert_eq!(pipe_intaken.kept, serial_intaken.kept);
  assert_eq!(pipe_intaken.texts, serial_intaken.texts);
  assert_hg_index_rows_match((&mut pipe_fork, &pipe_st), (&mut serial_fork, &serial_st));
  for idx in [serial_fork, serial_idx] {
    idx.release(&mut serial_st).unwrap();
  }
  for idx in [pipe_fork, pipe_idx] {
    idx.release(&mut pipe_st).unwrap();
  }
}

/// P1-2 RED->GREEN: Pipelined `prepare_batch_plan_from_cursor` transitioning from still-open file
/// `"a"` (`self.taker.path == Some(b"a")`) to file `"b"` MUST NOT leak `"a"`'s `last`,
/// `last_identity`, `cache`, or `brought`:
/// (a) hostile `"b"` rev 0 delta-basing on `"a"`'s open `last` node MUST fail with
///     `UnknownDeltaBase` (and `prepare_batch_plan_from_cursor` MUST NOT accept it);
/// (b) benign `"b"` rev 0 having the same empty-file node (`b""`) already in `"a"`'s `brought`
///     MUST be batched cleanly and match the serial oracle.
#[test]
fn p1_2_pipelined_filerev_scan_never_leaks_previous_open_file_state() {
  assert_p1_2_hostile_cross_file_base_rejected();
  assert_p1_2_benign_shared_empty_node_matches_serial();
}

/// P1-3a RED->GREEN: A `RowPastWindow` refusal inside `apply_batch` (e.g. a changeset whose
/// branch name exceeds `store.window()`) MUST fail atomically BEFORE mutating `Taker`, `HgIndex`,
/// `Admission`, or `Cutting`, returning `RowPastWindow` cleanly with zero leaked `ContentStore`
/// holds on `abandon`.
#[test]
fn p1_3_apply_batch_row_past_window_is_atomic_on_taker_admission_and_cutting() {
  use crate::changegroup::{Changegroup, Revision, Version};
  use crate::{NULL_NODE, delta, node};

  let mut cs_texts = Vec::new();
  let mut cs_nodes = Vec::new();
  let mut cs_datas = Vec::new();
  for i in 0..2_usize {
    let branch = if i == 1 {
      "B".repeat(WINDOW)
    } else {
      "default".to_owned()
    };
    let cs_text = format!(
      "{}\ntest\n0 0 branch:{branch}\n\ncommit {i}",
      "0".repeat(40)
    )
    .into_bytes();
    let p1 = cs_nodes.last().copied().unwrap_or(NULL_NODE);
    let n = node::compute(&p1, &NULL_NODE, &cs_text).unwrap();
    let mut d = Vec::new();
    delta::encode_full_text(&cs_text, &mut d).unwrap();
    cs_texts.push(cs_text);
    cs_nodes.push(n);
    cs_datas.push(d);
  }
  let _ = cs_texts;
  let revisions: Vec<Revision<'_>> = (0..2_usize)
    .map(|i| Revision {
      node: cs_nodes[i],
      p1: if i == 0 { NULL_NODE } else { cs_nodes[i - 1] },
      p2: NULL_NODE,
      base: NULL_NODE,
      link: cs_nodes[i],
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: &cs_datas[i],
      sidedata: None,
    })
    .collect();
  let cg = Changegroup {
    version: Version::V03,
    revisions,
    changelog: 0..2,
    manifests: 0..0,
    trees: Vec::new(),
    files: Vec::new(),
  };
  let mut payload = Vec::new();
  cg.encode(&mut payload).unwrap();

  let mut idx = HgIndex::new();
  let mut st = store();
  let mut admission = Admission::new(1 << 20);
  let mut taking = Intake::begin(
    (Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut admission,
  )
  .unwrap()
  .cutting(1);
  let work = taking
    .prepare_batch(&payload, &st, &admission, (1 << 20, 8, 2))
    .expect("changelog batch of 2");
  let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
  let left_before = admission.left();
  let err = taking
    .apply_batch(&mut st, &mut admission, done)
    .expect_err("oversized branch name must refuse RowPastWindow");
  assert!(
    matches!(
      err,
      Refused::Unindexed(Unindexed::Index(crate::index::Refused::Index(
        slates_vcs::IndexRefused::RowPastWindow
      )))
    ),
    "expected RowPastWindow, got {err:?}"
  );
  assert_eq!(
    admission.left(),
    left_before,
    "failed apply_batch must not mutate Admission"
  );
  assert_eq!(
    taking.kept_total(),
    0,
    "failed apply_batch must not mutate Cutting"
  );
  assert!(
    !taking.has_segment(),
    "failed apply_batch must not cut a segment"
  );
  taking.abandon(&mut st).unwrap();
  idx.release(&mut st).unwrap();
  assert_eq!(
    st.used(),
    0,
    "abandon after RowPastWindow must leak 0 bytes"
  );
}

/// Test-only changegroup revision tuple `(node, p1, base, link, delta)`.
type CgRevTuple = (Node, Node, Node, Node, Vec<u8>);

/// Test-only changegroup file group `(path, revisions)`.
type CgFileGroup<'a> = (&'a [u8], Vec<CgRevTuple>);

/// Builds a valid V03 changegroup payload for a 5-file repository where `a..=d` stay constant
/// across revisions and `e` evolves across `edits` (`M0` whole, `M1..` real compact deltas).
fn encode_five_file_cg(
  commits: &[(Node, Node, Vec<u8>)],
  manifests: &[CgRevTuple],
  file_groups: &[CgFileGroup<'_>],
) -> Vec<u8> {
  use crate::NULL_NODE;
  use crate::changegroup::{Changegroup, Revision, Version};

  let cs_deltas: Vec<Vec<u8>> = commits
    .iter()
    .map(|(_, _, text)| {
      let mut d = Vec::new();
      crate::delta::encode_full_text(text, &mut d).unwrap();
      d
    })
    .collect();
  let mut revisions = Vec::new();
  for ((node, p1, _), delta) in commits.iter().zip(&cs_deltas) {
    revisions.push(Revision {
      node: *node,
      p1: *p1,
      p2: NULL_NODE,
      base: NULL_NODE,
      link: *node,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: delta,
      sidedata: None,
    });
  }
  let changelog = 0..revisions.len();
  let mf_start = revisions.len();
  for (node, p1, base, link, delta) in manifests {
    revisions.push(Revision {
      node: *node,
      p1: *p1,
      p2: NULL_NODE,
      base: *base,
      link: *link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: delta,
      sidedata: None,
    });
  }
  let mf_range = mf_start..revisions.len();
  let mut files = Vec::new();
  for (path, revs) in file_groups {
    let start = revisions.len();
    for (node, p1, base, link, delta) in revs {
      revisions.push(Revision {
        node: *node,
        p1: *p1,
        p2: NULL_NODE,
        base: *base,
        link: *link,
        flags: 0,
        info: None,
        protocol_flags: 0,
        data: delta,
        sidedata: None,
      });
    }
    files.push(crate::changegroup::Group {
      name: path,
      revisions: start..revisions.len(),
    });
  }
  let cg = Changegroup {
    version: Version::V03,
    revisions,
    changelog,
    manifests: mf_range,
    trees: Vec::new(),
    files,
  };
  let mut out = Vec::new();
  cg.encode(&mut out).unwrap();
  out
}

/// Builds the 2-manifest seed changegroup (`M0` whole, `M1` delta against `M0`) and the 5-revision
/// incremental changegroup (`M2..M5` linear deltas from `M1`, `M6` branching back to `M0`),
/// returning `(seed_part, inc_part, blake3(M0), blake3(M1))`.
fn build_two_manifest_seed_and_inc_parts() -> (ChangegroupPart, ChangegroupPart, [u8; 32], [u8; 32])
{
  use crate::{NULL_NODE, delta, node};
  let hex = |n: &Node| {
    let mut out = Vec::new();
    crate::pushkey::encode_hex(n, &mut out);
    out
  };
  let static_files: [(&[u8], &[u8]); 4] = [
    (b"a_pad_file.txt", b"static content a\n"),
    (b"b_pad_file.txt", b"static content b\n"),
    (b"c_pad_file.txt", b"static content c\n"),
    (b"d_pad_file.txt", b"static content d\n"),
  ];
  let mut static_prefix = Vec::new();
  let mut static_nodes = Vec::new();
  for (path, text) in static_files {
    let fn_node = node::compute(&NULL_NODE, &NULL_NODE, text).unwrap();
    static_nodes.push((path, fn_node, text));
    static_prefix.extend_from_slice(path);
    static_prefix.push(0);
    static_prefix.extend_from_slice(&hex(&fn_node));
    static_prefix.push(b'\n');
  }

  // Build 7 commits (0..2 seeded: M0 whole, M1 delta; 2..7 incremental: M2..M5 linear, M6 branch-back to M0).
  let mut cs_list = Vec::new();
  let mut mf_nodes = Vec::new();
  let mut mf_texts = Vec::new();
  let mut e_revs = Vec::new();
  let (mut prev_cs, mut prev_mf, mut prev_e) = (NULL_NODE, NULL_NODE, NULL_NODE);
  for rev in 0..7u32 {
    let e_text = format!("evolving content rev {rev}\n").into_bytes();
    let e_node = node::compute(&prev_e, &NULL_NODE, &e_text).unwrap();
    let mut mf_text = static_prefix.clone();
    mf_text.extend_from_slice(b"e.txt\0");
    mf_text.extend_from_slice(&hex(&e_node));
    mf_text.push(b'\n');
    let mf_node = node::compute(&prev_mf, &NULL_NODE, &mf_text).unwrap();
    let files_list: &[u8] = if rev == 0 {
      b"a_pad_file.txt\nb_pad_file.txt\nc_pad_file.txt\nd_pad_file.txt\ne.txt"
    } else {
      b"e.txt"
    };
    let cs_text = [
      &hex(&mf_node)[..],
      b"\ntest\n0 0\n",
      files_list,
      b"\n\nc",
      rev.to_string().as_bytes(),
    ]
    .concat();
    let cs_node = node::compute(&prev_cs, &NULL_NODE, &cs_text).unwrap();
    cs_list.push((cs_node, prev_cs, cs_text));
    mf_nodes.push((mf_node, prev_mf, cs_node));
    mf_texts.push(mf_text);
    let mut e_delta = Vec::new();
    delta::encode_full_text(&e_text, &mut e_delta).unwrap();
    e_revs.push((e_node, prev_e, NULL_NODE, cs_node, e_delta));
    (prev_cs, prev_mf, prev_e) = (cs_node, mf_node, e_node);
  }

  let mut m0_delta = Vec::new();
  delta::encode_full_text(&mf_texts[0], &mut m0_delta).unwrap();
  let mut m1_delta = Vec::new();
  delta::encode_lines(&mf_texts[0], &mf_texts[1], &mut m1_delta).unwrap();
  let seed_mfs = vec![
    (
      mf_nodes[0].0,
      mf_nodes[0].1,
      NULL_NODE,
      mf_nodes[0].2,
      m0_delta,
    ),
    (
      mf_nodes[1].0,
      mf_nodes[1].1,
      mf_nodes[0].0,
      mf_nodes[1].2,
      m1_delta,
    ),
  ];
  let mut seed_files: Vec<CgFileGroup<'_>> = static_nodes
    .iter()
    .map(|(path, fn_node, text)| {
      let mut d = Vec::new();
      delta::encode_full_text(text, &mut d).unwrap();
      (
        *path,
        vec![(*fn_node, NULL_NODE, NULL_NODE, cs_list[0].0, d)],
      )
    })
    .collect();
  seed_files.push((b"e.txt", e_revs[0..2].to_vec()));
  let seed_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: encode_five_file_cg(&cs_list[0..2], &seed_mfs, &seed_files),
    ..stock()
  };

  let mut inc_mfs = Vec::new();
  for rev in 2..7usize {
    let base_idx = if rev == 6 { 0 } else { rev - 1 };
    let mut d = Vec::new();
    delta::encode_lines(&mf_texts[base_idx], &mf_texts[rev], &mut d).unwrap();
    inc_mfs.push((
      mf_nodes[rev].0,
      mf_nodes[rev].1,
      mf_nodes[base_idx].0,
      mf_nodes[rev].2,
      d,
    ));
  }
  let inc_files = vec![(&b"e.txt"[..], e_revs[2..7].to_vec())];
  let inc_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: encode_five_file_cg(&cs_list[2..7], &inc_mfs, &inc_files),
    ..stock()
  };

  let m0_id = *blake3::hash(&mf_texts[0]).as_bytes();
  let m1_id = *blake3::hash(&mf_texts[1]).as_bytes();
  (seed_part, inc_part, m0_id, m1_id)
}

/// R2 Hg-P3-2 RED->GREEN: Seeding 2 manifests (`M0` whole, `M1` delta with `base != NONE`) and
/// pushing an incremental manifest chain (first delta on `M1`, final manifest branching back to
/// `M0`) must record `KeptText.base == Some(blake3(M1))` on `M2`, `Some(blake3(M0))` on the
/// branch-back manifest, AND exact `Intaken::rebuilt` parity with serial `Intake::step` (`0`).
#[test]
fn r2_two_manifest_seeded_incremental_compose_matches_serial_rebuilt() {
  let (seed_part, inc_part, m0_id, m1_id) = build_two_manifest_seed_and_inc_parts();

  let mut serial_idx = HgIndex::new();
  let mut serial_st = store();
  let (mut serial_seed, _, _) =
    intake(&seed_part, &mut serial_idx, &mut serial_st, &mut room()).unwrap();
  let mut comp_idx = HgIndex::new();
  let mut comp_st = store();
  let (mut comp_seed, _, _) = intake(&seed_part, &mut comp_idx, &mut comp_st, &mut room()).unwrap();

  let m0_row = serial_seed.revision(&serial_st, Log::Manifest, 0).unwrap();
  let m1_row = serial_seed.revision(&serial_st, Log::Manifest, 1).unwrap();
  assert_eq!(m0_row.base, crate::index::NONE, "M0 must be seeded whole");
  assert_ne!(m1_row.base, crate::index::NONE, "M1 must be seeded delta");

  let (mut serial_fork, serial_intaken, _) =
    intake(&inc_part, &mut serial_seed, &mut serial_st, &mut room()).unwrap();
  let (mut comp_fork, comp_intaken, mf_tasks, _, _) =
    run_compose_plan_full(&inc_part, &mut comp_seed, &mut comp_st, (1 << 20, 256, 1)).unwrap();

  assert!(
    mf_tasks > 0,
    "non-vacuity: incremental push must run ManifestComposePlan"
  );
  let mf_texts_kept: Vec<&KeptText> = comp_intaken
    .texts
    .iter()
    .filter(|t| t.path == super::MANIFEST_PATH)
    .collect();
  assert_eq!(mf_texts_kept.first().unwrap().base, Some(m1_id));
  assert_eq!(mf_texts_kept.last().unwrap().base, Some(m0_id));
  assert_eq!(comp_intaken.texts, serial_intaken.texts);
  assert_eq!(
    comp_intaken.rebuilt, serial_intaken.rebuilt,
    "2-manifest seeded compose rebuilt ({}) must match serial ({})",
    comp_intaken.rebuilt, serial_intaken.rebuilt
  );
  assert_hg_index_rows_match((&mut comp_fork, &comp_st), (&mut serial_fork, &serial_st));
  for idx in [serial_fork, serial_seed, serial_idx] {
    idx.release(&mut serial_st).unwrap();
  }
  for idx in [comp_fork, comp_seed, comp_idx] {
    idx.release(&mut comp_st).unwrap();
  }
}

/// R2 Hg-P3-1 RED->GREEN: Completing a file group (`is_last_in_group == true`) inside
/// `stage_file_rev` must clear `state.batch_identities` so `commit_bulk_state` never resurrects
/// closed-file identities into `taker.last_batch_identities`.
#[test]
fn r2_stage_file_rev_last_in_group_does_not_resurrect_last_batch_identities() {
  let f0 = b"file a rev 0\n".to_vec();
  let f1 = b"file a rev 1\n".to_vec();
  let f2 = b"file a rev 2\n".to_vec();
  let (payload, _) = file_push(
    &[(&f0, None), (&f1, Some(0)), (&f2, Some(1))],
    ([0; 20], [0; 20], &[]),
  );
  let mut idx = HgIndex::new();
  let mut st = store();
  let mut admission = Admission::new(1 << 20);
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, payload.as_slice()),
    &mut idx,
    &mut st,
    &mut admission,
  )
  .unwrap();

  // Advance through changelog and manifests serially until Stage::Files { file: 0, at: 0 }.
  while !matches!(taking.taker.stage, super::Stage::Files { file: 0, at: 0 }) {
    let stepped = taking.step(&payload, &mut st, &mut admission).unwrap();
    assert_eq!(stepped, Stepped::More);
  }
  // Prepare a single-file FileRevChain batch covering all 3 revisions (ending with
  // is_last_in_group == true) so `stage_file_rev` runs directly.
  let plan = taking
    .scan_filerev_plan(
      &payload,
      &st,
      &admission,
      (0, 0, None, None),
      (1 << 20, 1 << 20, 64, 2),
    )
    .expect("filerev compose plan");
  let (work, _) = super::ChainComposePlan::FileRev(Box::new(plan))
    .finish_inline()
    .expect("filerev finish_inline");
  let done: Vec<_> = work.into_iter().map(super::verify_batch_item).collect();
  taking.apply_batch(&mut st, &mut admission, done).unwrap();
  assert!(
    taking.taker.last_batch_identities.is_empty(),
    "closing a file group must not resurrect closed-file last_batch_identities"
  );
  taking.abandon(&mut st).unwrap();
  idx.release(&mut st).unwrap();
}

/// R2 Hg-P5-1 RED->GREEN: Rejecting a candidate file revision whose newly-inserted external base
/// is 0 bytes (`added_ext == 0`) must still roll back `external_bases` using explicit
/// `inserted_ext: bool`.
#[test]
fn r2_zero_byte_external_base_rolls_back_on_rejected_candidate() {
  let empty = Vec::new();
  let seed1 = b"seeded non-empty rev 1\n".to_vec();
  let (seed_payload, seed_line) = file_push(
    &[(&empty, None), (&seed1, Some(0))],
    ([0; 20], [0; 20], &[]),
  );
  let seed_part = ChangegroupPart {
    version: crate::changegroup::Version::V03,
    payload: seed_payload,
    ..stock()
  };
  let mut seed_idx = HgIndex::new();
  let mut st = store();
  let (mut seeded, _, _) = intake(&seed_part, &mut seed_idx, &mut st, &mut room()).unwrap();
  let empty_node = seed_line.2[0].0;

  let rev1 = b"rev1 on seed1\n".to_vec();
  let rev2 = b"rev2 linear ok\n".to_vec();
  let rev3_big = vec![b'Y'; 4096];
  let (inc_payload, _) = file_push(
    &[(&rev1, Some(1)), (&rev2, Some(2)), (&rev3_big, Some(0))],
    (seed_line.0, seed_line.1, &seed_line.2),
  );
  let mut admission = Admission::new(1 << 20);
  let mut taking = Intake::begin(
    (crate::changegroup::Version::V03, inc_payload.as_slice()),
    &mut seeded,
    &mut st,
    &mut admission,
  )
  .unwrap();
  while !matches!(taking.taker.stage, super::Stage::Files { file: 0, at: 0 }) {
    let stepped = taking.step(&inc_payload, &mut st, &mut admission).unwrap();
    assert_eq!(stepped, Stepped::More);
  }
  let plan = taking
    .scan_filerev_plan(
      &inc_payload,
      &st,
      &admission,
      (0, 0, None, None),
      (1 << 20, 256, 256, 2),
    )
    .expect("2-rev compose plan before rejected rev3");
  assert!(
    !plan.has_external_base(&empty_node),
    "rejected candidate rev3 must roll back newly inserted 0-byte external base"
  );
  taking.abandon(&mut st).unwrap();
  seeded.release(&mut st).unwrap();
  seed_idx.release(&mut st).unwrap();
}
