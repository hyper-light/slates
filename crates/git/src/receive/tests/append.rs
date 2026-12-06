//! The appends that move refs (A-620 with A-642: each ref keeps its own log; an atomic push is one
//! entry on each ref it moves, appended only while each is at the position its verdict read).

use std::collections::BTreeMap;

use super::{ADVERTISED, Repo, commit_text, pack_of, request, unbounded, zero};
use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
use crate::receive::{
  ATOMIC_FAILURE, ATOMIC_TRANSACTION_FAILED, Command, Declined, FAILED_TO_UPDATE, Judge,
  NoneHidden, Outcome, Pushed, REFNAME_CONFLICT, Reported, message, receive,
};

/// Each ref's own log, as A-642 keeps it: a ref's position is how many entries its log holds. A
/// verdict reads the position; an append adds one entry, only while the ref is still at the
/// position read. A racing ref is moved by another push between this push's verdict on it and the
/// append.
#[derive(Default)]
struct Logs {
  /// Each ref's position, by name; a ref with no entry is at the start.
  positions: BTreeMap<Vec<u8>, u64>,
  /// The refs another push moves before this push's append on them.
  racing: Vec<Vec<u8>>,
  /// The refs whose verdict declines.
  declining: Vec<Vec<u8>>,
  /// Every append made, as the refs it moved.
  appended: Vec<Vec<Vec<u8>>>,
  /// Each ref's rank, by name ([`Judge::rank`]); a ref with none ranks 0.
  ranks: BTreeMap<Vec<u8>, u64>,
}

impl Logs {
  /// Where `name`'s log is.
  fn position(&self, name: &[u8]) -> u64 {
    self.positions.get(name).copied().unwrap_or_default()
  }

  /// Adds one entry to `name`'s log.
  fn advance(&mut self, name: &[u8]) {
    *self.positions.entry(name.to_vec()).or_default() += 1;
  }

  /// Lets another push move `name` first, if it races.
  fn race(&mut self, name: &[u8]) {
    if let Some(at) = self.racing.iter().position(|racing| racing == name) {
      self.racing.remove(at);
      self.advance(name);
    }
  }
}

/// The band-2 line of a ref that moved since it was read, as a test words it.
fn moved_line(name: &[u8]) -> Vec<u8> {
  message(&[b"cannot lock ref '", name, b"': it moved"].concat())
}

impl Judge for Logs {
  type Accepted = u64;

  fn rank(&mut self, command: &Command, _pushed: &Pushed<'_>) -> u64 {
    self.ranks.get(&command.name).copied().unwrap_or_default()
  }

  fn judge(&mut self, command: &Command, _pushed: &Pushed<'_>) -> Result<u64, Declined> {
    if self.declining.contains(&command.name) {
      return Err(Declined {
        reason: b"hook declined".to_vec(),
        hook: Vec::new(),
        message: None,
      });
    }
    Ok(self.position(&command.name))
  }

  fn append(&mut self, command: &Command, read: u64) -> Result<Vec<Reported>, Declined> {
    self.race(&command.name);
    if self.position(&command.name) != read {
      return Err(Declined {
        reason: FAILED_TO_UPDATE.to_vec(),
        hook: Vec::new(),
        message: Some(moved_line(&command.name)),
      });
    }
    self.advance(&command.name);
    self.appended.push(vec![command.name.clone()]);
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, u64)>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    for (command, _) in &accepted {
      self.race(&command.name);
    }
    let moved = accepted
      .iter()
      .find(|(command, read)| self.position(&command.name) != *read);
    if let Some((command, _)) = moved {
      return Err(Declined {
        reason: ATOMIC_TRANSACTION_FAILED.to_vec(),
        hook: Vec::new(),
        message: Some(moved_line(&command.name)),
      });
    }
    for (command, _) in &accepted {
      self.advance(&command.name);
    }
    let names = accepted.iter().map(|(command, _)| command.name.clone());
    self.appended.push(names.collect());
    Ok(Vec::new())
  }
}

/// The three refs every push here creates.
const NAMES: [&[u8]; 3] = [b"refs/heads/a", b"refs/heads/b", b"refs/heads/c"];

/// The outcomes of a push creating the three refs at one commit, `atomic` or not, judged and
/// appended by `logs`.
fn three_creates(atomic: bool, logs: &mut Logs) -> Vec<Outcome> {
  let mut repository = Repo::default();
  let tree = repository.with(Kind::Tree, b"");
  let commit = commit_text(tree, &[]);
  let id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  let commands: Vec<(ObjectId, ObjectId, &[u8])> =
    NAMES.iter().map(|name| (zero(), id, *name)).collect();
  let capabilities: &[u8] = if atomic {
    b" report-status atomic"
  } else {
    b" report-status"
  };
  let pack = pack_of(&[(Kind::Commit, &commit)]);
  let bytes = request(&[], &commands, capabilities, &[], &pack);
  let received = receive(
    &bytes,
    &ADVERTISED,
    &repository,
    &NoneHidden,
    logs,
    &mut unbounded(),
  );
  received.unwrap().outcomes
}

/// A refusal for `reason` with `line` on band 2.
fn refused(reason: &[u8], line: Option<Vec<u8>>) -> Outcome {
  Outcome::Ng(Declined {
    reason: reason.to_vec(),
    hook: Vec::new(),
    message: line,
  })
}

/// `names` as owned names.
fn owned(names: &[&[u8]]) -> Vec<Vec<u8>> {
  names.iter().map(|name| name.to_vec()).collect()
}

/// A-620 with A-642 (a push without `atomic` moves each ref on its own:
/// `execute_commands_non_atomic`). Do: create three refs, the second moved by another push between
/// its verdict and its append. Expect: the second refused `failed to update ref` with its band-2
/// line; the first and the third applied, each by an append of its own, the second's refusal
/// holding neither.
#[test]
fn without_atomic_each_ref_moves_on_its_own_log() {
  let mut logs = Logs {
    racing: owned(&[b"refs/heads/b"]),
    ..Logs::default()
  };
  let outcomes = three_creates(false, &mut logs);
  let failed = refused(FAILED_TO_UPDATE, Some(moved_line(b"refs/heads/b")));
  let applied = Outcome::Ok(Vec::new());
  assert_eq!(outcomes, [applied.clone(), failed, applied]);
  let each = [owned(&[b"refs/heads/a"]), owned(&[b"refs/heads/c"])];
  assert_eq!(logs.appended, each);
}

/// A-850 (a push without `atomic` decides its commands by rank, its outcomes in the order sent). Do: create three refs
/// ranked c, then a, then b, the second sent (b) declined by its verdict. Expect: c appended before a, b never; the
/// outcomes in the order sent, a applied, b its own reason, c applied.
#[test]
fn without_atomic_commands_are_decided_by_rank_and_reported_as_sent() {
  let mut logs = Logs {
    declining: owned(&[b"refs/heads/b"]),
    ranks: [
      (b"refs/heads/a", 1),
      (b"refs/heads/b", 2),
      (b"refs/heads/c", 0),
    ]
    .into_iter()
    .map(|(name, rank)| (name.to_vec(), rank))
    .collect(),
    ..Logs::default()
  };
  let outcomes = three_creates(false, &mut logs);
  let applied = Outcome::Ok(Vec::new());
  assert_eq!(
    outcomes,
    [applied.clone(), refused(b"hook declined", None), applied]
  );
  let each = [owned(&[b"refs/heads/c"]), owned(&[b"refs/heads/a"])];
  assert_eq!(logs.appended, each);
}

/// A-620 with A-642 (an atomic push is one entry on each ref it moves). Do: create three refs with
/// `atomic`, nothing racing. Expect: every command applied, by one append that moved all three.
#[test]
fn an_atomic_push_appends_to_every_ref_at_once() {
  let mut logs = Logs::default();
  let outcomes = three_creates(true, &mut logs);
  assert_eq!(outcomes, vec![Outcome::Ok(Vec::new()); 3]);
  assert_eq!(logs.appended, [owned(&NAMES)]);
}

