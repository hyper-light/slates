//! A stage standing on its green between its owner's turns (A-752 part 3c Unit B, B3; main's rulings of 2026-11-28
//! 05:15, W3, 10:14 and 12:53): given up by every other writer through the one abandon function, counted by writer,
//! leaving the green as if it had never stood; left standing by a reader (an identity fold, another verdict's files
//! made); and publishing its counts over what readers counted between its turns.

// proptest's strategy types carry `Arc` (D-8's harness exception).
#![allow(clippy::disallowed_types)]

use proptest::prelude::*;

use super::fold_tests::{PATHS, change};
use super::head_bound_tests::read_to_head;
use super::replaced_node_tests::Work;
use super::{GivenUp, Green, Increment, Judgment, StageTicket, StageWriter, StagingStep};

/// A generated work: each path's change in any dimension ([`change`]), marked.
type Changes = (Vec<(usize, u8)>, u8);

/// A recorded version: its increment and what its commit applied, as a chain entry carries them.
type Recorded = (Increment, Vec<crate::chain_entry::Applied>);

/// Shape: the number the other writer's work and the probes are numbered from, past any generated work's.
const OTHERS: u64 = 1 << 40;

/// Shape: the path a reader's probe makes, which no generated work names.
const PROBE: &str = "probe";

/// `changes` as an increment based at `green`'s head, numbered `id`.
fn work_of(green: &Green, (changes, mark): &Changes, id: u64) -> Increment {
  let mut work = Work::default();
  for (index, how) in changes {
    work = change(work, PATHS[*index], *how, *mark);
  }
  work.at(green.head(), id)
}

/// A green given every path made, then `works` whole: its head at least 1, and the identity's dirt unfolded.
fn given(works: &[Changes]) -> Green {
  let mut green = Green::new();
  let made = PATHS
    .iter()
    .fold(Work::default(), |work, path| work.create(path, b"made"));
  let _ = green.submit_resolved(&made.at(0, OTHERS));
  for (id, changes) in (0u64..).zip(works) {
    let inc = work_of(&green, changes, id);
    let _ = green.submit_resolved(&inc);
  }
  green
}

/// The other writer's work at `green`'s head: path `a` made again with bytes no generated work writes.
fn other_work(green: &Green) -> Increment {
  Work::default()
    .create(PATHS[0], b"the other writer")
    .at(green.head(), OTHERS + 1)
}

/// The other writer's work recorded on a green given `works`, as a replay's chain entry carries it; none where it was
/// not accepted.
fn recorded_over(works: &[Changes]) -> Option<Recorded> {
  let mut source = given(works);
  let inc = other_work(&source);
  let (_, applied) = source.submit_resolved(&inc);
  applied.map(|applied| (inc, applied))
}

/// What the writer `by` does to `green`: a commit of the other work, an apply of it recorded, or a fold to the head.
fn written(green: &mut Green, by: StageWriter, recorded: &Recorded) {
  match by {
    StageWriter::Commit => {
      let inc = other_work(green);
      let _ = green.submit_resolved(&inc);
    }
    StageWriter::Apply => {
      let _ = green.apply_recorded(&mut recorded.0.clone(), &recorded.1);
    }
    _ => {
      let floor = green.head();
      let _ = green.fold_history_before(floor);
    }
  }
}

/// [`GivenUp`] with one stage given up by `by`.
fn one_by(by: StageWriter) -> GivenUp {
  let mut given_up = GivenUp::default();
  match by {
    StageWriter::Commit => given_up.commit = 1,
    StageWriter::Apply => given_up.apply = 1,
    StageWriter::Defer => given_up.defer = 1,
    StageWriter::Fold => given_up.fold = 1,
    StageWriter::Retire => given_up.retire = 1,
  }
  given_up
}

/// Steps the stage under `ticket` on `green` `turns` times, or until it is staged: refused where it was given up or
/// waits for a text no block holds by name alone here.
fn stood_for(green: &mut Green, ticket: StageTicket, turns: u64) -> Result<(), String> {
  for turn in 0..turns {
    match green.standing_step(ticket, &mut || true) {
      Some(StagingStep::Staged) => return Ok(()),
      Some(StagingStep::More) => {}
      Some(StagingStep::Lend(unlent)) => return Err(format!("no named text here, yet {unlent:?}")),
      None => return Err(format!("given up by no writer at turn {turn}")),
    }
  }
  Ok(())
}