/// A-620 with A-642 (an atomic push appends only while every ref is at the position read; git's
/// `atomic transaction failed`). Do: create three refs with `atomic`, the second moved by another
/// push between the verdicts and the append. Expect: nothing appended; every command `atomic
/// transaction failed`, the band-2 line once, with the first.
#[test]
fn an_atomic_push_whose_ref_moved_appends_to_none() {
  let mut logs = Logs {
    racing: owned(&[b"refs/heads/b"]),
    ..Logs::default()
  };
  let outcomes = three_creates(true, &mut logs);
  let first = refused(ATOMIC_TRANSACTION_FAILED, Some(moved_line(b"refs/heads/b")));
  let others = refused(ATOMIC_TRANSACTION_FAILED, None);
  assert_eq!(outcomes, [first, others.clone(), others]);
  assert!(logs.appended.is_empty());
}

/// A-620 with A-642 (a verdict moves nothing). Do: create three refs with `atomic`, the third's
/// verdict declined. Expect: nothing appended, though the first two were accepted; those two
/// `atomic push failure`, the third its own reason.
#[test]
fn a_verdict_moves_nothing_and_a_declined_atomic_push_appends_nothing() {
  let mut logs = Logs {
    declining: owned(&[b"refs/heads/c"]),
    ..Logs::default()
  };
  let outcomes = three_creates(true, &mut logs);
  let failure = refused(ATOMIC_FAILURE, None);
  let declined = refused(b"hook declined", None);
  assert_eq!(outcomes, [failure.clone(), failure, declined]);
  assert!(logs.appended.is_empty());
  assert!(logs.positions.is_empty());
}

/// One-commit repository and matching pack shared by D/F ref-conflict scenarios.
struct SingleCommitFixture {
  /// Repository holding the empty tree.
  repository: Repo,
  /// Object id of the root commit carried in `pack`.
  commit_id: ObjectId,
  /// Single-object pack carrying the root commit.
  pack: Vec<u8>,
}

impl SingleCommitFixture {
  /// Builds the empty-tree repository and single-commit pack.
  fn new() -> Self {
    let mut repository = Repo::default();
    let tree = repository.with(Kind::Tree, b"");
    let commit = commit_text(tree, &[]);
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
    let pack = pack_of(&[(Kind::Commit, &commit)]);
    Self {
      repository,
      commit_id,
      pack,
    }
  }

  /// Runs `receive` for `commands` (`atomic` or not) through `judge` and returns the outcomes.
  fn push<J: Judge>(
    &self,
    commands: &[(ObjectId, ObjectId, &[u8])],
    atomic: bool,
    judge: &mut J,
  ) -> Vec<Outcome> {
    let capabilities: &[u8] = if atomic {
      b" report-status atomic"
    } else {
      b" report-status"
    };
    let bytes = request(&[], commands, capabilities, &[], &self.pack);
    receive(
      &bytes,
      &ADVERTISED,
      &self.repository,
      &NoneHidden,
      judge,
      &mut unbounded(),
    )
    .unwrap()
    .outcomes
  }
}

/// Asserts `outcome` was refused for `reason`.
fn assert_declined_reason(outcome: &Outcome, reason: &[u8]) {
  match outcome {
    Outcome::Ng(declined) => assert_eq!(declined.reason, reason),
    other => panic!("expected refusal, got {other:?}"),
  }
}

/// Asserts `outcome` was refused for `reason` with a band-2 message containing `needle`.
fn assert_declined_with_message(outcome: &Outcome, reason: &[u8], needle: &str) {
  match outcome {
    Outcome::Ng(declined) => {
      assert_eq!(declined.reason, reason);
      let bytes = declined
        .message
        .as_deref()
        .expect("expected band-2 message");
      let text = String::from_utf8_lossy(bytes);
      assert!(text.contains(needle), "expected {needle:?} in {text:?}");
    }
    other => panic!("expected refusal, got {other:?}"),
  }
}

/// Asserts every outcome of an atomic D/F refusal carries [`ATOMIC_TRANSACTION_FAILED`], with the
/// band-2 message emitted once on command 0 and containing `needle`.
fn assert_atomic_df_outcomes(outcomes: &[Outcome], count: usize, needle: &str) {
  assert_eq!(outcomes.len(), count);
  assert_declined_with_message(&outcomes[0], ATOMIC_TRANSACTION_FAILED, needle);
  for outcome in &outcomes[1..] {
    assert_eq!(*outcome, refused(ATOMIC_TRANSACTION_FAILED, None));
  }
}

/// Verifies atomic intra-batch D/F conflicts roll back the entire batch in both ref orders,
/// including across an ASCII-intervening sibling (`'-' < '/'`), matching stock Git 2.56.1's
/// `atomic transaction failed` and `cannot process '<ancestor>' and '<descendant>' at the same time`.
fn assert_atomic_intra_batch_df_conflicts(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut logs = Logs::default();
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    true,
    &mut logs,
  );
  assert_atomic_df_outcomes(
    &outcomes,
    2,
    "error: cannot process 'refs/heads/topic' and 'refs/heads/topic/docs' at the same time\n",
  );
  assert!(logs.appended.is_empty());

  let mut logs = Logs::default();
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic/docs"),
      (zero(), id, b"refs/heads/topic-1"),
      (zero(), id, b"refs/heads/topic"),
    ],
    true,
    &mut logs,
  );
  assert_atomic_df_outcomes(
    &outcomes,
    3,
    "error: cannot lock ref 'refs/heads/topic': cannot process 'refs/heads/topic' and 'refs/heads/topic/docs' at the same time\n",
  );
  assert!(logs.appended.is_empty());
}

/// Verifies non-conflicting prefix shares (`topic` vs `topic2` and `refs/tags/topic/docs`) succeed.
fn assert_non_conflicting_prefix_batch(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut logs = Logs::default();
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic2"),
      (zero(), id, b"refs/tags/topic/docs"),
    ],
    true,
    &mut logs,
  );
  assert_eq!(outcomes, vec![Outcome::Ok(Vec::new()); 3]);
  assert_eq!(logs.appended.len(), 1);
}

/// Verifies non-atomic intra-batch D/F conflicts match stock Git 2.56.1 ordering and wording in
/// both wire orders (`[topic, topic/docs/deep, companion]` and `[topic/docs/deep, topic, companion]`),
/// across an ASCII-intervening sibling (`'-' < '/'`), and on 3-level chains (`a`, `a/b`, `a/b/c`).
fn assert_non_atomic_df_conflict_batch(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut forward_logs = Logs::default();
  let forward = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs/deep"),
      (zero(), id, b"refs/heads/companion"),
    ],
    false,
    &mut forward_logs,
  );
  assert_declined_with_message(
    &forward[0],
    REFNAME_CONFLICT,
    "error: cannot process 'refs/heads/topic' and 'refs/heads/topic/docs/deep' at the same time\n",
  );
  assert_eq!(forward[1], Outcome::Ok(Vec::new()));
  assert_eq!(forward[2], Outcome::Ok(Vec::new()));

  let mut reversed_logs = Logs::default();
  let reversed = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic/docs/deep"),
      (zero(), id, b"refs/heads/topic-1"),
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/companion"),
    ],
    false,
    &mut reversed_logs,
  );
  assert_eq!(reversed[0], Outcome::Ok(Vec::new()));
  assert_eq!(reversed[1], Outcome::Ok(Vec::new()));
  assert_declined_with_message(
    &reversed[2],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/topic': cannot process 'refs/heads/topic' and 'refs/heads/topic/docs/deep' at the same time\n",
  );
  assert_eq!(reversed[3], Outcome::Ok(Vec::new()));

  let mut chain_logs = Logs::default();
  let chain = fixture.push(
    &[
      (zero(), id, b"refs/heads/a"),
      (zero(), id, b"refs/heads/a/b"),
      (zero(), id, b"refs/heads/a/b/c"),
    ],
    false,
    &mut chain_logs,
  );
  assert_declined_reason(&chain[0], REFNAME_CONFLICT);
  assert_declined_reason(&chain[1], REFNAME_CONFLICT);
  assert_eq!(
    (&chain[2], chain_logs.appended.as_slice()),
    (
      &Outcome::Ok(Vec::new()),
      &[owned(&[b"refs/heads/a/b/c"])][..]
    )
  );
}