/// Stands the stage of `works`' last work on a green given the others, steps it `turns` times, then lets the writer
/// `by` write; its serial twin, given the same others, sees the writer alone. Refused where the stage stood on, was not
/// counted given up by `by` alone, holds bytes after, or left any reader's read or the retention charge otherwise than
/// the twin's.
fn given_up_by(works: &[Changes], turns: u64, by: StageWriter) -> Result<(), String> {
  let Some((last, before)) = works.split_last() else {
    return Ok(());
  };
  let Some(recorded) = recorded_over(before) else {
    return Ok(());
  };
  let (mut staged, mut serial) = (given(before), given(before));
  let Judgment::Accepted(held) = staged.judge(&work_of(&staged, last, OTHERS + 2)) else {
    return Ok(());
  };
  let ticket = staged.begin_standing(held);
  stood_for(&mut staged, ticket, turns)?;
  written(&mut staged, by, &recorded);
  written(&mut serial, by, &recorded);
  if staged.take_standing(ticket).is_some() {
    return Err(format!("the stage stood on past a {by:?}"));
  }
  if staged.stages_given_up() != one_by(by) || staged.standing_bytes() != 0 {
    return Err(format!(
      "given up {:?}, {} bytes standing, after a {by:?}",
      staged.stages_given_up(),
      staged.standing_bytes()
    ));
  }
  let (charged, twin_charged) = (staged.retention_charge(), serial.retention_charge());
  let (read, twin) = (read_to_head(&mut staged), read_to_head(&mut serial));
  if read != twin || charged != twin_charged {
    return Err(format!(
      "a {by:?} after a stage given up read otherwise than its twin (charge {charged} against {twin_charged})"
    ));
  }
  Ok(())
}

/// Stands the stage of `works`' last work on a green given the others and folds its identity (a reader's fold) before
/// every turn and after the last, then publishes it; its serial twin takes the work whole. Refused where the green had
/// no dirt to fold, a fold gave the stage up, or the identity or any read differs from the twin's.
fn folded_between_turns(works: &[Changes]) -> Result<(), String> {
  let Some((last, before)) = works.split_last() else {
    return Ok(());
  };
  let (mut staged, mut serial) = (given(before), given(before));
  let inc = work_of(&staged, last, OTHERS + 2);
  let Judgment::Accepted(held) = staged.judge(&inc) else {
    return Ok(());
  };
  let _ = serial.submit_resolved(&inc);
  if staged.identity_dirty.is_empty() {
    return Err("no published dirt for a reader to fold".to_owned());
  }
  let ticket = staged.begin_standing(held);
  loop {
    let _ = staged.head_identity();
    match staged.standing_step(ticket, &mut || true) {
      Some(StagingStep::Staged) => break,
      Some(StagingStep::More) => {}
      other => return Err(format!("a reader's fold met {other:?}")),
    }
  }
  let _ = staged.head_identity();
  let staging = staged
    .take_standing(ticket)
    .ok_or("a reader's fold gave the stage up")?;
  staged.publish(staging).ok_or("the stage did not publish")?;
  if staged.stages_given_up() != GivenUp::default() {
    return Err(format!("given up {:?}", staged.stages_given_up()));
  }
  let (identity, twin_identity) = (staged.head_identity(), serial.head_identity());
  let (read, twin) = (read_to_head(&mut staged), read_to_head(&mut serial));
  if identity != twin_identity || read != twin {
    return Err("a stage folded around by a reader published otherwise than its twin".to_owned());
  }
  Ok(())
}

/// Every counter a reader or a commit moves, as the green reports them, but the units a commit's node moves were taken
/// in (`node_moves_units`), which a stage stepped a unit a turn counts by its steps and a whole commit as one.
fn counted(green: &Green) -> String {
  format!(
    "mapped {} taken {} named {:?} reanchored {:?} {} paths {} freed {} tree {} moves {} copies {} {}",
    green.mapped_files_made(),
    green.identities_taken_at_change(),
    green.history_blocks_named(),
    green.history_reanchored(),
    green.history_reanchored_values(),
    green.commit_paths_made(),
    green.named_buffers_freed(),
    green.commit_tree_paths(),
    green.node_moves_walked(),
    green.copies_grafted(),
    green.copies_refused(),
  )
}

/// A reader between turns: a probe made over the green's head by a rebase (`Green::rebase`, through `&self`), whose
/// files it makes, so the green counts them made (`mapped_files_made`).
fn probe_made(green: &Green, id: u64) {
  let probe = Work::default()
    .create(PROBE, b"a reader's probe")
    .at(green.head(), id);
  let _ = green.rebase(&probe);
}