/// Verifies an existing-ref update (`!is_create()`) beats a conflicting create in either
/// ancestor/descendant direction in a non-atomic batch.
fn assert_non_atomic_existing_update_beats_create(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut anc_update_logs = Logs::default();
  let anc_update = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic/docs"),
      (id, id, b"refs/heads/topic"),
    ],
    false,
    &mut anc_update_logs,
  );
  assert_declined_with_message(
    &anc_update[0],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/topic/docs': 'refs/heads/topic' exists; cannot create 'refs/heads/topic/docs'\n",
  );
  assert_eq!(
    (&anc_update[1], anc_update_logs.appended.as_slice()),
    (
      &Outcome::Ok(Vec::new()),
      &[owned(&[b"refs/heads/topic"])][..]
    )
  );

  let mut desc_update_logs = Logs::default();
  let desc_update = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (id, id, b"refs/heads/topic/docs"),
    ],
    false,
    &mut desc_update_logs,
  );
  assert_declined_with_message(
    &desc_update[0],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/topic': 'refs/heads/topic/docs' exists; cannot create 'refs/heads/topic'\n",
  );
  assert_eq!(
    (&desc_update[1], desc_update_logs.appended.as_slice()),
    (
      &Outcome::Ok(Vec::new()),
      &[owned(&[b"refs/heads/topic/docs"])][..]
    )
  );
}

/// Verifies a non-atomic judge refusal on the descendant ref leaves its ancestor ref unblocked,
/// and a refusal on the ancestor ref leaves its descendant unblocked.
fn assert_non_atomic_declined_ref_does_not_block_child(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut child_declined = Logs {
    declining: owned(&[b"refs/heads/topic/docs"]),
    ..Logs::default()
  };
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    false,
    &mut child_declined,
  );
  assert_eq!(outcomes[0], Outcome::Ok(Vec::new()));
  assert_eq!(outcomes[1], refused(b"hook declined", None));
  assert_eq!(child_declined.appended, [owned(&[b"refs/heads/topic"])]);

  let mut parent_declined = Logs {
    declining: owned(&[b"refs/heads/topic"]),
    ..Logs::default()
  };
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    false,
    &mut parent_declined,
  );
  assert_declined_reason(&outcomes[0], REFNAME_CONFLICT);
  assert_eq!(outcomes[1], Outcome::Ok(Vec::new()));
  assert_eq!(
    parent_declined.appended,
    [owned(&[b"refs/heads/topic/docs"])]
  );
}

/// §4.17.2 "A push" (files-backend ref directory/file namespace conflicts): do push intra-batch
/// conflicting refs (`refs/heads/topic` and `refs/heads/topic/docs`, both orders, including an
/// ASCII-intervening sibling `refs/heads/topic-1` where `'-' < '/'`), non-conflicting prefix
/// shares (`refs/heads/topic` and `refs/heads/topic2`, `refs/tags/topic/docs`), and non-atomic
/// sibling creates. Expect: conflicting pairs are refused with stock Git 2.56.1's `refname
/// conflict` (`cannot process` for same-batch creates, `cannot lock ref` for existing refs),
/// `--atomic` rolls back the entire batch with `atomic transaction failed` (band-2 emitted once),
/// non-conflicting names succeed, and without `--atomic` a declined first ref does not block the
/// second.
#[test]
fn df_ref_namespace_conflicts_are_refused_and_atomic_batches_roll_back() {
  let fixture = SingleCommitFixture::new();
  assert_atomic_intra_batch_df_conflicts(&fixture);
  assert_non_conflicting_prefix_batch(&fixture);
  assert_non_atomic_df_conflict_batch(&fixture);
  assert_non_atomic_existing_update_beats_create(&fixture);
  assert_non_atomic_declined_ref_does_not_block_child(&fixture);
}

/// A test judge holding pre-existing repository ref names so cross-push D/F namespace conflict
/// checks (including delete-then-create replacement, hidden-ref redaction, and atomic rollback)
/// are verified end to end.
#[derive(Default)]
struct ExistingRefsJudge {
  /// Refs already present in the repository before the push.
  existing: std::collections::BTreeSet<Vec<u8>>,
  /// Refs hidden from the pushing principal (read-denied by policy).
  hidden: std::collections::BTreeSet<Vec<u8>>,
  /// Refs whose verdict declines.
  declining: Vec<Vec<u8>>,
  /// Applied commands recorded as batches (one entry per non-atomic append, one vec per atomic).
  appended: Vec<Vec<Vec<u8>>>,
}

impl ExistingRefsJudge {
  /// Builds a judge pre-populated with `existing` repository ref names.
  fn with_existing(existing: &[&[u8]]) -> Self {
    Self {
      existing: existing.iter().map(|name| name.to_vec()).collect(),
      ..Self::default()
    }
  }
}

impl Judge for ExistingRefsJudge {
  type Accepted = ();

  fn judge(&mut self, command: &Command, _pushed: &Pushed<'_>) -> Result<(), Declined> {
    if self.declining.contains(&command.name) {
      return Err(Declined {
        reason: b"hook declined".to_vec(),
        hook: Vec::new(),
        message: None,
      });
    }
    Ok(())
  }

  fn append(&mut self, command: &Command, (): ()) -> Result<Vec<Reported>, Declined> {
    if command.is_delete() {
      self.existing.remove(&command.name);
    } else {
      self.existing.insert(command.name.clone());
    }
    self.appended.push(vec![command.name.clone()]);
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, ())>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    for (command, _) in &accepted {
      if command.is_delete() {
        self.existing.remove(&command.name);
      }
    }
    for (command, _) in &accepted {
      if !command.is_delete() {
        self.existing.insert(command.name.clone());
      }
    }
    self
      .appended
      .push(accepted.iter().map(|(c, _)| c.name.clone()).collect());
    Ok(Vec::new())
  }

  fn ref_conflict(&self, name: &[u8], deleted: &[&[u8]]) -> Option<crate::receive::RefConflict> {
    let existing = self.existing.iter().find(|existing| {
      !deleted.contains(&existing.as_slice())
        && crate::receive::refs_conflict(existing.as_slice(), name)
    })?;
    Some(if self.hidden.contains(existing) {
      crate::receive::RefConflict::Hidden
    } else {
      crate::receive::RefConflict::Visible(existing.clone())
    })
  }
}

/// Verifies `refs_conflict` boundary cases across ancestor/descendant and sibling prefixes.
fn assert_refs_conflict_boundaries() {
  let cases: [(&[u8], &[u8], bool); 7] = [
    (b"refs/heads/topic", b"refs/heads/topic/docs", true),
    (b"refs/heads/topic/docs", b"refs/heads/topic", true),
    (b"refs/heads/topic", b"refs/heads/topic/a/b", true),
    (b"refs/heads/topic", b"refs/heads/topic2", false),
    (b"refs/heads/topic", b"refs/heads/topic", false),
    (b"refs/heads/a/b", b"refs/heads/a/c", false),
    (b"refs/heads/topic", b"refs/tags/topic/docs", false),
  ];
  for (left, right, expected) in cases {
    assert_eq!(crate::receive::refs_conflict(left, right), expected);
  }
}

/// Verifies atomic pushes creating a child or parent of a pre-existing ref roll back cleanly.
fn assert_atomic_cross_push_df_conflicts(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic"]);
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/good"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    true,
    &mut judge,
  );
  assert_atomic_df_outcomes(
    &outcomes,
    2,
    "error: cannot lock ref 'refs/heads/topic/docs': 'refs/heads/topic' exists; cannot create 'refs/heads/topic/docs'\n",
  );
  assert!(judge.appended.is_empty());

  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic/docs"]);
  let outcomes = fixture.push(&[(zero(), id, b"refs/heads/topic")], true, &mut judge);
  assert_atomic_df_outcomes(
    &outcomes,
    1,
    "error: cannot lock ref 'refs/heads/topic': 'refs/heads/topic/docs' exists; cannot create 'refs/heads/topic'\n",
  );
  assert!(judge.appended.is_empty());
}