/// Stands the stage of `last` on a green given `before`, a reader rebasing a probe before every turn, then
/// publishes it; its serial twin makes the same probes and takes the work whole. Refused where any counter differs.
fn counted_over_readers(before: &[Changes], last: &Changes) -> Result<(), String> {
  let (mut staged, mut serial) = (given(before), given(before));
  let inc = work_of(&staged, last, OTHERS + 2);
  let Judgment::Accepted(held) = staged.judge(&inc) else {
    return Ok(());
  };
  let ticket = staged.begin_standing(held);
  let mut probes = OTHERS + 3..;
  loop {
    let id = probes.next().unwrap_or(OTHERS);
    probe_made(&staged, id);
    probe_made(&serial, id);
    match staged.standing_step(ticket, &mut || true) {
      Some(StagingStep::Staged) => break,
      Some(StagingStep::More) => {}
      other => return Err(format!("the stage met {other:?}")),
    }
  }
  let _ = serial.submit_resolved(&inc);
  let staging = staged
    .take_standing(ticket)
    .ok_or("a reader gave the stage up")?;
  staged.publish(staging).ok_or("the stage did not publish")?;
  let (counts, twin) = (counted(&staged), counted(&serial));
  if counts != twin {
    return Err(format!("published counts {counts}\n   the twin's {twin}"));
  }
  Ok(())
}

/// The works [`proptest`] generates: one to eight, each of one to four changes.
fn works() -> impl Strategy<Value = Vec<Changes>> {
  prop::collection::vec(
    (
      prop::collection::vec((0usize..5, any::<u8>()), 1..5),
      any::<u8>(),
    ),
    1..9,
  )
}

/// The writers a green's own calls make: a commit, an apply and a fold (a deferral is held in `push`'s tests, which
/// build its push; a retirement in the lineage's).
fn writer() -> impl Strategy<Value = StageWriter> {
  prop_oneof![
    Just(StageWriter::Commit),
    Just(StageWriter::Apply),
    Just(StageWriter::Fold),
  ]
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]

  /// A-752 part 3c Unit B, B3 (oracle; main's ruling of 2026-11-28 05:15, W3, its three conditions). Do: stand the
  /// stage of the generated works' last on a green given the others, step it a generated number of turns, then let
  /// another writer write: a commit, a recorded version's apply, or a fold to the head. Its serial twin, given the same
  /// works but the last, sees that writer alone. Expect: the stage given up (its ticket finds none), counted once for
  /// that writer, no bytes standing, and every reader of the two at every version up to the head reading alike, with
  /// the same retention charge. Red with the writer's give-up removed: the stage stands on past it.
  #[test]
  fn a_standing_stage_is_given_up_by_every_writer_and_leaves_the_green_as_its_twin(
    steps in works(),
    turns in 0u64..8,
    by in writer(),
  ) {
    given_up_by(&steps, turns, by).map_err(TestCaseError::fail)?;
  }

  /// A-752 part 3c Unit B, B3 (main's ruling of 2026-11-28 10:14: a reader's identity fold is no writer). Do: stand the
  /// stage of the generated works' last on a green given the others, with published dirt unfolded, and fold the identity
  /// as a reader does before every turn and after the last; then publish it. Its serial twin takes the work whole.
  /// Expect: the stage never given up, and its publish reads as the twin's: the identity and every reader's read.
  #[test]
  fn a_readers_identity_fold_between_turns_leaves_the_stage_standing(steps in works()) {
    folded_between_turns(&steps).map_err(TestCaseError::fail)?;
  }

  /// A-752 part 3c Unit B, B3 (main's ruling of 2026-11-28 12:53: counts publish as what the stage counted, over what
  /// readers counted). Do: stand the stage of the generated works' last, a reader rebasing a probe before every turn
  /// (`Green::rebase`, which counts the files it makes through `&self`), then publish it; its serial twin rebases the
  /// same probes and takes the work whole. Expect: every counter as the twin's. Red with the stage's scalars swapped in whole:
  /// the readers' files made between its turns lost.
  #[test]
  fn a_stage_publishes_its_counts_over_what_readers_counted_between_its_turns(steps in works()) {
    let Some((last, before)) = steps.split_last() else {
      return Ok(());
    };
    counted_over_readers(before, last).map_err(TestCaseError::fail)?;
  }
}

/// A-752 part 3c Unit B, B3 (main's ruling of 2026-11-28 12:53: a counter's publish never takes it below what readers
/// alone moved it to). Do: stand a stage that makes no file (a mode set), a reader rebasing a probe before every turn,
/// then publish it; its serial twin rebases the same probes and sets the mode whole. Expect: every counter as the
/// twin's, the files the readers made counted. Red with the stage's scalars swapped in whole: the readers' count
/// taken back to what the stage began with.
#[test]
fn a_stage_that_counts_nothing_keeps_what_readers_counted_between_its_turns() {
  let mode_only: Changes = (vec![(2, 2)], 5);
  counted_over_readers(&[], &mode_only).unwrap();
  let green = given(&[]);
  let before = green.mapped_files_made();
  probe_made(&green, OTHERS + 3);
  assert!(
    green.mapped_files_made() > before,
    "a probe's files made count: the test is not vacuous"
  );
}