/// Verifies `--atomic` delete+create D/F replacement is refused in both directions (matching
/// stock Git 2.56.1 `files-loose`, `files-packed`, and `reftable`) and preserves the original ref.
fn assert_atomic_single_delete_replace(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic"]);
  let to_desc = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs/deep"),
    ],
    true,
    &mut judge,
  );
  assert_atomic_df_outcomes(
    &to_desc,
    2,
    "error: cannot lock ref 'refs/heads/topic/docs/deep': 'refs/heads/topic' exists; cannot create 'refs/heads/topic/docs/deep'\n",
  );
  assert_eq!(
    (
      judge.appended.is_empty(),
      judge.existing.contains(b"refs/heads/topic".as_slice()),
      judge
        .existing
        .contains(b"refs/heads/topic/docs/deep".as_slice()),
    ),
    (true, true, false)
  );

  let mut desc_judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic/docs/deep"]);
  let to_anc = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic/docs/deep"),
      (zero(), id, b"refs/heads/topic"),
    ],
    true,
    &mut desc_judge,
  );
  assert_atomic_df_outcomes(
    &to_anc,
    2,
    "error: cannot lock ref 'refs/heads/topic': 'refs/heads/topic/docs/deep' exists; cannot create 'refs/heads/topic'\n",
  );
  assert_eq!(
    (
      desc_judge.appended.is_empty(),
      desc_judge
        .existing
        .contains(b"refs/heads/topic/docs/deep".as_slice()),
      desc_judge.existing.contains(b"refs/heads/topic".as_slice()),
    ),
    (true, true, false)
  );
}

/// Verifies `--atomic` rejects both partial and full delete+create of a multi-child directory
/// while preserving all original refs (matching stock Git 2.56.1), whereas non-atomic full
/// delete+create succeeds.
fn assert_atomic_multi_child_delete_replace(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic/a", b"refs/heads/topic/b"]);
  let partial = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic/a"),
      (zero(), id, b"refs/heads/topic"),
    ],
    true,
    &mut judge,
  );
  assert_atomic_df_outcomes(
    &partial,
    2,
    "cannot lock ref 'refs/heads/topic': 'refs/heads/topic/",
  );
  assert!(judge.appended.is_empty());

  let full_atomic = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic/a"),
      (id, zero(), b"refs/heads/topic/b"),
      (zero(), id, b"refs/heads/topic"),
    ],
    true,
    &mut judge,
  );
  assert_atomic_df_outcomes(
    &full_atomic,
    3,
    "cannot lock ref 'refs/heads/topic': 'refs/heads/topic/",
  );
  assert_eq!(
    (
      judge.appended.is_empty(),
      judge.existing.contains(b"refs/heads/topic/a".as_slice()),
      judge.existing.contains(b"refs/heads/topic/b".as_slice()),
    ),
    (true, true, true)
  );

  let full_non_atomic = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic/a"),
      (id, zero(), b"refs/heads/topic/b"),
      (zero(), id, b"refs/heads/topic"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(
    (
      full_non_atomic,
      judge.existing.contains(b"refs/heads/topic".as_slice())
    ),
    (vec![Outcome::Ok(Vec::new()); 3], true)
  );
}

/// Verifies non-atomic cross-push conflicts, clean delete-then-create in both directions, and
/// declined-delete blocking.
fn assert_non_atomic_cross_push_df_and_replace(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic"]);
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/good"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(outcomes[0], Outcome::Ok(Vec::new()));
  assert_declined_with_message(
    &outcomes[1],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/topic/docs': 'refs/heads/topic' exists; cannot create 'refs/heads/topic/docs'\n",
  );

  let mut judge = ExistingRefsJudge::with_existing(&[b"refs/heads/topic"]);
  let to_desc = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs/deep"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(to_desc, vec![Outcome::Ok(Vec::new()); 2]);
  let to_anc = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic/docs/deep"),
      (zero(), id, b"refs/heads/topic"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(to_anc, vec![Outcome::Ok(Vec::new()); 2]);

  let mut judge = ExistingRefsJudge {
    existing: [b"refs/heads/topic".to_vec()].into_iter().collect(),
    declining: owned(&[b"refs/heads/topic"]),
    ..ExistingRefsJudge::default()
  };
  let outcomes = fixture.push(
    &[
      (id, zero(), b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/docs"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(outcomes[0], refused(b"hook declined", None));
  assert_declined_reason(&outcomes[1], REFNAME_CONFLICT);
}

/// Verifies a read-denied (`RefConflict::Hidden`) existing ref still refuses D/F creation both
/// atomically and non-atomically without disclosing the hidden ref name in side-band-2 output.
fn assert_hidden_ref_conflict_redacts_name(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let hidden_name = b"refs/heads/secret/child";
  for (atomic, expected_reason) in [(false, REFNAME_CONFLICT), (true, ATOMIC_TRANSACTION_FAILED)] {
    let mut judge = ExistingRefsJudge::with_existing(&[hidden_name]);
    judge.hidden.insert(hidden_name.to_vec());
    let outcomes = fixture.push(&[(zero(), id, b"refs/heads/secret")], atomic, &mut judge);
    assert_declined_with_message(
      &outcomes[0],
      expected_reason,
      "error: cannot lock ref 'refs/heads/secret': refname conflict\n",
    );
    let Outcome::Ng(declined) = &outcomes[0] else {
      panic!("expected refusal");
    };
    let text = String::from_utf8_lossy(declined.message.as_deref().unwrap_or_default());
    assert!(
      !text.contains("secret/child") && !text.contains("exists; cannot create"),
      "hidden ref name leaked in band-2 message: {text:?}"
    );
    assert!(judge.appended.is_empty());
  }
}

/// Verifies `funny refname` (`refs/heads/topic/`) is reported ahead of D/F conflict checks.
fn assert_funny_refname_precedes_df_conflict(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut judge = ExistingRefsJudge::default();
  let outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/"),
    ],
    false,
    &mut judge,
  );
  assert_eq!(outcomes[0], Outcome::Ok(Vec::new()));
  assert_declined_reason(&outcomes[1], b"funny refname");

  let mut atomic_judge = ExistingRefsJudge::default();
  let atomic_outcomes = fixture.push(
    &[
      (zero(), id, b"refs/heads/topic"),
      (zero(), id, b"refs/heads/topic/"),
    ],
    true,
    &mut atomic_judge,
  );
  assert_eq!(atomic_outcomes[0], refused(ATOMIC_FAILURE, None));
  assert_declined_reason(&atomic_outcomes[1], b"funny refname");
  assert!(atomic_judge.appended.is_empty());
}

/// §4.17.2 "A push" (cross-push D/F ref namespace conflicts against pre-existing refs, including
/// delete-then-create replacement and atomic rollback): do test `refs_conflict` boundary cases,
/// existing `refs/heads/topic` vs creating `refs/heads/topic/docs` (and vice versa), atomic
/// delete-then-create refused (matching stock Git 2.56.1), partial and full atomic delete+create
/// of a multi-child directory refused, non-atomic full delete+create allowed, hidden-ref
/// redaction, and `funny refname` precedence. Expect: every post-batch D/F conflict is rejected
/// (rolling back `--atomic` batches cleanly), while clean non-atomic replacements and
/// non-conflicting names succeed.
#[test]
fn cross_push_df_ref_namespace_conflicts_and_delete_replace() {
  assert_refs_conflict_boundaries();
  let fixture = SingleCommitFixture::new();
  assert_atomic_cross_push_df_conflicts(&fixture);
  assert_atomic_single_delete_replace(&fixture);
  assert_atomic_multi_child_delete_replace(&fixture);
  assert_non_atomic_cross_push_df_and_replace(&fixture);
  assert_hidden_ref_conflict_redacts_name(&fixture);
  assert_funny_refname_precedes_df_conflict(&fixture);
  assert_atomic_early_non_commit_precedes_df(&fixture);
}

/// Verifies `df_reason_parity_early.py` parity: under `--atomic`, an early non-commit branch
/// refusal takes precedence over D/F conflicts regardless of command order, reporting
/// `invalid new value provided` on the non-commit ref and `atomic push failure` on every sibling.
fn assert_atomic_early_non_commit_precedes_df(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, b"").unwrap();
  let mut judge_first = ExistingRefsJudge::with_existing(&[b"refs/heads/x"]);
  let first = fixture.push(
    &[
      (zero(), tree_id, b"refs/heads/t"),
      (zero(), id, b"refs/heads/x/y"),
    ],
    true,
    &mut judge_first,
  );
  assert_declined_with_message(
    &first[0],
    crate::receive::INVALID_NEW_VALUE,
    &format!("error: trying to write non-commit object {tree_id} to branch 'refs/heads/t'\n"),
  );
  assert_eq!(first[1], refused(ATOMIC_FAILURE, None));
  assert!(judge_first.appended.is_empty());

  let mut judge_last = ExistingRefsJudge::with_existing(&[b"refs/heads/x"]);
  let last = fixture.push(
    &[
      (zero(), id, b"refs/heads/a/x/y"),
      (zero(), id, b"refs/heads/x/y"),
      (zero(), tree_id, b"refs/heads/t"),
    ],
    true,
    &mut judge_last,
  );
  assert_eq!(last[0], refused(ATOMIC_FAILURE, None));
  assert_eq!(last[1], refused(ATOMIC_FAILURE, None));
  assert_declined_with_message(
    &last[2],
    crate::receive::INVALID_NEW_VALUE,
    &format!("error: trying to write non-commit object {tree_id} to branch 'refs/heads/t'\n"),
  );
  assert!(judge_last.appended.is_empty());
}

/// Shape: batch sizes tested for cooperative atomic D/F validation (`atomic-step.rs` repro).
const COOPERATIVE_ATOMIC_COUNTS: [usize; 4] = [1, 8, 32, 128];

/// A judge counting `ref_conflict`, `judge`, and `append_atomic` calls per
/// [`crate::receive::Deciding::step`] while enforcing D/F checks against `existing` refs.
#[derive(Default)]
struct CountingAtomicJudge {
  /// Pre-existing repository ref names checked by `ref_conflict`.
  existing: std::collections::BTreeSet<Vec<u8>>,
  /// Total `ref_conflict` invocations observed so far.
  ref_conflict_calls: std::cell::Cell<usize>,
  /// Total `judge` invocations observed so far.
  judge_calls: usize,
  /// Total `append_atomic` invocations observed so far.
  atomic_appends: usize,
}

impl Judge for CountingAtomicJudge {
  type Accepted = ();

  fn ref_conflict(&self, name: &[u8], deleted: &[&[u8]]) -> Option<crate::receive::RefConflict> {
    self
      .ref_conflict_calls
      .set(self.ref_conflict_calls.get() + 1);
    self
      .existing
      .iter()
      .find(|existing| {
        !deleted.contains(&existing.as_slice())
          && crate::receive::refs_conflict(existing.as_slice(), name)
      })
      .map(|existing| crate::receive::RefConflict::Visible(existing.clone()))
  }

  fn judge(&mut self, _command: &Command, _pushed: &Pushed<'_>) -> Result<(), Declined> {
    self.judge_calls += 1;
    Ok(())
  }

  fn append(&mut self, _command: &Command, (): ()) -> Result<Vec<Reported>, Declined> {
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, ())>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    self.atomic_appends += 1;
    Ok(vec![Vec::new(); accepted.len()])
  }
}

/// Drives an atomic `commands` batch through [`crate::receive::Deciding::step`] one step at a
/// time, returning `(outcomes, first_step_df_calls, max_step_df_calls, max_step_judge_calls)`.
fn drive_atomic_steps(
  commands: Vec<Command>,
  judge: &mut CountingAtomicJudge,
) -> (Vec<Outcome>, usize, usize, usize) {
  let empty_pack_trailer = ObjectId::from_hex(
    ObjectFormat::Sha1,
    b"029d08823bd8a8eab510ad6ac75c823cfd3ed31e",
  )
  .unwrap();
  let mut repo = Repo::default();
  let _ = repo.with(Kind::Blob, b"fixture");
  let request = crate::receive::Request {
    format: ObjectFormat::Sha1,
    commands,
    shallow: Vec::new(),
    options: Vec::new(),
    requested: crate::receive::Requested {
      atomic: true,
      ..Default::default()
    },
  };
  let mut admission = unbounded();
  let checked = crate::receive::check(
    request,
    Some(Ok(crate::unpack::Kept {
      objects: Vec::new(),
      checksum: empty_pack_trailer,
      has_external_ref_deltas: false,
    })),
    (&repo, &crate::unpack::Held::default()),
    &NoneHidden,
    &mut admission,
  )
  .unwrap();
  let mut deciding = crate::receive::Deciding::new(checked, &mut admission).unwrap();
  let mut first_step_df = 0;
  let mut max_step_df = 0;
  let mut max_step_judge = 0;
  let mut step_index = 0usize;
  loop {
    let df_before = judge.ref_conflict_calls.get();
    let judge_before = judge.judge_calls;
    let done = deciding.step(None, judge, &mut admission).unwrap();
    let df_delta = judge.ref_conflict_calls.get() - df_before;
    let judge_delta = judge.judge_calls - judge_before;
    if step_index == 0 {
      first_step_df = df_delta;
    }
    max_step_df = max_step_df.max(df_delta);
    max_step_judge = max_step_judge.max(judge_delta);
    step_index += 1;
    if done {
      break;
    }
  }
  (
    deciding.received().outcomes,
    first_step_df,
    max_step_df,
    max_step_judge,
  )
}

/// Verifies one atomic batch of `count` sibling tags stays O(1) namespace and verdict calls per
/// step and commits atomically.
fn assert_cooperative_atomic_batch(blob: ObjectId, count: usize) {
  let commands = (0..count)
    .map(|index| Command {
      old: zero(),
      new: blob,
      name: format!("refs/tags/v{index:03}").into_bytes(),
    })
    .collect();
  let mut judge = CountingAtomicJudge::default();
  let (outcomes, first_df, max_df, max_judge) = drive_atomic_steps(commands, &mut judge);
  assert_eq!(
    (
      first_df <= 1,
      max_df <= 1,
      max_judge <= 1,
      judge.ref_conflict_calls.get(),
      judge.judge_calls,
      judge.atomic_appends,
      outcomes,
    ),
    (
      true,
      true,
      true,
      count,
      count,
      1,
      vec![Outcome::Ok(Vec::new()); count],
    ),
    "refs={count}: first_df={first_df}, max_df={max_df}, max_judge={max_judge}"
  );
}

/// Verifies one two-command conflicting atomic batch fails atomically on command 1 with at most
/// one namespace check per step and zero verdicts or appends.
fn assert_cooperative_atomic_df_refusal(
  commands: Vec<Command>,
  existing: &[&[u8]],
  expected_needle: &str,
) {
  let mut judge = CountingAtomicJudge {
    existing: existing.iter().map(|name| name.to_vec()).collect(),
    ..CountingAtomicJudge::default()
  };
  let (outcomes, first_df, max_df, _) = drive_atomic_steps(commands, &mut judge);
  assert_eq!(
    (
      first_df <= 1,
      max_df <= 1,
      judge.judge_calls,
      judge.atomic_appends
    ),
    (true, true, 0, 0)
  );
  assert_atomic_df_outcomes(&outcomes, 2, expected_needle);
}

/// §4.3 & §4.17.2 (cooperative shard step bounds on atomic D/F validation; repro `atomic-step.rs`):
/// do step 1, 8, 32, and 128 valid atomic sibling tags plus intra-batch and existing-ref
/// delete+create D/F conflict batches through [`crate::receive::Deciding::step`]. Expect: step 1
/// and every subsequent step invoke `Judge::ref_conflict` at most once (`<= 1`), every step runs
/// at most one `Judge::judge`, valid sibling batches commit atomically, and D/F conflicts roll
/// back atomically before any verdict.
#[test]
fn atomic_df_validation_steps_one_command_per_deciding_step() {
  let blob = name_of(ObjectFormat::Sha1, Kind::Blob, b"fixture").unwrap();
  for count in COOPERATIVE_ATOMIC_COUNTS {
    assert_cooperative_atomic_batch(blob, count);
  }
  assert_cooperative_atomic_df_refusal(
    vec![
      Command {
        old: zero(),
        new: blob,
        name: b"refs/tags/v000".to_vec(),
      },
      Command {
        old: zero(),
        new: blob,
        name: b"refs/tags/v000/child".to_vec(),
      },
    ],
    &[],
    "error: cannot process 'refs/tags/v000' and 'refs/tags/v000/child' at the same time\n",
  );
  assert_cooperative_atomic_df_refusal(
    vec![
      Command {
        old: blob,
        new: zero(),
        name: b"refs/tags/topic".to_vec(),
      },
      Command {
        old: zero(),
        new: blob,
        name: b"refs/tags/topic/child".to_vec(),
      },
    ],
    &[b"refs/tags/topic"],
    "error: cannot lock ref 'refs/tags/topic/child': 'refs/tags/topic' exists; cannot create 'refs/tags/topic/child'\n",
  );
}

/// Verifies non-atomic 3-level chain D/F wording in both forward and reverse wire orders against
/// stock Git 2.56.1 (`df_band2_desc_first.py`).
fn assert_non_atomic_chain3_df_wording(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut fwd_logs = Logs::default();
  let fwd = fixture.push(
    &[
      (zero(), id, b"refs/heads/a"),
      (zero(), id, b"refs/heads/a/b"),
      (zero(), id, b"refs/heads/a/b/c"),
    ],
    false,
    &mut fwd_logs,
  );
  assert_declined_with_message(
    &fwd[0],
    REFNAME_CONFLICT,
    "error: cannot process 'refs/heads/a' and 'refs/heads/a/b' at the same time\n",
  );
  assert_declined_with_message(
    &fwd[1],
    REFNAME_CONFLICT,
    "error: cannot process 'refs/heads/a/b' and 'refs/heads/a/b/c' at the same time\n",
  );
  assert_eq!(fwd[2], Outcome::Ok(Vec::new()));

  let mut rev_logs = Logs::default();
  let rev = fixture.push(
    &[
      (zero(), id, b"refs/heads/a/b/c"),
      (zero(), id, b"refs/heads/a/b"),
      (zero(), id, b"refs/heads/a"),
    ],
    false,
    &mut rev_logs,
  );
  assert_eq!(rev[0], Outcome::Ok(Vec::new()));
  assert_declined_with_message(
    &rev[1],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/a/b': cannot process 'refs/heads/a/b' and 'refs/heads/a' at the same time\n",
  );
  assert_declined_with_message(
    &rev[2],
    REFNAME_CONFLICT,
    "error: cannot lock ref 'refs/heads/a': cannot process 'refs/heads/a' and 'refs/heads/a/b/c' at the same time\n",
  );
}

/// Verifies atomic descendant-first (`a/b`, `a`), reversed 3-chain (`a/b/c`, `a/b`, `a`), and
/// multi-child ancestor-first (`t`, `t/z`, `t/a`) match stock Git 2.56.1 band-2 lines.
fn assert_atomic_descendant_first_df_wording(fixture: &SingleCommitFixture) {
  let id = fixture.commit_id;
  let mut logs = Logs::default();
  let ab_a = fixture.push(
    &[
      (zero(), id, b"refs/heads/a/b"),
      (zero(), id, b"refs/heads/a"),
    ],
    true,
    &mut logs,
  );
  assert_atomic_df_outcomes(
    &ab_a,
    2,
    "error: cannot lock ref 'refs/heads/a': cannot process 'refs/heads/a' and 'refs/heads/a/b' at the same time\n",
  );
  let rev3 = fixture.push(
    &[
      (zero(), id, b"refs/heads/a/b/c"),
      (zero(), id, b"refs/heads/a/b"),
      (zero(), id, b"refs/heads/a"),
    ],
    true,
    &mut logs,
  );
  assert_atomic_df_outcomes(
    &rev3,
    3,
    "error: cannot lock ref 'refs/heads/a/b': cannot process 'refs/heads/a/b' and 'refs/heads/a' at the same time\n",
  );
  let multi = fixture.push(
    &[
      (zero(), id, b"refs/heads/t"),
      (zero(), id, b"refs/heads/t/z"),
      (zero(), id, b"refs/heads/t/a"),
    ],
    true,
    &mut logs,
  );
  assert_atomic_df_outcomes(
    &multi,
    3,
    "error: cannot process 'refs/heads/t' and 'refs/heads/t/a' at the same time\n",
  );
  assert!(logs.appended.is_empty());
}

/// §4.17.2 "A push" (stock Git 2.56.1 descendant-first D/F band-2 parity; `df_band2_desc_first.py`):
/// do push 3-level forward/reverse chains and descendant-first pairs both non-atomically and
/// atomically. Expect: descendant-first carries `cannot lock ref '<name>': ` and selects the exact
/// stock Git 2.56.1 ancestor/descendant pair.
#[test]
fn descendant_first_and_chain_df_wording_matches_stock_git_2_56() {
  let fixture = SingleCommitFixture::new();
  assert_non_atomic_chain3_df_wording(&fixture);
  assert_atomic_descendant_first_df_wording(&fixture);
}

/// Judge with a controllable monotonic `namespace_revision`, injectable concurrent ref changes,
/// and cooperative `ready_to_append` restaging turns to test `AtomicPhase::RecheckingDf` pacing,
/// restage deferral, non-conflicting commit, conflicting refusal, and fail-closed termination
/// without livelock.
#[derive(Default)]
struct RevisionAtomicJudge {
  /// Pre-existing repository ref names checked by `ref_conflict`.
  existing: std::collections::BTreeSet<Vec<u8>>,
  /// Refs hidden from the pushing principal.
  hidden: std::collections::BTreeSet<Vec<u8>>,
  /// Current O(1) namespace revision reported by `namespace_revision`.
  revision: u64,
  /// Remaining `ready_to_append` turns that return `false` while restaging cooperatively.
  restage_turns_left: usize,
  /// Total `ref_conflict` calls observed.
  ref_conflict_calls: std::cell::Cell<usize>,
  /// Total `ready_to_append` calls observed.
  ready_to_append_calls: usize,
  /// Total `append_atomic` calls observed.
  atomic_appends: usize,
}

impl Judge for RevisionAtomicJudge {
  type Accepted = ();

  fn ready_to_append(&mut self) -> bool {
    self.ready_to_append_calls += 1;
    if self.restage_turns_left > 0 {
      self.restage_turns_left -= 1;
      return false;
    }
    true
  }

  fn namespace_revision(&self) -> u64 {
    self.revision
  }

  fn ref_conflict(&self, name: &[u8], deleted: &[&[u8]]) -> Option<crate::receive::RefConflict> {
    self
      .ref_conflict_calls
      .set(self.ref_conflict_calls.get() + 1);
    let hit = self.existing.iter().find(|existing| {
      !deleted.contains(&existing.as_slice())
        && crate::receive::refs_conflict(existing.as_slice(), name)
    })?;
    Some(if self.hidden.contains(hit) {
      crate::receive::RefConflict::Hidden
    } else {
      crate::receive::RefConflict::Visible(hit.clone())
    })
  }

  fn judge(&mut self, _command: &Command, _pushed: &Pushed<'_>) -> Result<(), Declined> {
    Ok(())
  }

  fn append(&mut self, _command: &Command, (): ()) -> Result<Vec<Reported>, Declined> {
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, ())>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    self.atomic_appends += 1;
    Ok(vec![Vec::new(); accepted.len()])
  }
}

/// Starts a checked atomic `Deciding<()>` over `names` pointing to `blob`.
fn start_atomic_deciding(
  blob: ObjectId,
  names: &[&[u8]],
) -> (crate::receive::Deciding<()>, crate::Admission) {
  let empty_pack_trailer = ObjectId::from_hex(
    ObjectFormat::Sha1,
    b"029d08823bd8a8eab510ad6ac75c823cfd3ed31e",
  )
  .unwrap();
  let mut repo = Repo::default();
  let _ = repo.with(Kind::Blob, b"fixture");
  let commands = names
    .iter()
    .map(|name| Command {
      old: zero(),
      new: blob,
      name: name.to_vec(),
    })
    .collect();
  let request = crate::receive::Request {
    format: ObjectFormat::Sha1,
    commands,
    shallow: Vec::new(),
    options: Vec::new(),
    requested: crate::receive::Requested {
      atomic: true,
      ..Default::default()
    },
  };
  let mut admission = unbounded();
  let checked = crate::receive::check(
    request,
    Some(Ok(crate::unpack::Kept {
      objects: Vec::new(),
      checksum: empty_pack_trailer,
      has_external_ref_deltas: false,
    })),
    (&repo, &crate::unpack::Held::default()),
    &NoneHidden,
    &mut admission,
  )
  .unwrap();
  let deciding = crate::receive::Deciding::new(checked, &mut admission).unwrap();
  (deciding, admission)
}

/// Advances `deciding` by `steps`, asserting it does not finish early and every step does `<= 1`
/// `ref_conflict` lookup.
fn step_n_bounded(
  deciding: &mut crate::receive::Deciding<()>,
  judge: &mut RevisionAtomicJudge,
  admission: &mut crate::Admission,
  steps: usize,
) {
  for _ in 0..steps {
    let before = judge.ref_conflict_calls.get();
    let done = deciding.step(None, judge, admission).unwrap();
    assert!(!done);
    assert!(judge.ref_conflict_calls.get() - before <= 1);
  }
}

/// Finishes `deciding` one step at a time, returning `(outcomes, max_df_per_step)`.
fn finish_bounded(
  mut deciding: crate::receive::Deciding<()>,
  judge: &mut RevisionAtomicJudge,
  admission: &mut crate::Admission,
) -> (Vec<Outcome>, usize) {
  let mut max_step = 0usize;
  loop {
    let before = judge.ref_conflict_calls.get();
    let done = deciding.step(None, judge, admission).unwrap();
    max_step = max_step.max(judge.ref_conflict_calls.get() - before);
    if done {
      return (deciding.received().outcomes, max_step);
    }
  }
}

/// Verifies a concurrent non-conflicting revision bump triggers one bounded `RecheckingDf` pass
/// (`<= 1` lookup/step) and still commits cleanly.
fn assert_recheck_non_conflicting_commits(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut judge = RevisionAtomicJudge {
    revision: 1,
    ..RevisionAtomicJudge::default()
  };
  // 2 CheckingDf steps + 2 Judging steps -> paused at Appending { rechecked: false }.
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 4);
  judge.existing.insert(b"refs/tags/other".to_vec());
  judge.revision = 2;
  let (outcomes, max_step) = finish_bounded(deciding, &mut judge, &mut admission);
  assert_eq!(
    (
      outcomes,
      max_step <= 1,
      judge.ref_conflict_calls.get(),
      judge.atomic_appends
    ),
    (vec![Outcome::Ok(Vec::new()); 2], true, 4, 1)
  );
}

/// Verifies a concurrent conflicting (including hidden) revision bump is caught during
/// `RecheckingDf` with `<= 1` lookup/step and zero `append_atomic` calls.
fn assert_recheck_conflicting_and_hidden_refuse(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/keep", b"refs/tags/secret"]);
  let mut judge = RevisionAtomicJudge {
    revision: 10,
    ..RevisionAtomicJudge::default()
  };
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 4);
  judge.existing.insert(b"refs/tags/secret/child".to_vec());
  judge.hidden.insert(b"refs/tags/secret/child".to_vec());
  judge.revision = 11;
  let (outcomes, max_step) = finish_bounded(deciding, &mut judge, &mut admission);
  assert_eq!((max_step <= 1, judge.atomic_appends), (true, 0));
  assert_atomic_df_outcomes(
    &outcomes,
    2,
    "error: cannot lock ref 'refs/tags/secret': refname conflict\n",
  );
}

/// Verifies a second concurrent namespace revision move during `RecheckingDf` fails closed with
/// `ATOMIC_TRANSACTION_FAILED` (no livelock, no retry constants, zero `append_atomic`).
fn assert_recheck_double_race_fails_closed(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut judge = RevisionAtomicJudge {
    revision: 1,
    ..RevisionAtomicJudge::default()
  };
  // Complete CheckingDf (2) + Judging (2).
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 4);
  // First move -> Appending transitions to RecheckingDf { at: 0 } (1 step) + checks at=0 (1 step).
  judge.revision = 2;
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 2);
  // Second move during RecheckingDf -> after at=1 finishes, Appending { rechecked: true } fails closed.
  judge.revision = 3;
  let (outcomes, max_step) = finish_bounded(deciding, &mut judge, &mut admission);
  assert_eq!(
    (outcomes, max_step <= 1, judge.atomic_appends),
    (vec![refused(ATOMIC_TRANSACTION_FAILED, None); 2], true, 0)
  );
}

/// Wrapper over [`RevisionAtomicJudge`] that overrides [`Judge::df_recheck_budget`] to test
/// multi-pass derived recheck budgets while keeping [`RevisionAtomicJudge`] on the trait default.
struct BudgetedAtomicJudge {
  /// Underlying revision-tracking judge.
  inner: RevisionAtomicJudge,
  /// Derived recheck budget returned by [`Judge::df_recheck_budget`].
  budget: usize,
}

impl Judge for BudgetedAtomicJudge {
  type Accepted = ();

  fn ready_to_append(&mut self) -> bool {
    self.inner.ready_to_append()
  }

  fn namespace_revision(&self) -> u64 {
    self.inner.namespace_revision()
  }

  fn df_recheck_budget(&self) -> usize {
    self.budget
  }

  fn ref_conflict(&self, name: &[u8], deleted: &[&[u8]]) -> Option<crate::receive::RefConflict> {
    self.inner.ref_conflict(name, deleted)
  }

  fn judge(&mut self, command: &Command, pushed: &Pushed<'_>) -> Result<(), Declined> {
    self.inner.judge(command, pushed)
  }

  fn append(&mut self, command: &Command, accepted: ()) -> Result<Vec<Reported>, Declined> {
    self.inner.append(command, accepted)
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&Command, ())>,
  ) -> Result<Vec<Vec<Reported>>, Declined> {
    self.inner.append_atomic(accepted)
  }
}

/// Advances `deciding` by `steps` against `judge`, asserting it does not finish early and every
/// step does `<= 1` `ref_conflict` lookup.
fn step_budgeted(
  deciding: &mut crate::receive::Deciding<()>,
  judge: &mut BudgetedAtomicJudge,
  admission: &mut crate::Admission,
  steps: usize,
) {
  for _ in 0..steps {
    let before = judge.inner.ref_conflict_calls.get();
    let done = deciding.step(None, judge, admission).unwrap();
    assert!(!done);
    assert!(judge.inner.ref_conflict_calls.get() - before <= 1);
  }
}

/// Finishes `deciding` one step at a time against `judge`, returning
/// `(outcomes, max_df_per_step, final_step_df)`.
fn finish_budgeted(
  mut deciding: crate::receive::Deciding<()>,
  judge: &mut BudgetedAtomicJudge,
  admission: &mut crate::Admission,
) -> (Vec<Outcome>, usize, usize) {
  let mut max_step = 0usize;
  loop {
    let before = judge.inner.ref_conflict_calls.get();
    let done = deciding.step(None, judge, admission).unwrap();
    let delta = judge.inner.ref_conflict_calls.get() - before;
    max_step = max_step.max(delta);
    if done {
      return (deciding.received().outcomes, max_step, delta);
    }
  }
}

/// Verifies `ready_to_append() == false` defers `RecheckingDf` without burning the default
/// `df_recheck_budget` (`1`) even while multiple peer commits advance `namespace_revision` during
/// cooperative restaging; once restaging finishes, one bounded recheck pass commits cleanly.
fn assert_recheck_deferred_while_ready_to_append_restages(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut judge = RevisionAtomicJudge {
    revision: 1,
    restage_turns_left: 3,
    ..RevisionAtomicJudge::default()
  };
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 4);
  for peer_rev in 2..=4 {
    judge.revision = peer_rev;
    judge
      .existing
      .insert(format!("refs/tags/peer-{peer_rev}").into_bytes());
    step_n_bounded(&mut deciding, &mut judge, &mut admission, 1);
    assert_eq!(judge.ref_conflict_calls.get(), 2);
  }
  let (outcomes, max_step) = finish_bounded(deciding, &mut judge, &mut admission);
  assert_eq!(
    (
      outcomes,
      max_step <= 1,
      judge.ref_conflict_calls.get(),
      judge.ready_to_append_calls,
      judge.atomic_appends,
    ),
    (vec![Outcome::Ok(Vec::new()); 2], true, 4, 5, 1)
  );
}

/// Verifies a conflicting hidden peer commit landing while `ready_to_append() == false` defers
/// `RecheckingDf` until restaging finishes and then refuses without leaking the hidden ref name.
fn assert_recheck_deferred_conflict_refuses_after_restage(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/keep", b"refs/tags/secret"]);
  let mut judge = RevisionAtomicJudge {
    revision: 10,
    restage_turns_left: 2,
    ..RevisionAtomicJudge::default()
  };
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 4);
  judge.revision = 11;
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 1);
  assert_eq!(judge.ref_conflict_calls.get(), 2);
  judge.revision = 12;
  judge.existing.insert(b"refs/tags/secret/child".to_vec());
  judge.hidden.insert(b"refs/tags/secret/child".to_vec());
  step_n_bounded(&mut deciding, &mut judge, &mut admission, 1);
  assert_eq!(judge.ref_conflict_calls.get(), 2);
  let (outcomes, max_step) = finish_bounded(deciding, &mut judge, &mut admission);
  assert_eq!((max_step <= 1, judge.atomic_appends), (true, 0));
  assert_atomic_df_outcomes(
    &outcomes,
    2,
    "error: cannot lock ref 'refs/tags/secret': refname conflict\n",
  );
}

/// Verifies a judge with `df_recheck_budget() > 1` survives multiple interleaved non-conflicting
/// peer commits (with restaging turns between commits), staying `<= 1` `ref_conflict` lookup per
/// step and performing `0` lookups in the final `append_atomic` step.
fn assert_recheck_budget_survives_multiple_peer_commits(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut judge = BudgetedAtomicJudge {
    inner: RevisionAtomicJudge {
      revision: 1,
      ..RevisionAtomicJudge::default()
    },
    budget: 4,
  };
  step_budgeted(&mut deciding, &mut judge, &mut admission, 4);
  // Three consecutive peer commits: each arrives mid-RecheckingDf (after at=0) and forces a fresh
  // recheck pass once restaging finishes.
  judge.inner.existing.insert(b"refs/tags/peer1".to_vec());
  judge.inner.revision = 2;
  step_budgeted(&mut deciding, &mut judge, &mut admission, 2);
  judge.inner.existing.insert(b"refs/tags/peer2".to_vec());
  judge.inner.revision = 3;
  judge.inner.restage_turns_left = 2;
  step_budgeted(&mut deciding, &mut judge, &mut admission, 5);
  judge.inner.existing.insert(b"refs/tags/peer3".to_vec());
  judge.inner.revision = 4;
  step_budgeted(&mut deciding, &mut judge, &mut admission, 3);
  let (outcomes, max_step, final_step_df) = finish_budgeted(deciding, &mut judge, &mut admission);
  assert_eq!(
    (
      outcomes,
      max_step <= 1,
      final_step_df,
      judge.inner.ref_conflict_calls.get(),
      judge.inner.atomic_appends,
    ),
    (vec![Outcome::Ok(Vec::new()); 2], true, 0, 8, 1)
  );
}

/// Verifies exceeding `df_recheck_budget()` (for both `budget = 2` and the `budget = 0` boundary)
/// still fails closed with `ATOMIC_TRANSACTION_FAILED` and `0` `append_atomic` calls (no livelock).
fn assert_recheck_budget_exceeded_fails_closed(blob: ObjectId) {
  let (mut deciding, mut admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut judge = BudgetedAtomicJudge {
    inner: RevisionAtomicJudge {
      revision: 1,
      ..RevisionAtomicJudge::default()
    },
    budget: 2,
  };
  step_budgeted(&mut deciding, &mut judge, &mut admission, 4);
  judge.inner.revision = 2;
  step_budgeted(&mut deciding, &mut judge, &mut admission, 2);
  judge.inner.revision = 3;
  step_budgeted(&mut deciding, &mut judge, &mut admission, 3);
  judge.inner.revision = 4;
  let (outcomes, max_step, final_step_df) = finish_budgeted(deciding, &mut judge, &mut admission);
  assert_eq!(
    (
      outcomes,
      max_step <= 1,
      final_step_df,
      judge.inner.ref_conflict_calls.get(),
      judge.inner.atomic_appends,
    ),
    (
      vec![refused(ATOMIC_TRANSACTION_FAILED, None); 2],
      true,
      0,
      6,
      0
    )
  );

  let (mut zero_deciding, mut zero_admission) =
    start_atomic_deciding(blob, &[b"refs/tags/a", b"refs/tags/b"]);
  let mut zero_judge = BudgetedAtomicJudge {
    inner: RevisionAtomicJudge {
      revision: 1,
      ..RevisionAtomicJudge::default()
    },
    budget: 0,
  };
  step_budgeted(&mut zero_deciding, &mut zero_judge, &mut zero_admission, 4);
  zero_judge.inner.revision = 2;
  let (zero_outcomes, zero_max_step, zero_final_df) =
    finish_budgeted(zero_deciding, &mut zero_judge, &mut zero_admission);
  assert_eq!(
    (
      zero_outcomes,
      zero_max_step <= 1,
      zero_final_df,
      zero_judge.inner.ref_conflict_calls.get(),
      zero_judge.inner.atomic_appends,
    ),
    (
      vec![refused(ATOMIC_TRANSACTION_FAILED, None); 2],
      true,
      0,
      2,
      0
    )
  );
}

/// §4.3 & §4.17.2 (O(1) namespace-revision check + cooperative `RecheckingDf` passes):
/// do drive atomic pushes through `Deciding::step` when `namespace_revision` moves between
/// `CheckingDf` and `Appending` (non-conflicting, conflicting hidden ref, double race under the
/// default budget, restaging via `ready_to_append() == false`, multi-commit survival under a
/// derived `df_recheck_budget() > 1`, and budget exhaustion). Expect: `<= 1` `ref_conflict` lookup
/// per step and `0` lookups in `append_atomic`, restaging defers recheck without burning budget,
/// non-conflicting commits cleanly within budget, conflicting hidden ref refuses without disclosing
/// its name, and exceeding `df_recheck_budget()` fails closed with `ATOMIC_TRANSACTION_FAILED`.
#[test]
fn atomic_namespace_revision_recheck_handles_race_cleanly_and_bounds_work() {
  let blob = name_of(ObjectFormat::Sha1, Kind::Blob, b"fixture").unwrap();
  assert_recheck_non_conflicting_commits(blob);
  assert_recheck_conflicting_and_hidden_refuse(blob);
  assert_recheck_double_race_fails_closed(blob);
  assert_recheck_deferred_while_ready_to_append_restages(blob);
  assert_recheck_deferred_conflict_refuses_after_restage(blob);
  assert_recheck_budget_survives_multiple_peer_commits(blob);
  assert_recheck_budget_exceeded_fails_closed(blob);
}
