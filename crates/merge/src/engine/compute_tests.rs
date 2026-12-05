//! A-658's engine tests (A-645 "Merges computed anywhere, committed by position"; §4.16 "The verdict", "Commit"): the
//! verdict and the rebase as pure functions of the green's versions. A copy of a green rebuilt from its owner's chain
//! entries alone, as a holder's replica is, computes the owner's verdict and the owner's rebase for every work; computing
//! changes nothing and keeps no conflict; and a green that lacks a version the work is judged over refuses it, typed.

// proptest's strategy types carry `Arc` (D-8's harness exception).
#![allow(clippy::disallowed_types)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

use super::{
  ComputeRefused, Computed, Green, Increment, Judged, Judgment, Outcome, PositionRefused, Rebased,
  RebasedFile, RebasedParts,
};
use crate::chain_entry::Applied;
use crate::increment::Base;
use crate::ops_doc::{NodeOrigin, NodeRef, Op, OpKind, OpsDoc};
use crate::origin::Origin;
use crate::push::{HEAD_ATTRIBUTE, ROOT};
use crate::verdict::MergeConflictClass;

/// Shape: the files a generated work names, two at the root and two in a directory, few so works collide often.
const FILES: [&str; 4] = ["a", "b", "d/c", "d/e"];
/// Shape: the directories a generated work makes or removes: one holding files, one that starts absent.
const DIRS: [&str; 2] = ["d", "n"];
/// Shape: the attributes a generated work sets or removes.
const NAMES: [&str; 2] = ["user.x", "user.y"];
/// Shape: the modes a generated work sets.
const MODES: [u32; 2] = [0o644, 0o755];
/// Shape: the path of the hard link a generated work makes.
const LINK: &str = "h";

/// The origin every generated history starts from: the four files, their directory, and one mode.
fn origin() -> Origin {
  let mut origin = Origin::default();
  let contents: [&[u8]; 4] = [b"alpha\n", b"bravo\n", b"charlie\n", b"echo\n"];
  for (path, bytes) in FILES.iter().zip(contents) {
    origin.files.push(((*path).to_owned(), bytes.to_vec()));
  }
  origin.dirs.push(DIRS[0].to_owned());
  origin.modes.push((FILES[0].to_owned(), MODES[0]));
  origin
}

/// One edit of a generated work, its paths named by their indices into the shapes above; offsets are taken modulo the
/// file's length at the work's base.
#[derive(Clone, Debug)]
enum Edit {
  /// The file's bytes replaced whole, or the file made with them.
  Write(usize, Vec<u8>),
  /// Bytes overwritten in place from an offset, as many as fit.
  Overwrite(usize, u8, Vec<u8>),
  /// Bytes inserted at an offset.
  Insert(usize, u8, Vec<u8>),
  /// The file removed.
  Remove(usize),
  /// The file renamed to another of `FILES`, over whatever file stands there.
  Rename(usize, usize),
  /// The file's mode set.
  Mode(usize, usize),
  /// An attribute set on the file, or removed when the value is empty.
  Attribute(usize, usize, Vec<u8>),
  /// The root's head attribute set (§4.17.1 item 3).
  Head(Vec<u8>),
  /// A directory made (`true`) or removed.
  Directory(usize, bool),
  /// The hard link made to the file.
  Link(usize),
}

/// What a version holds of the paths a generated work names.
struct At {
  base: Base,
}

impl At {
  /// What `green` held at `version`.
  fn of(green: &Green, version: u64) -> At {
    At {
      base: green.base_at(version),
    }
  }

  /// The file's length, if a file stood at `path`.
  fn len(&self, path: &str) -> Option<u64> {
    self
      .base
      .files
      .iter()
      .find(|(file, _)| file == path)
      .map(|(_, len)| *len)
  }

  /// Whether a directory stood at `path`.
  fn dir(&self, path: &str) -> bool {
    self.base.dirs.iter().any(|dir| dir == path)
  }

  /// Whether anything stood at `path`: a file, a directory or a hard link.
  fn holds(&self, path: &str) -> bool {
    self.len(path).is_some()
      || self.dir(path)
      || self.base.hardlinks.iter().any(|(link, _)| link == path)
  }
}

/// An increment under construction, laid out as the deriver lays one out.
#[derive(Default)]
struct Draft {
  doc: OpsDoc,
  post: Vec<u8>,
}

impl Draft {
  fn op(&mut self, kind: OpKind, path: &str, (at, len, src): (u64, u64, u64)) {
    let path = self.doc.paths.intern(path);
    self.doc.ops.push(Op {
      kind,
      flags: 0,
      path,
      at,
      len,
      src,
    });
  }

  /// A content op adding `bytes` (from the post-state) at `at`.
  fn content(&mut self, kind: OpKind, path: &str, at: u64, bytes: &[u8]) {
    let src = self.post.len() as u64;
    self.post.extend_from_slice(bytes);
    self.op(kind, path, (at, bytes.len() as u64, src));
  }

  /// A namespace op on `path` naming `other`: a rename's source, or a link's target, the node there at the work's base
  /// in the document's node table (A-646), which is where the verdict reads a link's node; a link naming a path table
  /// entry names no node and is refused as invalid.
  fn naming(&mut self, kind: OpKind, path: &str, other: &str) {
    let other = self.doc.paths.intern(other);
    let src = if kind == OpKind::Link {
      self.doc.nodes.intern(NodeRef {
        path: other,
        origin: NodeOrigin::Base,
      })
    } else {
      other
    };
    self.op(kind, path, (0, 0, src));
  }

  /// A namespace op on `path` alone.
  fn alone(&mut self, kind: OpKind, path: &str) {
    self.op(kind, path, (0, 0, u64::MAX));
  }

  /// `name` set to `value` on `path`, or removed when `value` is empty.
  fn attribute(&mut self, path: &str, name: &str, value: &[u8]) {
    let name = self.doc.paths.intern(name);
    if value.is_empty() {
      self.op(OpKind::RemoveXattr, path, (name, 0, u64::MAX));
      return;
    }
    let src = self.post.len() as u64;
    self.post.extend_from_slice(value);
    self.op(OpKind::SetXattr, path, (name, value.len() as u64, src));
  }

  /// Sets POSIX permission bits `mode` on `path`.
  fn mode(&mut self, path: &str, mode: u32) {
    self.op(OpKind::SetMode, path, (0, u64::from(mode), u64::MAX));
  }

  /// Adds an `OpKind::Copy` from `from` at `version` to `dst`, with `REPLACE` when `replace`.
  fn copy(&mut self, dst: &str, from: &str, version: u64, replace: bool) {
    let path = self.doc.paths.intern(dst);
    let src = self.doc.paths.intern(from);
    self.doc.ops.push(Op {
      kind: OpKind::Copy,
      flags: if replace { crate::ops_doc::REPLACE } else { 0 },
      path,
      at: version,
      len: 0,
      src,
    });
  }
}

impl Edit {
  /// The paths the edit names: a work names each path once.
  fn paths(&self) -> Vec<&'static str> {
    match self {
      Edit::Write(file, _)
      | Edit::Overwrite(file, ..)
      | Edit::Insert(file, ..)
      | Edit::Remove(file)
      | Edit::Mode(file, _)
      | Edit::Attribute(file, ..) => vec![FILES[*file]],
      Edit::Rename(from, to) => vec![FILES[*from], FILES[*to]],
      Edit::Head(_) => vec![ROOT],
      Edit::Directory(dir, _) => vec![DIRS[*dir]],
      Edit::Link(file) => vec![FILES[*file], LINK],
    }
  }

  /// Lays the edit's ops into `draft` against what the base holds; an edit the base gives no meaning to is left out.
  fn emit(&self, draft: &mut Draft, at: &At) {
    match self {
      Edit::Write(file, bytes) => write(draft, at, FILES[*file], bytes),
      Edit::Overwrite(file, offset, bytes) => overwrite(draft, at, FILES[*file], (*offset, bytes)),
      Edit::Insert(file, offset, bytes) => insert(draft, at, FILES[*file], (*offset, bytes)),
      Edit::Head(value) => draft.attribute(ROOT, HEAD_ATTRIBUTE, value),
      Edit::Directory(dir, make) => directory(draft, at, DIRS[*dir], *make),
      _ => self.emit_on_a_file(draft, at),
    }
  }

  /// The edits that need a file at the base: a removal, a rename, a mode, an attribute and a link.
  fn emit_on_a_file(&self, draft: &mut Draft, at: &At) {
    let Some(file) = self.paths().first().copied() else {
      return;
    };
    if at.len(file).is_none() {
      return;
    }
    match self {
      Edit::Remove(_) => draft.alone(OpKind::Unlink, file),
      Edit::Rename(_, to) if FILES[*to] != file && !at.dir(FILES[*to]) => {
        draft.naming(OpKind::Rename, FILES[*to], file);
      }
      Edit::Mode(_, mode) => draft.op(
        OpKind::SetMode,
        file,
        (0, u64::from(MODES[*mode]), u64::MAX),
      ),
      Edit::Attribute(_, name, value) => draft.attribute(file, NAMES[*name], value),
      Edit::Link(_) if !at.holds(LINK) => draft.naming(OpKind::Link, LINK, file),
      _ => {}
    }
  }
}

/// A file's bytes replaced whole (a delete of the base's length and an insert, as the deriver composes a rewrite), or
/// the file made with them.
fn write(draft: &mut Draft, at: &At, path: &str, bytes: &[u8]) {
  match at.len(path) {
    Some(len) => {
      if len > 0 {
        draft.op(OpKind::Delete, path, (0, len, 0));
      }
      if !bytes.is_empty() {
        draft.content(OpKind::Insert, path, 0, bytes);
      }
    }
    None if !at.holds(path) => {
      draft.alone(OpKind::Create, path);
      if !bytes.is_empty() {
        draft.content(OpKind::Insert, path, 0, bytes);
      }
    }
    None => {}
  }
}

/// Bytes overwritten in place, as many as fit before the file's end.
fn overwrite(draft: &mut Draft, at: &At, path: &str, (offset, bytes): (u8, &[u8])) {
  let Some(len) = at.len(path).filter(|len| *len > 0) else {
    return;
  };
  let start = u64::from(offset) % len;
  let fits = usize::try_from(len - start)
    .unwrap_or(usize::MAX)
    .min(bytes.len());
  if fits > 0 {
    draft.content(OpKind::Overwrite, path, start, &bytes[..fits]);
  }
}

/// Bytes inserted at an offset.
fn insert(draft: &mut Draft, at: &At, path: &str, (offset, bytes): (u8, &[u8])) {
  if let Some(len) = at.len(path)
    && !bytes.is_empty()
  {
    draft.content(OpKind::Insert, path, u64::from(offset) % (len + 1), bytes);
  }
}

/// A directory made where nothing stands, or removed where one stands.
fn directory(draft: &mut Draft, at: &At, path: &str, make: bool) {
  if make && !at.holds(path) {
    draft.alone(OpKind::Mkdir, path);
  } else if !make && at.dir(path) {
    draft.alone(OpKind::Rmdir, path);
  }
}

/// The increment `id` of `edits` against `green`'s version `base`: an edit naming a path an earlier one named is left
/// out.
fn work(green: &Green, base: u64, edits: &[Edit], id: u64) -> Increment {
  let at = At::of(green, base);
  let mut draft = Draft::default();
  let mut used: BTreeSet<&str> = BTreeSet::new();
  for edit in edits {
    let paths = edit.paths();
    if paths.iter().any(|path| used.contains(path)) {
      continue;
    }
    used.extend(paths);
    edit.emit(&mut draft, &at);
  }
  increment(draft, base, id)
}

/// The increment `id` of `draft`, based at `base`.
fn increment(draft: Draft, base: u64, id: u64) -> Increment {
  let mut identity = [0u8; 32];
  identity[..8].copy_from_slice(&id.to_le_bytes());
  Increment {
    id: identity,
    base,
    doc: draft.doc,
    post_state: draft.post,
    evidence: Vec::new(),
    named: Default::default(),
  }
}

/// What a reader sees of a green: its head and the identity of its whole state (every file, directory, mode, link and
/// attribute, A-202).
fn seen(green: &mut Green) -> (u64, [u8; 32]) {
  (green.head(), green.head_identity())
}

/// Bytes from a small alphabet, so two works often write the same bytes at the same span.
fn bytes() -> impl Strategy<Value = Vec<u8>> {
  proptest::collection::vec(b'a'..b'd', 0..5)
}

fn edit() -> impl Strategy<Value = Edit> {
  (
    0..10u8,
    0..FILES.len(),
    0..FILES.len(),
    any::<u8>(),
    bytes(),
  )
    .prop_map(|(kind, file, other, offset, bytes)| match kind {
      0 => Edit::Write(file, bytes),
      1 => Edit::Overwrite(file, offset, bytes),
      2 => Edit::Insert(file, offset, bytes),
      3 => Edit::Remove(file),
      4 => Edit::Rename(file, other),
      5 => Edit::Mode(file, other % MODES.len()),
      6 => Edit::Attribute(file, other % NAMES.len(), bytes),
      7 => Edit::Head(bytes),
      8 => Edit::Directory(other % DIRS.len(), offset.is_multiple_of(2)),
      _ => Edit::Link(file),
    })
}

/// One step of a generated history: a work based `back` versions behind the head, or the work of an earlier step sent
/// again.
#[derive(Clone, Debug)]
enum Step {
  Work { back: u8, edits: Vec<Edit> },
  Again { step: u8 },
}

fn step() -> impl Strategy<Value = Step> {
  (
    0..8u8,
    0..4u8,
    proptest::collection::vec(edit(), 1..4),
    any::<u8>(),
  )
    .prop_map(|(kind, back, edits, step)| match kind {
      0 => Step::Again { step },
      _ => Step::Work { back, edits },
    })
}

/// What the generated histories met: the oracle's non-vacuity counters.
#[derive(Debug, Default)]
struct Census {
  accepted: u64,
  accepted_before: u64,
  conflicts: u64,
  behind: u64,
  rebased_behind: u64,
}

impl Census {
  /// Whether every kind was met.
  fn met(&self) -> bool {
    [
      self.accepted,
      self.accepted_before,
      self.conflicts,
      self.behind,
      self.rebased_behind,
    ]
    .iter()
    .all(|&count| count > 0)
  }
}

/// A green's owner and a copy of it that holds nothing of the owner's: rebuilt from the owner's chain entries alone
/// (`Green::apply_recorded`), as a holder's replica is.
struct Pair {
  owner: Green,
  copy: Green,
  made: Vec<Increment>,
}

impl Pair {
  fn new() -> Pair {
    Pair {
      owner: Green::with_origin(origin()),
      copy: Green::with_origin(origin()),
      made: Vec::new(),
    }
  }

  /// The increment step `n` sends: a new work, or an earlier one again.
  fn increment(&self, step: &Step, n: usize) -> Option<Increment> {
    match step {
      Step::Work { back, edits } => {
        let base = self.owner.head().saturating_sub(u64::from(*back));
        Some(work(&self.owner, base, edits, n as u64 + 1))
      }
      Step::Again { step } => self
        .made
        .get(usize::from(*step) % self.made.len().max(1))
        .cloned(),
    }
  }

  /// `inc` computed on the copy and judged on the owner, the two held equal, then committed on the owner and followed
  /// on the copy.
  fn check(&mut self, inc: &Increment, census: &mut Census) -> Result<(), TestCaseError> {
    let behind = inc.base < self.owner.head();
    census.behind += u64::from(behind);
    let before = seen(&mut self.copy);
    let computed = self.copy.compute(inc);
    prop_assert_eq!(seen(&mut self.copy), before, "computing changed the copy");
    self.same_rebase(inc, behind, census)?;
    let judged = self.owner.judge(inc);
    if let Some(held) = same_verdict(judged, &computed, census)? {
      self.commit(inc, held)?;
    }
    Ok(())
  }

  /// The copy's rebase of `inc` is the owner's.
  fn same_rebase(
    &mut self,
    inc: &Increment,
    behind: bool,
    census: &mut Census,
  ) -> Result<(), TestCaseError> {
    let rebased = self.copy.rebase(inc);
    census.rebased_behind += u64::from(behind && matches!(rebased, Rebased::Rebased { .. }));
    prop_assert_eq!(
      rebased,
      self.owner.rebase(inc),
      "the copy rebased otherwise"
    );
    Ok(())
  }

  /// The owner commits `held`, the copy applies what the owner's chain records of it, and both read alike.
  fn commit(&mut self, inc: &Increment, held: Judged) -> Result<(), TestCaseError> {
    let (version, applied) = self
      .owner
      .commit_judged(held)
      .map_err(|moved| TestCaseError::fail(format!("{moved:?}")))?;
    prop_assert_eq!(
      self.copy.apply_recorded(&mut inc.clone(), &applied),
      version
    );
    prop_assert_eq!(
      seen(&mut self.copy),
      seen(&mut self.owner),
      "the copy differs"
    );
    Ok(())
  }
}

/// The owner's judgment and the copy's computation agree; the owner's held verdict, when it accepted.
fn same_verdict(
  judged: Judgment,
  computed: &Result<Computed, ComputeRefused>,
  census: &mut Census,
) -> Result<Option<Judged>, TestCaseError> {
  let computed = computed
    .as_ref()
    .map_err(|refused| TestCaseError::fail(format!("the copy refused: {refused:?}")))?;
  match judged {
    Judgment::Accepted(held) => same_accept(held, computed, census).map(Some),
    Judgment::AcceptedBefore { version } => {
      census.accepted_before += 1;
      same_answer(computed.accepted_before(), Some(version)).map(|()| None)
    }
    Judgment::Conflict { windows } => {
      census.conflicts += 1;
      same_answer(computed.windows(), Some(windows.as_slice())).map(|()| None)
    }
    Judgment::BaseUnavailable { base, floor } => Err(TestCaseError::fail(format!(
      "the owner refused base {base} below {floor}"
    ))),
    Judgment::CopyRefused { path, case } => Err(TestCaseError::fail(format!(
      "the owner refused the copy to {path}: {case:?}"
    ))),
    Judgment::ContentUnread { identity } => Err(TestCaseError::fail(format!(
      "the owner refused an unread run of {identity:?}"
    ))),
  }
}

/// The copy's answer is the owner's.
fn same_answer<T: PartialEq + core::fmt::Debug>(copy: T, owner: T) -> Result<(), TestCaseError> {
  prop_assert_eq!(copy, owner, "the copy computed another answer");
  Ok(())
}

/// An accepting judgment and the computation agree on the head and on what the chain records.
fn same_accept(
  held: Judged,
  computed: &Computed,
  census: &mut Census,
) -> Result<Judged, TestCaseError> {
  census.accepted += 1;
  same_answer(
    (computed.at(), computed.applied()),
    (held.at(), Some(held.applied())),
  )?;
  Ok(held)
}

/// Runs `steps` on an owner and its copy: before every verdict the copy computes it, and after every commit the copy
/// follows the owner's chain entry.
fn the_copy_computes_the_owners_verdict(
  steps: &[Step],
  census: &mut Census,
) -> Result<(), TestCaseError> {
  let mut pair = Pair::new();
  for (n, step) in steps.iter().enumerate() {
    let Some(inc) = pair.increment(step, n) else {
      continue;
    };
    pair.check(&inc, census)?;
    pair.made.push(inc);
  }
  Ok(())
}

/// A-658 (the verdict and the rebase pure over immutable versions, computed anywhere). Do: run generated histories of
/// works (files written whole, overwritten, inserted into, removed and renamed; modes, attributes and the root's head
/// set; a directory made or removed; a hard link made), based at the head or behind it, some sent again, on an owner and
/// on a copy rebuilt from the owner's chain entries alone. Expect: before every verdict the copy's computation equals
/// the owner's judgment (the head, what the chain records, the conflict windows, a version accepted before) and the
/// copy's rebase the owner's; computing leaves the copy as it was; after every commit both read the same state; the
/// census shows accepts, works sent again, conflicts, works behind the head and rebases of them were met.
#[test]
fn a_verdict_computed_on_a_copy_of_the_chain_is_the_owners_over_every_history() {
  let census = RefCell::new(Census::default());
  let mut runner = TestRunner::new(slates_test_seeds::unseeded(Config {
    cases: slates_test_seeds::cases(256),
    ..Config::default()
  }));
  let result = runner.run(&proptest::collection::vec(step(), 1..32), |steps| {
    the_copy_computes_the_owners_verdict(&steps, &mut census.borrow_mut())
  });
  if let Err(failure) = result {
    panic!("{failure}");
  }
  let census = census.into_inner();
  eprintln!("A-658 computed-on-a-copy census: {census:?}");
  assert!(census.met(), "a kind of answer never met: {census:?}");
}

/// Submits `edits` at the head, accepted: the version made.
fn landed(green: &mut Green, edits: &[Edit], id: u64) -> u64 {
  let inc = work(green, green.head(), edits, id);
  match green.submit(&inc) {
    Outcome::Accepted { version } | Outcome::Identical { version } => version,
    other => panic!("not accepted: {other:?}"),
  }
}

/// A green at version 1, `a` written whole there, that keeps every conflict in its cache.
fn caching_green() -> Green {
  let mut green = Green::with_origin(origin());
  green.set_rejected_budget(usize::MAX);
  landed(&mut green, &[Edit::Write(0, b"one".to_vec())], 1);
  green
}

/// Work 3 of [`caching_green`]: based before `a` was written whole, it writes `a` whole too.
fn conflicting(green: &Green) -> Increment {
  work(green, 0, &[Edit::Write(0, b"three".to_vec())], 3)
}

/// A-658 (computing applies nothing). Do: compute, twice, a work that accepts, then a work that conflicts, on a green
/// that keeps conflicts in its cache. Expect: the accepting work is computed at the head with the same record both
/// times; the conflicting one answers its windows; the green reads as before and its cache holds nothing.
#[test]
fn computing_changes_nothing_and_keeps_no_conflict() {
  let mut green = caching_green();
  let before = seen(&mut green);
  let accepting = work(&green, 1, &[Edit::Write(1, b"two".to_vec())], 2);
  let first = green.compute(&accepting).expect("computed");
  let again = green.compute(&accepting).expect("computed");
  assert_eq!((first.at(), first.applied()), (1, again.applied()));
  assert!(first.applied().is_some_and(|applied| !applied.is_empty()));
  let conflict = green.compute(&conflicting(&green)).expect("computed");
  assert!(
    conflict
      .windows()
      .is_some_and(|windows| !windows.is_empty())
  );
  assert_eq!(
    (seen(&mut green), green.rejected_cache()),
    (before, (0, 0, 0))
  );
}

/// A-658 (the owner keeps what it answers). Do: judge, as the owner, the conflicting work of
/// [`computing_changes_nothing_and_keeps_no_conflict`]. Expect: the windows computed for it, kept in the owner's cache.
#[test]
fn the_owners_judgment_keeps_the_conflict_it_answers() {
  let mut green = caching_green();
  let computed = green.compute(&conflicting(&green)).expect("computed");
  let Judgment::Conflict { windows } = green.judge(&conflicting(&green)) else {
    panic!("not a conflict");
  };
  assert_eq!(Some(windows.as_slice()), computed.windows());
  assert_eq!(green.rejected_cache().0, 1);
}

/// An owner at version 2 (`a`, then `b`, written whole) and a copy of it at version 1.
fn owner_and_copy() -> (Green, Green) {
  let mut owner = Green::with_origin(origin());
  let mut copy = Green::with_origin(origin());
  landed(&mut owner, &[Edit::Write(0, b"one".to_vec())], 1);
  landed(&mut copy, &[Edit::Write(0, b"one".to_vec())], 1);
  landed(&mut owner, &[Edit::Write(1, b"two".to_vec())], 2);
  (owner, copy)
}

/// A-658 (typed refusals: a copy behind the work). Do: compute and rebase, on a copy at version 1, a work based at the
/// owner's version 2. Expect: the computation refused `BaseAhead` naming the copy's head, and the rebase answered so,
/// never a rebase onto an older version.
#[test]
fn a_copy_behind_the_works_base_refuses_it_typed() {
  let (owner, copy) = owner_and_copy();
  let ahead = work(&owner, 2, &[Edit::Write(2, b"three".to_vec())], 3);
  let refused = ComputeRefused::BaseAhead { base: 2, head: 1 };
  assert_eq!(
    copy.compute(&ahead).map(|computed| computed.at()),
    Err(refused)
  );
  assert_eq!(copy.rebase(&ahead), Rebased::BaseAhead { base: 2, head: 1 });
}

/// A-658 (typed refusals: a base below a checkpoint). Do: compute, on a green restored from the owner's checkpoint at
/// version 2, a work based at version 1. Expect: refused `BaseUnavailable` naming the restored green's floor.
#[test]
fn a_green_restored_past_the_works_base_refuses_it_typed() {
  let (owner, _) = owner_and_copy();
  let checkpoint = owner.checkpoint(2).expect("a checkpoint at the head");
  let restored = Green::restore(origin(), &checkpoint);
  let behind = work(&owner, 1, &[Edit::Write(2, b"four".to_vec())], 4);
  let unavailable = ComputeRefused::BaseUnavailable { base: 1, floor: 2 };
  assert_eq!(
    restored.compute(&behind).map(|computed| computed.at()),
    Err(unavailable)
  );
}

/// A-658 (the owner refuses a base it never made). Do: judge, submit and rebase, on the owner at version 1, a work
/// based at version 5. Expect: each answers the base unknown (`BaseUnavailable`; `BaseAhead` for the rebase), never a
/// verdict judged as if the work were based at the head; the green reads as before.
#[test]
fn the_owner_answers_a_base_past_its_head_unknown() {
  let mut green = caching_green();
  let before = seen(&mut green);
  let ahead = Increment {
    base: 5,
    ..work(&green, 1, &[Edit::Write(1, b"two".to_vec())], 5)
  };
  let unknown = |judgment: Judgment| matches!(judgment, Judgment::BaseUnavailable { base: 5, .. });
  assert!(unknown(green.judge(&ahead)), "judged a base past the head");
  assert!(matches!(
    green.submit(&ahead),
    Outcome::BaseUnavailable { base: 5, .. }
  ));
  assert_eq!(
    green.rebase(&ahead),
    Rebased::BaseAhead { base: 5, head: 1 }
  );
  assert_eq!(seen(&mut green), before);
}

/// One event of a generated concurrent history (A-658).
#[derive(Clone, Debug)]
enum Event {
  /// A work based `back` versions behind the owner's head, computed on the copy once the copy has followed the owner to
  /// its base and up to `lead` versions further; held until a commit takes it.
  Compute {
    back: u8,
    lead: u8,
    edits: Vec<Edit>,
  },
  /// The work of an earlier event computed on the copy again and held: a work sent again.
  Again { which: u8 },
  /// A work submitted to the serial green and to the owner at once, moving both heads under what is held.
  Land { back: u8, edits: Vec<Edit> },
  /// A held computation committed: by position on the owner, as a submit judges it on the serial green.
  Commit { which: u8 },
}

fn event() -> impl Strategy<Value = Event> {
  (
    0..10u8,
    0..4u8,
    0..4u8,
    proptest::collection::vec(edit(), 1..4),
    any::<u8>(),
  )
    .prop_map(|(kind, back, lead, edits, which)| match kind {
      0..=2 => Event::Compute { back, lead, edits },
      3 => Event::Again { which },
      4..=6 => Event::Land { back, edits },
      _ => Event::Commit { which },
    })
}

/// The kind of an answer, for the census.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
  Accepted,
  Before,
  Conflict,
  Unknown,
}

/// `computed` as the owner takes it from a holder (A-658 part 3a): sent in its wire form and read back by `owner`
/// against `inc`, wherever the owner's head stands now; the form read back writes the same bytes again.
fn carried(owner: &Green, inc: &Increment, computed: &Computed) -> Result<Computed, TestCaseError> {
  let wire = computed.encode(inc);
  let carried = owner
    .computed_from(inc, &wire)
    .map_err(|refused| TestCaseError::fail(format!("the owner could not read it: {refused:?}")))?;
  prop_assert_eq!(
    carried.encode(inc),
    wire,
    "the wire form read back writes otherwise"
  );
  Ok(carried)
}

/// The kind of a computed verdict.
fn computed_answer(computed: &Computed) -> Answer {
  match (computed.accepted_before(), computed.windows()) {
    (Some(_), _) => Answer::Before,
    (None, Some(_)) => Answer::Conflict,
    (None, None) => Answer::Accepted,
  }
}

/// The kind of a judgment.
fn judged_answer(judgment: &Judgment) -> Answer {
  match judgment {
    Judgment::Accepted(_) => Answer::Accepted,
    Judgment::AcceptedBefore { .. } => Answer::Before,
    Judgment::Conflict { .. } => Answer::Conflict,
    Judgment::BaseUnavailable { .. }
    | Judgment::CopyRefused { .. }
    | Judgment::ContentUnread { .. } => Answer::Unknown,
  }
}

/// What the concurrent histories met: the oracle's non-vacuity counters (A-658).
#[derive(Debug, Default)]
struct Moves {
  /// Commits at the head their verdict was computed against.
  at_position: u64,
  /// Commits after the green moved since.
  moved: u64,
  /// Moved commits that judged units again: the increment since met the work.
  increments: u64,
  /// Moved commits that judged nothing again: the increment since met nothing the work read.
  untouched: u64,
  accepted: u64,
  conflicts: u64,
  before: u64,
  /// Commits answered another kind than computed (an identical span changed since, a conflict met since).
  flipped: u64,
}

impl Moves {
  /// Counts one commit: whether the green moved since its verdict was computed, the units it judged again, and the
  /// kinds of answer computed and committed.
  fn count(&mut self, moved: bool, again: u64, (computed, judged): (Answer, Answer)) {
    let counter = match (moved, again) {
      (false, _) => &mut self.at_position,
      (true, 0) => &mut self.untouched,
      (true, _) => &mut self.increments,
    };
    *counter += 1;
    self.moved += u64::from(moved);
    self.flipped += u64::from(computed != judged);
    self.count_answer(judged);
  }

  fn count_answer(&mut self, judged: Answer) {
    match judged {
      Answer::Accepted => self.accepted += 1,
      Answer::Before => self.before += 1,
      Answer::Conflict => self.conflicts += 1,
      Answer::Unknown => {}
    }
  }

  /// Whether every kind the oracle must meet was met.
  fn met(&self) -> bool {
    [
      self.at_position,
      self.moved,
      self.increments,
      self.untouched,
      self.accepted,
      self.conflicts,
      self.before,
      self.flipped,
    ]
    .iter()
    .all(|&count| count > 0)
  }
}

/// Three greens over one origin: one judging every work serially at its head, the owner committing by position the
/// verdicts its copy computed, and the copy, rebuilt from the owner's chain entries alone and lagging behind it.
struct Concurrent {
  serial: Green,
  owner: Green,
  copy: Green,
  /// The owner's chain entries: version `v`'s at `v - 1`.
  chain: Vec<(Increment, Vec<Applied>)>,
  /// The verdicts computed and not yet committed, each with its work.
  held: Vec<(Increment, Computed)>,
  made: Vec<Increment>,
}

impl Concurrent {
  fn new() -> Concurrent {
    let caching = || {
      let mut green = Green::with_origin(origin());
      green.set_rejected_budget(usize::MAX);
      green
    };
    Concurrent {
      serial: caching(),
      owner: caching(),
      copy: Green::with_origin(origin()),
      chain: Vec::new(),
      held: Vec::new(),
      made: Vec::new(),
    }
  }

  /// Runs event `n`.
  fn run(&mut self, n: usize, event: &Event, moves: &mut Moves) -> Result<(), TestCaseError> {
    let id = n as u64 + 1;
    match event {
      Event::Compute { back, lead, edits } => {
        let base = self.owner.head().saturating_sub(u64::from(*back));
        self.compute(work(&self.owner, base, edits, id), *lead)
      }
      Event::Again { which } => {
        let earlier = self
          .made
          .get(usize::from(*which) % self.made.len().max(1))
          .cloned();
        earlier.map_or(Ok(()), |inc| self.compute(inc, 0))
      }
      Event::Land { back, edits } => {
        let base = self.owner.head().saturating_sub(u64::from(*back));
        self.land(work(&self.owner, base, edits, id))
      }
      Event::Commit { which } => self.commit(*which, moves),
    }
  }

  /// The copy brought to `target` by the owner's chain entries, one version at a time, as a holder follows its owner.
  fn follow(&mut self, target: u64) -> Result<(), TestCaseError> {
    while self.copy.head() < target {
      let next = usize::try_from(self.copy.head()).unwrap_or(usize::MAX);
      let Some((inc, applied)) = self.chain.get(next) else {
        return Err(TestCaseError::fail(
          "the chain ends before the owner's head",
        ));
      };
      let version = self.copy.apply_recorded(&mut inc.clone(), applied);
      prop_assert_eq!(
        version,
        self.copy.head(),
        "the copy followed to another version"
      );
    }
    Ok(())
  }

  /// `inc` computed on the copy, brought first to the work's base and up to `lead` versions further, and held.
  fn compute(&mut self, inc: Increment, lead: u8) -> Result<(), TestCaseError> {
    let target = self
      .copy
      .head()
      .max(inc.base)
      .saturating_add(u64::from(lead))
      .min(self.owner.head());
    self.follow(target)?;
    let computed = self
      .copy
      .compute(&inc)
      .map_err(|refused| TestCaseError::fail(format!("the copy refused: {refused:?}")))?;
    self.made.push(inc.clone());
    self.held.push((inc, computed));
    Ok(())
  }

  /// `inc` submitted to the serial green and to the owner, answered alike, and the owner's version kept in its chain.
  fn land(&mut self, inc: Increment) -> Result<(), TestCaseError> {
    let serial = self.serial.submit_resolved(&inc);
    let owner = self.owner.submit_resolved(&inc);
    prop_assert_eq!(&serial, &owner, "a submit answered otherwise");
    if let (Outcome::Accepted { .. } | Outcome::Identical { .. }, Some(applied)) = owner {
      self.chain.push((inc.clone(), applied));
    }
    self.made.push(inc);
    Ok(())
  }

  /// A held verdict committed: by position on the owner, serially on the serial green, both answers held equal and
  /// both accepted verdicts committed.
  fn commit(&mut self, which: u8, moves: &mut Moves) -> Result<(), TestCaseError> {
    if self.held.is_empty() {
      return Ok(());
    }
    let (inc, computed) = self.held.remove(usize::from(which) % self.held.len());
    let moved = computed.at() < self.owner.head();
    let (again, answer) = (self.owner.judged_again(), computed_answer(&computed));
    let carried = carried(&self.owner, &inc, &computed)?;
    let by_position = self
      .owner
      .judge_computed(&inc, carried)
      .map_err(|refused| TestCaseError::fail(format!("the owner refused: {refused:?}")))?;
    let serially = self.serial.judge(&inc);
    let answers = (answer, judged_answer(&serially));
    moves.count(moved, self.owner.judged_again() - again, answers);
    if let Some(held) = same_judgment(serially, by_position)? {
      self.commit_both(&inc, held)?;
    }
    Ok(())
  }

  /// Commits both held verdicts, each at its green's head, and keeps the owner's version in its chain.
  fn commit_both(
    &mut self,
    inc: &Increment,
    (serial, owner): (Judged, Judged),
  ) -> Result<(), TestCaseError> {
    let fail = |moved| TestCaseError::fail(format!("{moved:?}"));
    let serial = self.serial.commit_judged(serial).map_err(fail)?;
    let owner = self.owner.commit_judged(owner).map_err(fail)?;
    prop_assert_eq!(&serial, &owner, "committed otherwise");
    self.chain.push((inc.clone(), owner.1));
    Ok(())
  }
}

/// The serial judgment and the judgment by position agree; both held verdicts, when they accept.
fn same_judgment(
  serially: Judgment,
  by_position: Judgment,
) -> Result<Option<(Judged, Judged)>, TestCaseError> {
  match (serially, by_position) {
    (Judgment::Accepted(serial), Judgment::Accepted(owner)) => {
      same_answer(
        (serial.at(), serial.applied()),
        (owner.at(), owner.applied()),
      )?;
      Ok(Some((serial, owner)))
    }
    (Judgment::AcceptedBefore { version }, Judgment::AcceptedBefore { version: again }) => {
      same_answer(version, again).map(|()| None)
    }
    (Judgment::Conflict { windows }, Judgment::Conflict { windows: again }) => {
      same_answer(windows, again).map(|()| None)
    }
    (serially, by_position) => Err(TestCaseError::fail(format!(
      "serially {serially:?}, by position {by_position:?}"
    ))),
  }
}

/// Runs `events` on [`Concurrent`]'s three greens: after every event the serial green and the owner read the same.
fn committed_by_position_is_serial(
  events: &[Event],
  moves: &mut Moves,
) -> Result<(), TestCaseError> {
  let mut greens = Concurrent::new();
  for (n, event) in events.iter().enumerate() {
    greens.run(n, event, moves)?;
    prop_assert_eq!(
      seen(&mut greens.serial),
      seen(&mut greens.owner),
      "event {}: {:?}",
      n,
      event
    );
  }
  Ok(())
}

/// A-658 (committed by position; A-645 "Merges computed anywhere, committed by position"). Do: run generated concurrent
/// histories on three greens: one judging every work serially at its head as a submit does, an owner taking by
/// position the verdicts a copy computed, and the copy, rebuilt from the owner's chain entries alone and lagging behind
/// it. A work is computed on the copy at some head and held; other works land on both greens or commit meanwhile; held
/// verdicts commit in any order; works are sent again. Expect: every verdict taken by position equals the serial verdict
/// at the same head (the version and what the chain records, the windows, a version accepted before), both greens
/// read the same after every event, and the census shows commits at their position and after the green moved, moved
/// commits that judged the increment since again and ones that judged nothing again, accepts, conflicts, works sent
/// again, and commits answered another kind than computed.
#[test]
fn a_verdict_committed_by_position_is_the_serial_verdict_over_every_concurrent_history() {
  let moves = RefCell::new(Moves::default());
  let mut runner = TestRunner::new(slates_test_seeds::unseeded(Config {
    cases: slates_test_seeds::cases(256),
    ..Config::default()
  }));
  let result = runner.run(&proptest::collection::vec(event(), 1..48), |events| {
    committed_by_position_is_serial(&events, &mut moves.borrow_mut())
  });
  if let Err(failure) = result {
    panic!("{failure}");
  }
  let moves = moves.into_inner();
  eprintln!("A-658 committed-by-position census: {moves:?}");
  assert!(moves.met(), "a kind of commit never met: {moves:?}");
}

/// Shape: the versions that overwrite the hot file before the work is computed, each 8 bytes further on.
const HOT_VERSIONS: u64 = 50;
/// Shape: the files the work edits beside the hot file, each a unit of its own.
const COLD_FILES: usize = 100;

/// An overwrite of each `(path, at, bytes)`, as increment `id` based at `base`.
fn overwrites(base: u64, id: u64, edits: &[(String, u64, &[u8])]) -> Increment {
  let mut draft = Draft::default();
  for (path, at, bytes) in edits {
    draft.content(OpKind::Overwrite, path, *at, bytes);
  }
  increment(draft, base, id)
}

/// A green holding a 4 KiB `hot` file, `COLD_FILES` small ones and `other`, then `HOT_VERSIONS` versions, each an
/// overwrite of the next 8 bytes of `hot`.
fn hot_green() -> Green {
  let mut origin = Origin::default();
  origin.files.push(("hot".to_owned(), vec![b'.'; 4096]));
  origin.files.push(("other".to_owned(), b"other".to_vec()));
  for cold in 0..COLD_FILES {
    origin.files.push((format!("c{cold:03}"), b"cold".to_vec()));
  }
  let mut green = Green::with_origin(origin);
  for version in 1..=HOT_VERSIONS {
    let edit = [("hot".to_owned(), (version - 1) * 8, &b"hothotho"[..])];
    let landed = green.submit(&overwrites(version - 1, version, &edit));
    assert_eq!(landed, Outcome::Accepted { version });
  }
  green
}

/// A-658 (a moved green judges again only the increment since, never the whole work: the counter). Do: compute, on a
/// copy at version 50, a work based at version 0 that overwrites the hot file (changed at each of versions 1 to 50)
/// and the 100 cold files; land version 51 on the owner, an overwrite of the hot file and of `other`; hand the owner
/// the computed verdict. Expect: one unit of the work's 102 judged again (the hot file's) through one delta (version
/// 51's), where the serial verdict at version 51 maps the hot file through all 51; both accept, recording the same.
#[test]
fn a_moved_green_judges_again_only_the_increment_since_the_position() {
  let (copy, mut owner, mut serial) = (hot_green(), hot_green(), hot_green());
  let mut edits = vec![("hot".to_owned(), 1000, &b"workwork"[..])];
  edits.extend((0..COLD_FILES).map(|cold| (format!("c{cold:03}"), 0, &b"WARM"[..])));
  let job = overwrites(0, 1000, &edits);
  let computed = copy.compute(&job).expect("computed at version 50");
  assert_eq!(computed.at(), HOT_VERSIONS);
  let moving = [
    ("hot".to_owned(), 2000, &b"newnewne"[..]),
    ("other".to_owned(), 0, &b"OTHER"[..]),
  ];
  for green in [&mut owner, &mut serial] {
    let landed = green.submit(&overwrites(HOT_VERSIONS, 1001, &moving));
    assert_eq!(
      landed,
      Outcome::Accepted {
        version: HOT_VERSIONS + 1
      }
    );
  }
  let counted = |green: &Green| (green.judged_again(), green.deltas_visited());
  let before = counted(&owner);
  let by_position = owner
    .judge_computed(&job, computed)
    .expect("taken by position");
  let after = counted(&owner);
  assert_eq!(
    (after.0 - before.0, after.1 - before.1),
    (1, 1),
    "judged again"
  );
  let serial_before = serial.deltas_visited();
  let serially = serial.judge(&job);
  assert_eq!(serial.deltas_visited() - serial_before, HOT_VERSIONS + 1);
  let both = same_judgment(serially, by_position).expect("the same verdict");
  assert!(both.is_some_and(|(held, _)| held.applied().len() == COLD_FILES + 1));
}

/// A-658 part 3b, A-697 part c (the owner commits a verdict a holder computed, through its wire form). Do: compute, on a
/// copy at version 50, the work of the test above; land version 51 on the owner and on a serial green; hand the owner the
/// verdict through its wire form (`encode`, `computed_from`) to `submit_computed`, and submit the work serially; hand
/// the owner the same verdict again. Expect: both accepted as version 52, recording the same, and reading alike; the
/// second answered version 52 from the owner's record, nothing committed.
#[test]
fn a_verdict_computed_on_a_copy_commits_through_its_wire_form_as_the_serial_submit() {
  let (copy, mut owner, mut serial) = (hot_green(), hot_green(), hot_green());
  let mut edits = vec![("hot".to_owned(), 1000, &b"workwork"[..])];
  edits.extend((0..COLD_FILES).map(|cold| (format!("c{cold:03}"), 0, &b"WARM"[..])));
  let job = overwrites(0, 1000, &edits);
  let form = copy
    .compute(&job)
    .expect("computed at version 50")
    .encode(&job);
  let moving = [("hot".to_owned(), 2000, &b"newnewne"[..])];
  for green in [&mut owner, &mut serial] {
    let landed = green.submit(&overwrites(HOT_VERSIONS, 1001, &moving));
    assert_eq!(
      landed,
      Outcome::Accepted {
        version: HOT_VERSIONS + 1
      }
    );
  }
  let computed = owner.computed_from(&job, &form).expect("read back");
  let by_position = owner
    .submit_computed(&job, computed)
    .expect("taken by position");
  let serially = serial.submit_resolved(&job);
  assert_eq!(
    by_position.0,
    Outcome::Accepted {
      version: HOT_VERSIONS + 2
    }
  );
  assert_eq!(
    by_position, serially,
    "the same outcome and the same record"
  );
  assert_eq!(seen(&mut owner), seen(&mut serial), "the greens read alike");
  let again = owner.computed_from(&job, &form).expect("read back again");
  let before = seen(&mut owner);
  assert_eq!(
    owner.submit_computed(&job, again),
    Ok((
      Outcome::Accepted {
        version: HOT_VERSIONS + 2
      },
      None
    ))
  );
  assert_eq!(seen(&mut owner), before, "nothing committed again");
}

/// A-658 (the owner's typed refusals). Do: hand the owner, at version 1, a verdict computed for another increment, one
/// computed on a green at version 2, and one from a green that had accepted, as version 2, an increment the owner
/// never accepted. Expect: `OtherWork`; `Ahead` naming both heads; `NotRecorded` naming the version; the owner reads
/// as before each time.
#[test]
fn the_owner_refuses_a_verdict_it_cannot_take_typed() {
  let mut owner = caching_green();
  let before = seen(&mut owner);
  let one = work(&owner, 1, &[Edit::Write(1, b"x".to_vec())], 7);
  let another = work(&owner, 1, &[Edit::Write(1, b"y".to_vec())], 8);
  let computed = owner.compute(&one).expect("computed");
  let taken = owner.judge_computed(&another, computed).map(|_| ());
  assert_eq!(taken, Err(PositionRefused::OtherWork));
  let (at_two, _) = owner_and_copy();
  let ahead = at_two.compute(&one).expect("computed at version 2");
  let taken = owner.judge_computed(&one, ahead).map(|_| ());
  assert_eq!(taken, Err(PositionRefused::Ahead { at: 2, head: 1 }));
  assert_eq!(seen(&mut owner), before);
}

/// A-658 (a copy of another green). Do: compute, on a green that accepted increment 2 as its version 2, increment 2
/// again, and hand it to a green at version 2 that never accepted it. Expect: `NotRecorded` naming version 2; the green
/// reads as before.
#[test]
fn a_verdict_from_a_copy_of_another_green_is_refused_typed() {
  let (at_two, _) = owner_and_copy();
  let mut stranger = Green::with_origin(origin());
  landed(&mut stranger, &[Edit::Write(0, b"one".to_vec())], 1);
  let second = work(&stranger, 1, &[Edit::Write(1, b"two".to_vec())], 2);
  landed(&mut stranger, &[Edit::Write(2, b"nine".to_vec())], 9);
  let before = seen(&mut stranger);
  let claimed = at_two.compute(&second).expect("answered");
  assert_eq!(claimed.accepted_before(), Some(2));
  let taken = stranger.judge_computed(&second, claimed).map(|_| ());
  assert_eq!(taken, Err(PositionRefused::NotRecorded { version: 2 }));
  assert_eq!(seen(&mut stranger), before);
}

/// An owner and a serial green at version 1, which links `LINK` to `a`.
fn linked_pair() -> (Green, Green) {
  let (mut owner, mut serial) = (Green::with_origin(origin()), Green::with_origin(origin()));
  landed(&mut owner, &[Edit::Link(0)], 1);
  landed(&mut serial, &[Edit::Link(0)], 1);
  (owner, serial)
}

/// Removes the hard link `LINK` at `green`'s head, as increment `id`: the version made.
fn link_removed(green: &mut Green, id: u64) -> u64 {
  let mut draft = Draft::default();
  draft.alone(OpKind::Unlink, LINK);
  match green.submit(&increment(draft, green.head(), id)) {
    Outcome::Accepted { version } | Outcome::Identical { version } => version,
    other => panic!("not accepted: {other:?}"),
  }
}

/// The serial green's verdict of `inc` at its head, its kind and each window's path and class, once the owner has taken
/// `computed` by position as the same verdict and judged at least one unit again.
fn taken_as_serial(
  (owner, serial): (&mut Green, &mut Green),
  inc: &Increment,
  computed: Computed,
) -> (Answer, Vec<(String, MergeConflictClass)>) {
  let again = owner.judged_again();
  let by_position = owner
    .judge_computed(inc, computed)
    .expect("taken by position");
  assert!(owner.judged_again() > again, "no unit judged again");
  let serially = serial.judge(inc);
  let answer = judged_answer(&serially);
  let classes = match &serially {
    Judgment::Conflict { windows } => windows
      .iter()
      .map(|window| (window.path.clone(), window.class))
      .collect(),
    _ => Vec::new(),
  };
  same_judgment(serially, by_position).expect("the serial verdict");
  (answer, classes)
}

/// A-658 with A-670 (a link made after the position meets a removal): a removal reads the links naming its file, and a
/// link's change is recorded at the link's name, never at the file's. Do: compute, on a copy at version 0, a work based
/// there that removes `a`; land, on the owner and the serial green, version 1 linking `h` to `a`; hand the owner the
/// computed verdict. Expect: the copy accepted the removal; the owner refuses it as the serial green does, delete
/// against modify at `a`, a link made after the work's base keeping the node; the unit judged again.
#[test]
fn a_link_made_after_the_position_meets_the_removal_of_its_file() {
  let copy = Green::with_origin(origin());
  let removing = work(&copy, 0, &[Edit::Remove(0)], 2);
  let computed = copy.compute(&removing).expect("computed at version 0");
  assert_eq!(computed_answer(&computed), Answer::Accepted);
  let (mut owner, mut serial) = linked_pair();
  let refused = (FILES[0].to_owned(), MergeConflictClass::DeleteModify);
  assert_eq!(
    taken_as_serial((&mut owner, &mut serial), &removing, computed),
    (Answer::Conflict, vec![refused])
  );
}

/// A-658 with A-670 (a link made after the position meets a replacement): a rename over a file reads the links naming
/// the file it replaces. Do: compute, on a copy at version 0, a work based there that renames `b` over `a`; land, on
/// the owner and the serial green, version 1 linking `h` to `a`; hand the owner the computed verdict. Expect: the copy
/// accepted the rename; the owner refuses it as the serial green does, rename against rename at `a`.
#[test]
fn a_link_made_after_the_position_meets_a_rename_over_its_file() {
  let copy = Green::with_origin(origin());
  let replacing = work(&copy, 0, &[Edit::Rename(1, 0)], 3);
  let computed = copy.compute(&replacing).expect("computed at version 0");
  assert_eq!(computed_answer(&computed), Answer::Accepted);
  let (mut owner, mut serial) = linked_pair();
  let refused = (FILES[0].to_owned(), MergeConflictClass::RenameRename);
  assert_eq!(
    taken_as_serial((&mut owner, &mut serial), &replacing, computed),
    (Answer::Conflict, vec![refused])
  );
}

/// A-658 with A-670 (a link removed after the position meets a removal of the file it named): the links naming a file
/// at the earlier head count as well as those at the later. Do: compute, on a copy at version 1 (`h` linked to `a`), a
/// work based at version 0 that removes `a`; land, on the owner and the serial green, version 2 removing `h`; hand the
/// owner the computed verdict. Expect: the copy refused the removal, the link made after its base; the owner accepts
/// it as the serial green does, no link naming `a` any longer.
#[test]
fn a_link_removed_after_the_position_meets_the_removal_of_the_file_it_named() {
  let (copy, _) = linked_pair();
  let removing = work(&copy, 0, &[Edit::Remove(0)], 3);
  let computed = copy.compute(&removing).expect("computed at version 1");
  assert_eq!(computed_answer(&computed), Answer::Conflict);
  let (mut owner, mut serial) = linked_pair();
  for green in [&mut owner, &mut serial] {
    assert_eq!(link_removed(green, 2), 2);
  }
  assert_eq!(
    taken_as_serial((&mut owner, &mut serial), &removing, computed),
    (Answer::Accepted, Vec::new())
  );
}

/// A-658 with A-669 (the writes a node takes to a link, and what they fit): an edit declared at a link edits the file
/// whose node the work hands on to the link, which the links naming the files the work removes decide. Do: compute, on
/// a copy at version 1 (`h` linked to `a`), a work based there that writes two bytes at `h`, as the deriver declares
/// writes to a removed file at its base link, and removes `a`; land, on the owner and the serial green, version 2
/// removing `h`; hand the owner the computed verdict. Expect: the copy accepted it, the node and the writes handed on to
/// `h`; the owner refuses it as the serial green does: the writes fit no file at `h` (`TypeChanged`) and the file they
/// edit at `h` is gone (delete against modify), in that order.
#[test]
fn a_link_removed_after_the_position_meets_the_fit_of_the_writes_handed_to_it() {
  let (copy, _) = linked_pair();
  let mut draft = Draft::default();
  draft.content(OpKind::Overwrite, LINK, 0, b"AL");
  draft.alone(OpKind::Unlink, FILES[0]);
  let handing = increment(draft, 1, 3);
  let computed = copy.compute(&handing).expect("computed at version 1");
  assert_eq!(computed_answer(&computed), Answer::Accepted);
  let (mut owner, mut serial) = linked_pair();
  for green in [&mut owner, &mut serial] {
    assert_eq!(link_removed(green, 2), 2);
  }
  let unfit = (LINK.to_owned(), MergeConflictClass::TypeChanged);
  let gone = (LINK.to_owned(), MergeConflictClass::DeleteModify);
  assert_eq!(
    taken_as_serial((&mut owner, &mut serial), &handing, computed),
    (Answer::Conflict, vec![unfit, gone])
  );
}

/// The units `inc`'s decision reaches on `green`, each its windows and its count of effects, and the steps it took: whole,
/// or a unit a step where `sliced`.
fn decided_units(
  green: &Green,
  inc: &Increment,
  sliced: bool,
) -> (Vec<(Vec<super::ConflictWindow>, usize)>, u32) {
  let resolved = Green::resolve(inc);
  let mut units = super::position::Units::first();
  let mut deciding = super::deciding::Deciding::default();
  let mut steps = 1u32;
  while !green.decide_some(inc, &resolved, (&mut units, &mut deciding), &mut || sliced) {
    steps = steps.saturating_add(1);
  }
  let units = units.into_units().0;
  let shapes = units
    .units()
    .map(|unit| (unit.windows.to_vec(), unit.effects.len()))
    .collect();
  (shapes, steps)
}

/// A-920 3j (A-658's first unit, A-669): the first unit holds every content path whose ops do not fit what they edit at
/// the work's base, a walk of every content path, so it is decided a path a step. Do: decide, whole and a unit a step, a
/// work at the origin's version whose writes fit two files and fit neither a third (an overwrite past its end), a fourth
/// (an insert past its end) nor a path with nothing at its base (an insert inside it). Expect the same units, the first
/// holding the three unfit paths' windows (`TypeChanged`) in path order, and the sliced decision taking more steps than
/// the work has content paths.
#[test]
fn a_works_first_unit_walked_a_content_path_a_step_is_its_first_unit_decided_whole() {
  let green = Green::with_origin(origin());
  let mut draft = Draft::default();
  draft.content(OpKind::Insert, FILES[0], 0, b"A");
  draft.content(OpKind::Overwrite, FILES[1], 3, b"0123456789");
  draft.content(OpKind::Insert, FILES[2], 99, b"C");
  draft.content(OpKind::Insert, FILES[3], 1, b"D");
  draft.content(OpKind::Insert, "zz", 2, b"Z");
  let inc = increment(draft, green.head(), 1);
  let (whole, _) = decided_units(&green, &inc, false);
  let (sliced, steps) = decided_units(&green, &inc, true);
  assert_eq!(sliced, whole);
  let unfit: Vec<(String, MergeConflictClass)> = whole
    .first()
    .expect("a first unit")
    .0
    .iter()
    .map(|window| (window.path.clone(), window.class))
    .collect();
  let expected: Vec<(String, MergeConflictClass)> = [FILES[1], FILES[2], "zz"]
    .iter()
    .map(|path| ((*path).to_owned(), MergeConflictClass::TypeChanged))
    .collect();
  assert_eq!(unfit, expected);
  assert!(steps > 5, "{steps} steps");
}

/// A-920 3k (`Reached::reach_unit`, an effect at a time): what the chain records of an accepted verdict's effects is
/// mapped an effect a step, since one unit can hold most of a work's effects. Do: compute, whole and a unit a step, a
/// work at the origin's version that writes into every file and makes one. Expect both accepted with the same list of
/// what the chain records, one for each effect, in order; and the sliced computation taking more steps than that list.
#[test]
fn a_verdict_reached_an_effect_a_step_records_what_the_verdict_reached_whole_does() {
  let green = Green::with_origin(origin());
  let mut draft = Draft::default();
  for (at, path) in FILES.iter().enumerate() {
    draft.content(OpKind::Insert, path, at as u64, b"+");
  }
  draft.alone(OpKind::Create, "made");
  draft.content(OpKind::Insert, "made", 0, b"new");
  let inc = increment(draft, green.head(), 1);
  let whole = green.compute(&inc).expect("computed whole");
  let mut computing = green.begin_computing(&inc);
  let mut steps = 1u32;
  let sliced = loop {
    if let Some(computed) = green.computing_step(&inc, &mut computing, &mut || true) {
      break computed.expect("computed a unit a step");
    }
    steps = steps.saturating_add(1);
  };
  let recorded = whole.applied().expect("accepted whole");
  assert!(recorded.len() > FILES.len(), "{recorded:?}");
  assert_eq!(sliced.applied(), Some(recorded));
  assert!(steps as usize > recorded.len(), "{steps} steps");
}

/// A-920 3l (one flat effects list a verdict, each unit its range in it): a unit allocates no list of its own, since the
/// gathering then freed one a unit, and the free that emptied the allocator's region cost one step 1.2 ms (debug probe,
/// 18,001 units of 0 or 1 effect). Do: compute, whole and a unit a step, a work at the origin's version that writes into
/// every file and makes one. Expect both accepted with what the chain records of each effect; no unit allocated an
/// effect list of its own (`Green::unit_effect_lists`); and the edits judged (`Green::fast_path_hits` moved).
#[test]
fn a_verdicts_units_allocate_no_effect_list_of_their_own() {
  let green = Green::with_origin(origin());
  let mut draft = Draft::default();
  for (at, path) in FILES.iter().enumerate() {
    draft.content(OpKind::Insert, path, at as u64, b"+");
  }
  draft.alone(OpKind::Create, "made");
  draft.content(OpKind::Insert, "made", 0, b"new");
  let inc = increment(draft, green.head(), 1);
  let hits = green.fast_path_hits();
  let whole = green.compute(&inc).expect("computed whole");
  let mut computing = green.begin_computing(&inc);
  let sliced = loop {
    if let Some(computed) = green.computing_step(&inc, &mut computing, &mut || true) {
      break computed.expect("computed a unit a step");
    }
  };
  let recorded = whole.applied().expect("accepted whole");
  assert_eq!(recorded.len(), FILES.len() + 1, "{recorded:?}");
  assert_eq!(sliced.applied(), Some(recorded));
  assert!(green.fast_path_hits() > hits, "no edit judged");
  assert_eq!(
    green.unit_effect_lists(),
    0,
    "effect lists the units allocated of their own"
  );
}

/// A-920 3m (a commit's changed paths ordered a unit at a time, with no tree): a commit's paths took 0.73-0.78 ms of one
/// step in a tree set of String clones (debug, 9,000 effects), its nodes made and freed. Do: submit, at the origin's
/// version, a work that writes into every file, sets the first's mode (a second effect at one path) and makes a file.
/// Expect it accepted; no changed path put in a tree set of the commit's own (`Green::commit_tree_paths`); and one
/// String made for each distinct path its effects change, the one its change entry keeps (`Green::commit_paths_made`:
/// five, the four files and the made one).
#[test]
fn a_commits_changed_paths_are_ordered_without_a_tree_each_made_once() {
  let mut green = Green::with_origin(origin());
  let mut draft = Draft::default();
  for (at, path) in FILES.iter().enumerate() {
    draft.content(OpKind::Insert, path, at as u64, b"+");
  }
  draft.op(
    OpKind::SetMode,
    FILES[0],
    (0, u64::from(MODES[1]), u64::MAX),
  );
  draft.alone(OpKind::Create, "made");
  draft.content(OpKind::Insert, "made", 0, b"new");
  let inc = increment(draft, green.head(), 1);
  assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
  assert_eq!(
    green.commit_tree_paths(),
    0,
    "changed paths put in a tree set"
  );
  assert_eq!(
    green.commit_paths_made(),
    FILES.len() as u64 + 1,
    "changed paths' Strings made"
  );
}

/// Asserts that `judged` (from `judge_computed`) and `serial_out` (from serial `submit`) agree
/// and, when accepted, commit to identical, uncorrupted head identities.
fn assert_judged_equals_serial(
  owner: &mut Green,
  serial: &mut Green,
  judged: Judgment,
  serial_out: Outcome,
  expect_d_conflict: bool,
  label: &str,
) {
  match (judged, serial_out) {
    (Judgment::Conflict { windows: got }, Outcome::Conflict { windows: expected }) => {
      assert_eq!(got, expected, "{label}: conflict windows diverged");
      let has_d = got
        .iter()
        .any(|w| w.path == "d" && w.class == MergeConflictClass::DeleteModify);
      assert!(!expect_d_conflict || has_d, "{label}: got {got:?}");
    }
    (Judgment::Accepted(held), Outcome::Accepted { version }) => {
      assert!(!expect_d_conflict, "{label}: expected DeleteModify on d");
      let (committed, _) = owner.commit_judged(held).expect("commit judged");
      assert_eq!(committed, version, "{label}: version mismatch");
      assert_eq!(owner.head_identity(), serial.head_identity(), "{label}");
      assert_eq!(
        owner.head_identity(),
        owner.head_identity_from_scratch(),
        "{label}"
      );
    }
    (got, expected) => panic!("{label}: judge_computed={got:?} diverged from serial={expected:?}"),
  }
}

/// Builds a two-step concurrent-hardlink scenario where `inc` is computed at `replica`'s head and
/// then judged by position on `owner` after `intervening` commits a hardlink at an external path
/// outside `"d/"`, asserting `judge_computed` matches serial `submit` on a fresh clone.
fn run_external_link_pair(
  seed: &[Increment],
  intervening: &Increment,
  inc: &Increment,
) -> (Green, Green, Computed, Outcome) {
  let mut owner = Green::new();
  let mut serial = Green::new();
  for step in seed {
    assert!(matches!(owner.submit(step), Outcome::Accepted { .. }));
    assert!(matches!(serial.submit(step), Outcome::Accepted { .. }));
  }
  let computed = owner.compute(inc).expect("compute at earlier head");
  assert!(matches!(
    owner.submit(intervening),
    Outcome::Accepted { .. }
  ));
  assert!(matches!(
    serial.submit(intervening),
    Outcome::Accepted { .. }
  ));
  let serial_out = serial.submit(inc);
  (owner, serial, computed, serial_out)
}

fn assert_judge_computed_matches_serial_after_external_link(
  seed: &[Increment],
  intervening: &Increment,
  inc: &Increment,
  expect_d_conflict: bool,
  label: &str,
) {
  let (mut owner, mut serial, computed, serial_out) =
    run_external_link_pair(seed, intervening, inc);
  let judged = owner
    .judge_computed(inc, computed)
    .expect("judge_computed must not refuse position");
  assert_judged_equals_serial(
    &mut owner,
    &mut serial,
    judged,
    serial_out,
    expect_d_conflict,
    label,
  );
}

/// Like [`assert_judge_computed_matches_serial_after_external_link`], pinning the exact single
/// conflict window (or clean accept when `None`) across both `judge_computed` and serial `submit`.
fn assert_external_link_exact_verdict(
  seed: &[Increment],
  intervening: &Increment,
  inc: &Increment,
  expected_conflict: Option<(&str, MergeConflictClass)>,
  label: &str,
) {
  let (mut owner, mut serial, computed, serial_out) =
    run_external_link_pair(seed, intervening, inc);
  let judged = owner
    .judge_computed(inc, computed)
    .expect("judge_computed must not refuse position");
  if let Some((path, class)) = expected_conflict {
    assert_eq!(
      serial_out,
      Outcome::Conflict {
        windows: vec![Green::window(path, class)],
      },
      "{label}: serial conflict windows"
    );
  }
  assert_judged_equals_serial(&mut owner, &mut serial, judged, serial_out, false, label);
}

/// Round-14 `R13-B1` + Round-27 `R26-M-S3` (`judge_computed` footprint parity and `noop_same_file`
/// secondary-conflict elimination for external hardlink destinations): Do compute (A)
/// `rename("d/f", "hl") + rmdir("d") + create("d")`, (B) `rename("d/hl", "ext") + rmdir("d") +
/// create("d")` (where `d/hl -> other`), (C) `rename("b", "ext") + rename("src", "b")` (where
/// `b -> other`) before a concurrent commit adds `link("hl", "d/f")` or `link("ext", "other")`
/// strictly outside `"d/"`, and (D) the converse where `hl -> d/f` existed at `base` (computed
/// `DeleteModify("d")`) before a concurrent `unlink("hl")` breaks `same_file`. Expect:
/// `judge_computed` invalidates the affected unit via its footprint, matches serial `submit`
/// byte-for-byte with zero spurious secondary `DeleteModify` windows on post-base links (A/B/C),
/// and accepts cleanly when a base link is unlinked (D).
#[test]
fn round14_r13_b1_judge_computed_invalidates_rmdir_and_rename_on_external_link() {
  // Case A: external post-base `link("hl", "d/f")` conflicts strictly `TypeChanged("hl")` without
  // a spurious secondary `DeleteModify("d")` (`R26-M-S3`).
  let mut d_a1 = Draft::default();
  d_a1.alone(OpKind::Mkdir, "d");
  d_a1.alone(OpKind::Create, "d/f");
  d_a1.content(OpKind::Insert, "d/f", 0, b"secret");
  let a_seed = [increment(d_a1, 0, 1)];
  let mut d_a_link = Draft::default();
  d_a_link.naming(OpKind::Link, "hl", "d/f");
  let a_link = increment(d_a_link, 1, 2);
  let mut d_a_work = Draft::default();
  d_a_work.naming(OpKind::Rename, "hl", "d/f");
  d_a_work.alone(OpKind::Rmdir, "d");
  d_a_work.alone(OpKind::Create, "d");
  d_a_work.content(OpKind::Insert, "d", 0, b"file");
  let a_work = increment(d_a_work, 1, 3);
  assert_external_link_exact_verdict(
    &a_seed,
    &a_link,
    &a_work,
    Some(("hl", MergeConflictClass::TypeChanged)),
    "Case A: link(hl, d/f) invalidates rmdir(d)",
  );

  // Case B: `d/hl -> other`, external post-base `link("ext", "other")` conflicts strictly
  // `TypeChanged("ext")` without spurious `DeleteModify("d")`.
  let mut d_b1 = Draft::default();
  d_b1.alone(OpKind::Mkdir, "d");
  d_b1.alone(OpKind::Create, "other");
  d_b1.content(OpKind::Insert, "other", 0, b"x");
  let mut d_b2 = Draft::default();
  d_b2.naming(OpKind::Link, "d/hl", "other");
  let b_seed = [increment(d_b1, 0, 11), increment(d_b2, 1, 12)];
  let mut d_b_link = Draft::default();
  d_b_link.naming(OpKind::Link, "ext", "other");
  let b_link = increment(d_b_link, 2, 13);
  let mut d_b_work = Draft::default();
  d_b_work.naming(OpKind::Rename, "ext", "d/hl");
  d_b_work.alone(OpKind::Rmdir, "d");
  d_b_work.alone(OpKind::Create, "d");
  d_b_work.content(OpKind::Insert, "d", 0, b"file");
  let b_work = increment(d_b_work, 2, 14);
  assert_external_link_exact_verdict(
    &b_seed,
    &b_link,
    &b_work,
    Some(("ext", MergeConflictClass::TypeChanged)),
    "Case B: link(ext, other) invalidates rmdir(d)",
  );

  // Case C: `b -> other`, external post-base `link("ext", "other")` conflicts strictly
  // `TypeChanged("ext")` across both `judge_computed` and serial `submit`.
  let mut d_c1 = Draft::default();
  d_c1.alone(OpKind::Create, "other");
  d_c1.content(OpKind::Insert, "other", 0, b"x");
  d_c1.alone(OpKind::Create, "src");
  d_c1.content(OpKind::Insert, "src", 0, b"y");
  let mut d_c2 = Draft::default();
  d_c2.naming(OpKind::Link, "b", "other");
  let c_seed = [increment(d_c1, 0, 21), increment(d_c2, 1, 22)];
  let mut d_c_link = Draft::default();
  d_c_link.naming(OpKind::Link, "ext", "other");
  let c_link = increment(d_c_link, 2, 23);
  let mut d_c_work = Draft::default();
  d_c_work.naming(OpKind::Rename, "ext", "b");
  d_c_work.naming(OpKind::Rename, "b", "src");
  let c_work = increment(d_c_work, 2, 24);
  assert_external_link_exact_verdict(
    &c_seed,
    &c_link,
    &c_work,
    Some(("ext", MergeConflictClass::TypeChanged)),
    "Case C: link(ext, other) invalidates rename(src, b)",
  );

  // Case D: `hl -> d/f` existed at base (computed `DeleteModify("d")`), then intervening
  // `unlink("hl")` breaks `same_file` outside `"d/"`; `judge_computed` invalidates `rmdir("d")`
  // and matches serial `submit` (clean accept).
  let mut d_d1 = Draft::default();
  d_d1.alone(OpKind::Mkdir, "d");
  d_d1.alone(OpKind::Create, "d/f");
  d_d1.content(OpKind::Insert, "d/f", 0, b"secret");
  let mut d_d2 = Draft::default();
  d_d2.naming(OpKind::Link, "hl", "d/f");
  let d_seed = [increment(d_d1, 0, 31), increment(d_d2, 1, 32)];
  let mut d_d_unlink = Draft::default();
  d_d_unlink.alone(OpKind::Unlink, "hl");
  let d_unlink = increment(d_d_unlink, 2, 33);
  let mut d_d_work = Draft::default();
  d_d_work.naming(OpKind::Rename, "hl", "d/f");
  d_d_work.alone(OpKind::Rmdir, "d");
  d_d_work.alone(OpKind::Create, "d");
  d_d_work.content(OpKind::Insert, "d", 0, b"file");
  let d_work = increment(d_d_work, 2, 34);
  assert_external_link_exact_verdict(
    &d_seed,
    &d_unlink,
    &d_work,
    None,
    "Case D: unlink(hl) invalidates base-valid no-op rmdir(d)",
  );
}

/// Checks that `green`'s incremental head identity matches a scratch recomputation, and that
/// checkpointing at `head` plus chain replay of `(v1, a1)` and `(v2, a2)` reproduce the exact
/// same identity.
fn assert_identity_replay_and_checkpoint(green: &mut Green, steps: &[(&Increment, &[Applied])]) {
  let expected = green.head_identity();
  assert_eq!(expected, green.head_identity_from_scratch());
  let head = green.head();
  let checkpoint = green.checkpoint(head).expect("checkpoint at head");
  let mut restored = Green::restore(Origin::default(), &checkpoint);
  assert_eq!(restored.head_identity(), expected);
  let mut replayed = Green::new();
  for (inc, applied) in steps {
    let _ = replayed.apply_recorded(&mut (*inc).clone(), applied);
  }
  assert_eq!(replayed.head_identity(), expected);
  green.fold_history_before(head);
  assert_eq!(green.head_identity(), expected);
}

/// Helper for `round15_r14_b1`: submits `draft` on `green` and asserts `Outcome::Accepted`.
fn assert_accepted_version(green: &mut Green, draft: Draft, base: u64, id: u64, expected: u64) {
  assert_eq!(
    green.submit(&increment(draft, base, id)),
    Outcome::Accepted { version: expected }
  );
}

/// Helper for `round15_r14_b1`: submits `draft`, expects a conflict with `class`, and checks `"a"` stays `"orig"`.
fn assert_conflict_preserves_a(
  green: &mut Green,
  draft: Draft,
  base: u64,
  id: u64,
  class: MergeConflictClass,
) {
  let out = green.submit(&increment(draft, base, id));
  assert!(
    matches!(out, Outcome::Conflict { ref windows } if windows.iter().any(|w| w.class == class)),
    "expected {class:?} conflict, got {out:?}"
  );
  assert_eq!(green.content_bytes("a"), Some(&b"orig"[..]));
}

/// Round-15 `R14-B1` (`Green::handed_home` POSIX no-op rename filter): Do submit (1)
/// `rename("a", "a") + overwrite("b")` where `b -> a`, (2) `rename("b", "a") + overwrite("c")`
/// where `b -> a, c -> a`, and (3) `rename("b", "a")` alone based at v2 before concurrent unseen
/// hardlink `c -> a` landed at v3. Expect: Cases 1 and 2 refuse (`TypeChanged`) and preserve `"a"`
/// without silent deletion, while Case 3 preserves A-670's unseen-link `RenameRename` precedence.
#[test]
fn round15_r14_b1_handed_home_filters_noop_renames_and_preserves_home() {
  let mut g1 = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "a");
  d1.content(OpKind::Insert, "a", 0, b"orig");
  assert_accepted_version(&mut g1, d1, 0, 1, 1);

  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "b", "a");
  assert_accepted_version(&mut g1, d2, 1, 2, 2);

  let mut self_rename = Draft::default();
  self_rename.naming(OpKind::Rename, "a", "a");
  self_rename.content(OpKind::Overwrite, "b", 0, b"edit");
  assert_conflict_preserves_a(&mut g1, self_rename, 2, 3, MergeConflictClass::TypeChanged);

  let mut d3 = Draft::default();
  d3.naming(OpKind::Link, "c", "a");
  assert_accepted_version(&mut g1, d3, 2, 4, 3);

  let mut hl_rename = Draft::default();
  hl_rename.naming(OpKind::Rename, "a", "b");
  hl_rename.content(OpKind::Overwrite, "c", 0, b"edit");
  assert_conflict_preserves_a(&mut g1, hl_rename, 3, 5, MergeConflictClass::TypeChanged);

  // A-670: a rename targeting a file that gained an unseen link after `base` (with no link at
  // `base` outliving the increment) is refused `RenameRename` before POSIX no-op equivalence.
  let mut unseen_link_rename = Draft::default();
  unseen_link_rename.naming(OpKind::Rename, "a", "b");
  assert_conflict_preserves_a(
    &mut g1,
    unseen_link_rename,
    1,
    6,
    MergeConflictClass::RenameRename,
  );
}

/// Round-15 `R14-B1` (`judge_computed` footprint parity for `handed_home` rename sources in both
/// directions): Do compute `rename("ext", "a") + overwrite("b")` (with `b -> a`) at an earlier
/// head, then commit concurrent `unlink("ext") + link("ext", "a")` (turning the rename into a
/// no-op), AND the converse (`ext -> a` at compute time, then `unlink("ext") + create("ext")`
/// turning it into a real rename). Expect: `judge_computed` invalidates the affected units via
/// `handed_rename_ends` and matches serial `submit` exactly in both directions.
#[test]
fn round15_r14_b1_judge_computed_matches_serial_when_rename_source_relinks() {
  // Direction 1: non-noop at compute -> noop at judge_computed.
  let mut s1 = Draft::default();
  s1.alone(OpKind::Create, "a");
  s1.content(OpKind::Insert, "a", 0, b"orig");
  s1.alone(OpKind::Create, "ext");
  s1.content(OpKind::Insert, "ext", 0, b"other");
  let mut s2 = Draft::default();
  s2.naming(OpKind::Link, "b", "a");
  let mut mid1 = Draft::default();
  mid1.alone(OpKind::Unlink, "ext");
  mid1.naming(OpKind::Link, "ext", "a");
  let mut work1 = Draft::default();
  work1.naming(OpKind::Rename, "a", "ext");
  work1.content(OpKind::Overwrite, "b", 0, b"edit");
  assert_judge_computed_matches_serial_after_external_link(
    &[increment(s1, 0, 101), increment(s2, 1, 102)],
    &increment(mid1, 2, 103),
    &increment(work1, 2, 104),
    false,
    "R14-B1 dir1: non-noop -> noop invalidates handed_home",
  );

  // Direction 2: noop (`ext -> a`) at compute -> real rename (`ext` replaced by regular file) at
  // judge_computed.
  let mut t1 = Draft::default();
  t1.alone(OpKind::Create, "a");
  t1.content(OpKind::Insert, "a", 0, b"orig");
  let mut t2 = Draft::default();
  t2.naming(OpKind::Link, "b", "a");
  t2.naming(OpKind::Link, "ext", "a");
  let mut mid2 = Draft::default();
  mid2.alone(OpKind::Unlink, "ext");
  mid2.alone(OpKind::Create, "ext");
  mid2.content(OpKind::Insert, "ext", 0, b"other");
  let mut work2 = Draft::default();
  work2.naming(OpKind::Rename, "a", "ext");
  work2.content(OpKind::Overwrite, "b", 0, b"edit");
  assert_judge_computed_matches_serial_after_external_link(
    &[increment(t1, 0, 111), increment(t2, 1, 112)],
    &increment(mid2, 2, 113),
    &increment(work2, 2, 114),
    false,
    "R14-B1 dir2: noop -> non-noop invalidates handed_home",
  );
}

/// Helper for `round15_r14_b2`: verifies `unlink("f") + create("f", replacement)` preserves `"f"`.
fn assert_r14_b2_unlink_create_preserves(id: u64, replacement: &[u8]) {
  let mut green = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"same");
  let v1 = increment(d1, 0, 1);
  let (out1, a1) = green.submit_resolved(&v1);
  assert_eq!(out1, Outcome::Accepted { version: 1 });

  let mut d2 = Draft::default();
  d2.alone(OpKind::Unlink, "f");
  d2.alone(OpKind::Create, "f");
  d2.content(OpKind::Insert, "f", 0, replacement);
  let v2 = increment(d2, 1, id);
  let (out2, a2) = green.submit_resolved(&v2);
  assert_eq!(out2, Outcome::Accepted { version: 2 });
  assert_eq!(green.content_bytes("f"), Some(replacement));
  assert_identity_replay_and_checkpoint(
    &mut green,
    &[
      (&v1, a1.as_deref().unwrap_or(&[])),
      (&v2, a2.as_deref().unwrap_or(&[])),
    ],
  );
}

/// Round-15 `R14-B2` (non-copied `Green::merge_create` on same-increment `unlink + create`): Do
/// submit (1) `unlink("f") + create("f", b"same")`, (2) `unlink("f") + create("f", b"diff")`, and
/// (3) stale-base `unlink("f") + create("f", b"same")` after a concurrent edit to `"f"`. Expect:
/// (1) and (2) accept with `"f"` preserved holding the new bytes, matching `head_identity_from_scratch`,
/// chain replay, checkpoint restore, and history fold; (3) refuses `DeleteModify` on `"f"`.
#[test]
fn round15_r14_b2_merge_create_unlink_same_and_different_bytes_preserve_file() {
  assert_r14_b2_unlink_create_preserves(2, b"same");
  assert_r14_b2_unlink_create_preserves(3, b"diff");

  // Concurrent edit to "f" before stale-base `unlink("f") + create("f", b"same")` -> DeleteModify.
  let mut green = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"same");
  assert_accepted_version(&mut green, d1, 0, 10, 1);

  let mut d2 = Draft::default();
  d2.content(OpKind::Overwrite, "f", 0, b"edit");
  assert_accepted_version(&mut green, d2, 1, 11, 2);

  let mut stale = Draft::default();
  stale.alone(OpKind::Unlink, "f");
  stale.alone(OpKind::Create, "f");
  stale.content(OpKind::Insert, "f", 0, b"same");
  let out = green.submit(&increment(stale, 1, 12));
  assert!(
    matches!(
      out,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "f" && w.class == MergeConflictClass::DeleteModify)
    ),
    "stale unlink+create must conflict DeleteModify: {out:?}"
  );
  assert_eq!(green.content_bytes("f"), Some(&b"edit"[..]));
}

/// Helper for `round15_r14_s3`: symlink same-target and file-to-symlink replacements.
fn assert_r14_s3_symlink_replacements() {
  let mut g1 = Green::new();
  let mut d1 = Draft::default();
  d1.naming(OpKind::Symlink, "s", "tgt");
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"data");
  let v1 = increment(d1, 0, 201);
  let (o1, a1) = g1.submit_resolved(&v1);
  assert_eq!(o1, Outcome::Accepted { version: 1 });

  let mut d2 = Draft::default();
  d2.alone(OpKind::Unlink, "s");
  d2.naming(OpKind::Symlink, "s", "tgt");
  d2.alone(OpKind::Unlink, "f");
  d2.naming(OpKind::Symlink, "f", "from_file");
  let v2 = increment(d2, 1, 202);
  let (o2, a2) = g1.submit_resolved(&v2);
  assert_eq!(o2, Outcome::Accepted { version: 2 });
  assert_eq!(g1.symlink("s"), Some("tgt"));
  assert_eq!(g1.symlink("f"), Some("from_file"));
  assert_eq!(g1.content_bytes("f"), None);
  assert_identity_replay_and_checkpoint(
    &mut g1,
    &[
      (&v1, a1.as_deref().unwrap_or(&[])),
      (&v2, a2.as_deref().unwrap_or(&[])),
    ],
  );
}

/// Helper for `round15_r14_s3`: hardlink replacements plus self-referential refusal.
fn assert_r14_s3_hardlink_replacements() {
  let mut g2 = Green::new();
  let mut h1 = Draft::default();
  h1.alone(OpKind::Create, "a");
  h1.content(OpKind::Insert, "a", 0, b"anchor");
  h1.alone(OpKind::Create, "f");
  h1.content(OpKind::Insert, "f", 0, b"old");
  let hv1 = increment(h1, 0, 211);
  let (_, ha1) = g2.submit_resolved(&hv1);

  let mut h2 = Draft::default();
  h2.naming(OpKind::Link, "h", "a");
  let hv2 = increment(h2, 1, 212);
  let (_, ha2) = g2.submit_resolved(&hv2);

  let mut h3 = Draft::default();
  h3.alone(OpKind::Unlink, "h");
  h3.naming(OpKind::Link, "h", "a");
  h3.alone(OpKind::Unlink, "f");
  h3.naming(OpKind::Link, "f", "a");
  let hv3 = increment(h3, 2, 213);
  let (ho3, ha3) = g2.submit_resolved(&hv3);
  assert_eq!(ho3, Outcome::Accepted { version: 3 });
  assert_eq!(g2.hardlink("h"), Some("a"));
  assert_eq!(g2.hardlink("f"), Some("a"));
  assert_eq!(g2.content_bytes("f"), None);
  assert_identity_replay_and_checkpoint(
    &mut g2,
    &[
      (&hv1, ha1.as_deref().unwrap_or(&[])),
      (&hv2, ha2.as_deref().unwrap_or(&[])),
      (&hv3, ha3.as_deref().unwrap_or(&[])),
    ],
  );

  let mut bad_self = Draft::default();
  bad_self.alone(OpKind::Unlink, "a");
  bad_self.naming(OpKind::Link, "a", "a");
  assert!(matches!(
    g2.submit(&increment(bad_self, 3, 214)),
    Outcome::Conflict { .. }
  ));
  assert_eq!(g2.content_bytes("a"), Some(&b"anchor"[..]));
}

/// Helper for `round15_r14_s3`: special-node `unlink + mknod` refuses `TypeChanged` safely.
fn assert_r14_s3_special_replacement_refused() {
  let mut g3 = Green::new();
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let payload = fifo.encode();
  let mut sp1 = Draft::default();
  sp1.content(OpKind::Mknod, "fifo", 0, &payload);
  assert_accepted_version(&mut g3, sp1, 0, 221, 1);

  let mut sp2 = Draft::default();
  sp2.alone(OpKind::Unlink, "fifo");
  sp2.content(OpKind::Mknod, "fifo", 0, &payload);
  assert!(matches!(
    g3.submit(&increment(sp2, 1, 222)),
    Outcome::Conflict { .. }
  ));
  assert_eq!(g3.special("fifo"), Some(fifo));
}

/// Round-15 `R14-S3` (sibling creation paths `merge_symlink`, `merge_hardlink`, `merge_special`):
/// Do submit (1) `unlink("s") + symlink("s", "t")` (same target), (2) `unlink("f") + symlink("f", "t")`,
/// (3) `unlink("h") + link("h", "a")` (same target), (4) `unlink("f") + link("f", "a")`, (5)
/// self-referential `unlink("a") + link("a", "a")`, and (6) `unlink("fifo") + mknod("fifo")` on an
/// existing FIFO. Expect: (1)-(4) accept cleanly with exact replay/checkpoint/identity parity; (5)
/// and (6) refuse `TypeChanged` without silently deleting the existing node.
#[test]
fn round15_r14_s3_sibling_symlink_hardlink_and_special_replacements() {
  assert_r14_s3_symlink_replacements();
  assert_r14_s3_hardlink_replacements();
  assert_r14_s3_special_replacement_refused();
}

/// Seeds a non-copied green with regular file `"f"`, directory `"d"`, FIFO `"p"`, and `"anchor"`,
/// returning `(green, v1, applied_v1)` for `round17_r16_s5_non_copied_unlink_metadata_*`.
fn seed_r16_s5_non_copied() -> (Green, Increment, Vec<Applied>) {
  let mut green = Green::new();
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let payload = fifo.encode();
  let mut init = Draft::default();
  init.alone(OpKind::Create, "f");
  init.content(OpKind::Insert, "f", 0, b"orig");
  init.mode("f", 0o644);
  init.attribute("f", "user.a", b"1");
  init.attribute("f", "user.old", b"stale");
  init.alone(OpKind::Mkdir, "d");
  init.mode("d", 0o750);
  init.attribute("d", "user.a", b"1");
  init.attribute("d", "user.old", b"stale");
  init.content(OpKind::Mknod, "p", 0, &payload);
  init.mode("p", 0o640);
  init.attribute("p", "user.a", b"1");
  init.attribute("p", "user.old", b"stale");
  init.alone(OpKind::Create, "anchor");
  init.content(OpKind::Insert, "anchor", 0, b"keep");
  let v1 = increment(init, 0, 301);
  let (outcome, applied) = green.submit_resolved(&v1);
  assert_eq!(outcome, Outcome::Accepted { version: 1 });
  (green, v1, applied.unwrap_or_default())
}

/// Submits `draft` via both serial `submit` and `compute` + `judge_computed`, asserting both
/// refuse with `MergeConflictClass::DeleteModify` on `path` without advancing `head`.
fn assert_r16_s5_delete_modify_refused(draft: Draft, path: &str, id: u64, label: &str) {
  let (mut serial, _, _) = seed_r16_s5_non_copied();
  let (mut judged, _, _) = seed_r16_s5_non_copied();
  let inc = increment(draft, 1, id);
  let computed = judged.compute(&inc).expect("compute must succeed");
  let out_serial = serial.submit(&inc);
  let out_judged = match judged
    .judge_computed(&inc, computed)
    .expect("judge_computed must not refuse position")
  {
    Judgment::Conflict { windows } => Outcome::Conflict { windows },
    other => panic!("{label}: judge_computed must conflict, got {other:?}"),
  };
  assert_eq!(
    out_serial, out_judged,
    "{label}: serial submit and judge_computed must match"
  );
  assert!(
    matches!(
      out_serial,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == path && w.class == MergeConflictClass::DeleteModify)
    ),
    "{label}: expected DeleteModify on {path}, got {out_serial:?}; symlink={:?}, hardlink={:?}, mode={:?}, xattr={:?}",
    serial.symlink(path),
    serial.hardlink(path),
    serial.mode(path),
    serial.xattr(path, "user.k"),
  );
  assert_eq!(serial.head(), 1, "{label}: head must not advance");
}

/// Round-17 `R16-S5` non-copied sibling (refusal of mode/xattr on unlinked/removed non-copied paths
/// without re-establishment): Do submit non-copied increments removing a file (`"f"`), directory
/// (`"d"`), or FIFO (`"p"`) paired with `SetMode` and/or `SetXattr` without establishing a
/// metadata-bearing replacement — bare `unlink`/`rmdir` + mode, bare `unlink`/`rmdir` + xattr,
/// `unlink`/`rmdir` + `symlink` + mode/xattr, and `unlink` + `link` (hardlink) + mode/xattr.
/// Expect: every case refuses `MergeConflictClass::DeleteModify` via both serial `submit` and
/// `judge_computed`, leaving zero stray mode/xattr on symlinks, hardlinks, or deleted paths.
#[test]
fn round17_r16_s5_non_copied_unlink_metadata_refuses_delete_modify() {
  // File: unlink + symlink + mode + xattr
  let mut f_sym = Draft::default();
  f_sym.alone(OpKind::Unlink, "f");
  f_sym.naming(OpKind::Symlink, "f", "target");
  f_sym.mode("f", 0o755);
  f_sym.attribute("f", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(f_sym, "f", 310, "unlink(f)+symlink+mode+xattr");

  // File: unlink + mode alone, and unlink + xattr alone
  let mut f_mode = Draft::default();
  f_mode.alone(OpKind::Unlink, "f");
  f_mode.mode("f", 0o755);
  assert_r16_s5_delete_modify_refused(f_mode, "f", 311, "unlink(f)+mode");

  let mut f_xattr = Draft::default();
  f_xattr.alone(OpKind::Unlink, "f");
  f_xattr.attribute("f", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(f_xattr, "f", 312, "unlink(f)+xattr");

  // File: unlink + hardlink + mode + xattr
  let mut f_hl = Draft::default();
  f_hl.alone(OpKind::Unlink, "f");
  f_hl.naming(OpKind::Link, "f", "anchor");
  f_hl.mode("f", 0o755);
  f_hl.attribute("f", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(f_hl, "f", 313, "unlink(f)+hardlink+mode+xattr");

  // Directory: rmdir + mode, rmdir + xattr, and rmdir + symlink + mode + xattr
  let mut d_mode = Draft::default();
  d_mode.alone(OpKind::Rmdir, "d");
  d_mode.mode("d", 0o700);
  assert_r16_s5_delete_modify_refused(d_mode, "d", 314, "rmdir(d)+mode");

  let mut d_xattr = Draft::default();
  d_xattr.alone(OpKind::Rmdir, "d");
  d_xattr.attribute("d", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(d_xattr, "d", 315, "rmdir(d)+xattr");

  let mut d_sym = Draft::default();
  d_sym.alone(OpKind::Rmdir, "d");
  d_sym.naming(OpKind::Symlink, "d", "target");
  d_sym.mode("d", 0o700);
  d_sym.attribute("d", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(d_sym, "d", 316, "rmdir(d)+symlink+mode+xattr");

  // Special (FIFO): unlink + mode, and unlink + symlink + xattr
  let mut p_mode = Draft::default();
  p_mode.alone(OpKind::Unlink, "p");
  p_mode.mode("p", 0o600);
  assert_r16_s5_delete_modify_refused(p_mode, "p", 317, "unlink(p)+mode");

  let mut p_sym = Draft::default();
  p_sym.alone(OpKind::Unlink, "p");
  p_sym.naming(OpKind::Symlink, "p", "target");
  p_sym.attribute("p", "user.k", b"v");
  assert_r16_s5_delete_modify_refused(p_sym, "p", 318, "unlink(p)+symlink+xattr");
}

/// Helper: submits `draft` on a fresh seeded green, verifies acceptance at version 2, exact
/// `head_identity_from_scratch`, replay, checkpoint, and history fold, and returns the green.
fn accept_r16_s5_and_verify(draft: Draft, id: u64) -> Green {
  let (mut green, v1, a1) = seed_r16_s5_non_copied();
  let v2 = increment(draft, 1, id);
  let (outcome, a2) = green.submit_resolved(&v2);
  assert_eq!(outcome, Outcome::Accepted { version: 2 });
  assert_identity_replay_and_checkpoint(
    &mut green,
    &[(&v1, a1.as_slice()), (&v2, a2.as_deref().unwrap_or(&[]))],
  );
  green
}

/// Verifies `green` holds `path` with explicit `mode`, `xattr_name = xattr_val`, and optionally
/// confirms `"user.old"` was dropped when `dropped_old` is true.
fn assert_r16_s5_metadata(
  green: &Green,
  path: &str,
  mode: u32,
  (xattr_name, xattr_val): (&str, &[u8]),
  dropped_old: bool,
) {
  assert_eq!(green.mode(path), Some(mode));
  assert_eq!(green.xattr(path, xattr_name), Some(xattr_val));
  if dropped_old {
    assert_eq!(green.xattr(path, "user.old"), None);
  }
}

/// Positive controls for same-kind replacements (`unlink+create` and `rmdir+mkdir`) preserving
/// explicit mode and xattr (both fresh and identical to the old node's metadata).
fn assert_r16_s5_same_kind_recreate_controls() {
  let mut f_new = Draft::default();
  f_new.alone(OpKind::Unlink, "f");
  f_new.alone(OpKind::Create, "f");
  f_new.content(OpKind::Insert, "f", 0, b"new");
  f_new.mode("f", 0o755);
  f_new.attribute("f", "user.k", b"v");
  let g1 = accept_r16_s5_and_verify(f_new, 320);
  assert_eq!(g1.content_bytes("f"), Some(&b"new"[..]));
  assert_r16_s5_metadata(&g1, "f", 0o755, ("user.k", b"v"), true);

  let mut f_same = Draft::default();
  f_same.alone(OpKind::Unlink, "f");
  f_same.alone(OpKind::Create, "f");
  f_same.content(OpKind::Insert, "f", 0, b"same-meta");
  f_same.mode("f", 0o644);
  f_same.attribute("f", "user.a", b"1");
  let g2 = accept_r16_s5_and_verify(f_same, 321);
  assert_eq!(g2.content_bytes("f"), Some(&b"same-meta"[..]));
  assert_r16_s5_metadata(&g2, "f", 0o644, ("user.a", b"1"), true);

  let mut d_same = Draft::default();
  d_same.alone(OpKind::Rmdir, "d");
  d_same.alone(OpKind::Mkdir, "d");
  d_same.mode("d", 0o750);
  d_same.attribute("d", "user.a", b"1");
  let g3 = accept_r16_s5_and_verify(d_same, 322);
  assert!(g3.is_dir("d"));
  assert_r16_s5_metadata(&g3, "d", 0o750, ("user.a", b"1"), true);
}

/// Positive controls for cross-kind replacements (`dir -> file`, `file -> dir`, `fifo -> file`)
/// preserving explicit mode/xattr equal to the old node's after `CommitPhase::Replaced` drops old
/// metadata.
fn assert_r16_s5_cross_kind_recreate_controls() {
  let mut d_to_f = Draft::default();
  d_to_f.alone(OpKind::Rmdir, "d");
  d_to_f.alone(OpKind::Create, "d");
  d_to_f.content(OpKind::Insert, "d", 0, b"now-file");
  d_to_f.mode("d", 0o750);
  d_to_f.attribute("d", "user.a", b"1");
  let g4 = accept_r16_s5_and_verify(d_to_f, 323);
  assert_eq!(g4.content_bytes("d"), Some(&b"now-file"[..]));
  assert_r16_s5_metadata(&g4, "d", 0o750, ("user.a", b"1"), true);

  let mut f_to_d = Draft::default();
  f_to_d.alone(OpKind::Unlink, "f");
  f_to_d.alone(OpKind::Mkdir, "f");
  f_to_d.mode("f", 0o644);
  f_to_d.attribute("f", "user.a", b"1");
  let g5 = accept_r16_s5_and_verify(f_to_d, 324);
  assert!(g5.is_dir("f"));
  assert_r16_s5_metadata(&g5, "f", 0o644, ("user.a", b"1"), true);

  let mut p_to_f = Draft::default();
  p_to_f.alone(OpKind::Unlink, "p");
  p_to_f.alone(OpKind::Create, "p");
  p_to_f.content(OpKind::Insert, "p", 0, b"was-fifo");
  p_to_f.mode("p", 0o640);
  p_to_f.attribute("p", "user.a", b"1");
  let g6 = accept_r16_s5_and_verify(p_to_f, 325);
  assert_eq!(g6.content_bytes("p"), Some(&b"was-fifo"[..]));
  assert_r16_s5_metadata(&g6, "p", 0o640, ("user.a", b"1"), true);
}

/// Audited `merge_remove_xattr` on `unlink + symlink`: never leaves stray xattr or breaks replay.
fn assert_r16_s5_remove_xattr_control() {
  let mut rm_x = Draft::default();
  rm_x.alone(OpKind::Unlink, "f");
  rm_x.naming(OpKind::Symlink, "f", "target");
  rm_x.attribute("f", "user.a", b"");
  let g7 = accept_r16_s5_and_verify(rm_x, 326);
  assert_eq!(g7.symlink("f"), Some("target"));
  assert_eq!(g7.mode("f"), None);
  assert_eq!(g7.xattr("f", "user.a"), None);
  assert_eq!(g7.xattr("f", "user.old"), None);
}

/// Concurrent-safety controls: stale-base replacement conflicts strictly `DeleteModify` (never
/// spurious `MetaMeta`), and wrong-kind `unlink(d) + mkdir(d) + mode(d)` after concurrent mode
/// update still refuses `MetaMeta`.
fn assert_r16_s5_concurrent_metadata_controls() {
  // Stale-base `rmdir(d) + mkdir(d) + mode + xattr` after concurrent mode/xattr change on `d`
  // refuses strictly `DeleteModify` on `d` (never spurious `MetaMeta`).
  let (mut g1, _, _) = seed_r16_s5_non_copied();
  let mut concurrent = Draft::default();
  concurrent.mode("d", 0o700);
  concurrent.attribute("d", "user.a", b"2");
  assert_accepted_version(&mut g1, concurrent, 1, 330, 2);

  let mut stale_replace = Draft::default();
  stale_replace.alone(OpKind::Rmdir, "d");
  stale_replace.alone(OpKind::Mkdir, "d");
  stale_replace.mode("d", 0o750);
  stale_replace.attribute("d", "user.a", b"1");
  let out1 = g1.submit(&increment(stale_replace, 1, 331));
  assert!(
    matches!(
      out1,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "d" && w.class == MergeConflictClass::DeleteModify)
          && !windows.iter().any(|w| w.class == MergeConflictClass::MetaMeta)
    ),
    "stale rmdir+mkdir+mode+xattr must refuse DeleteModify without spurious MetaMeta: {out1:?}"
  );

  // Wrong-kind `unlink(d) + mkdir(d) + mode(d)` after concurrent mode change on dir `d` must still
  // refuse `MetaMeta` (wrong-kind `unlink` never counts as clearing a directory).
  let mut wrong_kind = Draft::default();
  wrong_kind.alone(OpKind::Unlink, "d");
  wrong_kind.alone(OpKind::Mkdir, "d");
  wrong_kind.mode("d", 0o600);
  let out2 = g1.submit(&increment(wrong_kind, 1, 332));
  assert!(
    matches!(
      out2,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "d" && w.class == MergeConflictClass::MetaMeta)
    ),
    "wrong-kind unlink+mkdir+mode on concurrently modified dir must refuse MetaMeta: {out2:?}"
  );
  assert_eq!(g1.mode("d"), Some(0o700));
}

/// Round-17 `R16-S5` non-copied sibling (positive & concurrent-safety controls): Do submit
/// same-kind (`unlink+create`, `rmdir+mkdir`) and cross-kind (`rmdir+create`, `unlink+mkdir`,
/// `unlink(fifo)+create`) replacements carrying both new and identical-to-old mode/xattr, audited
/// `unlink+symlink+remove_xattr`, plus stale-base concurrent replacement and wrong-kind
/// `unlink(dir)+mkdir(dir)+mode(dir)` controls. Expect: every valid replacement preserves its
/// explicit mode/xattr (dropping stale metadata where `CommitPhase::Replaced` applies) and matches
/// `head_identity_from_scratch`, replay, checkpoint, and history fold; concurrent controls refuse
/// `DeleteModify` / `MetaMeta` cleanly.
#[test]
fn round17_r16_s5_non_copied_unlink_metadata_recreate_and_same_metadata_preserve() {
  assert_r16_s5_same_kind_recreate_controls();
  assert_r16_s5_cross_kind_recreate_controls();
  assert_r16_s5_remove_xattr_control();
  assert_r16_s5_concurrent_metadata_controls();
}

/// Seeds a green for Round-18 `R17-P1` / `R17-P2` tests: files `f` (mode `0o644`, `user.a=1`),
/// `anchor` (`user.a=1`), `other`, symlink `sym -> target`, FIFO `fifo` (mode `0o640`, `user.a=1`),
/// and hardlinks `hl -> anchor` and `hl_other -> other` at v2.
fn seed_r18_rename_and_content() -> Green {
  let mut g = Green::new();
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"orig");
  d1.mode("f", 0o644);
  d1.attribute("f", "user.a", b"1");
  d1.alone(OpKind::Create, "anchor");
  d1.content(OpKind::Insert, "anchor", 0, b"anchor");
  d1.mode("anchor", 0o644);
  d1.attribute("anchor", "user.a", b"1");
  d1.alone(OpKind::Create, "other");
  d1.content(OpKind::Insert, "other", 0, b"other");
  d1.naming(OpKind::Symlink, "sym", "target");
  d1.content(OpKind::Mknod, "fifo", 0, &fifo.encode());
  d1.mode("fifo", 0o640);
  d1.attribute("fifo", "user.a", b"1");
  assert_accepted_version(&mut g, d1, 0, 1, 1);

  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl", "anchor");
  d2.naming(OpKind::Link, "hl_other", "other");
  assert_accepted_version(&mut g, d2, 1, 2, 2);
  g
}

/// Asserts that both serial `Green::submit` and `compute` + `judge_computed` refuse `inc` with
/// `DeleteModify` on `path` and leave zero stray `user.k` xattr at `path`.
fn assert_r18_refused_delete_modify(
  mut serial_g: Green,
  mut judged_g: Green,
  inc: &Increment,
  path: &str,
  label: &str,
) {
  let computed = judged_g.compute(inc).expect("compute");
  let judged = judged_g
    .judge_computed(inc, computed)
    .expect("judge_computed");
  let serial = serial_g.submit(inc);
  assert!(
    matches!(
      serial,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == path && w.class == MergeConflictClass::DeleteModify)
    ),
    "{label}: serial must refuse DeleteModify on {path}: {serial:?}"
  );
  assert!(
    matches!(
      judged,
      Judgment::Conflict { ref windows }
        if windows.iter().any(|w| w.path == path && w.class == MergeConflictClass::DeleteModify)
    ),
    "{label}: judge_computed must refuse DeleteModify on {path}: {judged:?}"
  );
  assert_eq!(serial_g.xattr(path, "user.k"), None, "{label}: stray xattr");
}

/// Builds a rename + `SetMode` + `SetXattr` draft on `meta_path`.
fn rename_meta_draft(dst: &str, src: &str, meta_path: &str) -> Draft {
  let mut d = Draft::default();
  d.naming(OpKind::Rename, dst, src);
  d.mode(meta_path, 0o755);
  d.attribute(meta_path, "user.k", b"v");
  d
}

/// Verifies all 8 negative cases of `R17-P1` (invalid rename establishment, non-file replacement
/// of existing file, rename-away source metadata, and stale self-rename after concurrent delete).
fn assert_r17_p1_negative_cases() {
  let cases = [
    ("ghost", "ghost", "ghost", 11, "self-rename ghost"),
    ("dst", "sym", "dst", 12, "rename symlink to dst"),
    ("dst", "hl", "dst", 13, "rename hardlink to dst"),
    ("hl", "anchor", "hl", 14, "no-op anchor->hl"),
    ("g", "f", "f", 15, "rename away source f"),
    ("anchor", "sym", "anchor", 16, "symlink replaces file"),
    ("anchor", "hl_other", "anchor", 17, "hardlink replaces file"),
  ];
  for (dst, src, meta_path, id, label) in cases {
    let inc = increment(rename_meta_draft(dst, src, meta_path), 2, id);
    assert_r18_refused_delete_modify(
      seed_r18_rename_and_content(),
      seed_r18_rename_and_content(),
      &inc,
      meta_path,
      label,
    );
  }

  let make_deleted = || {
    let mut g = seed_r18_rename_and_content();
    let mut del = Draft::default();
    del.alone(OpKind::Unlink, "f");
    del.alone(OpKind::Unlink, "anchor");
    del.alone(OpKind::Unlink, "hl");
    assert_accepted_version(&mut g, del, 2, 18, 3);
    g
  };
  let stale_meta = increment(rename_meta_draft("anchor", "anchor", "anchor"), 2, 19);
  assert_r18_refused_delete_modify(
    make_deleted(),
    make_deleted(),
    &stale_meta,
    "anchor",
    "stale self-rename deleted anchor set mode/xattr",
  );

  let mut stale_rm = Draft::default();
  stale_rm.naming(OpKind::Rename, "anchor", "anchor");
  stale_rm.attribute("anchor", "user.a", b"");
  let stale_rm = increment(stale_rm, 2, 20);
  assert_r18_refused_delete_modify(
    make_deleted(),
    make_deleted(),
    &stale_rm,
    "anchor",
    "stale self-rename deleted anchor remove_xattr",
  );
}

/// Verifies `R17-P1` `judge_computed` footprint parity when an intervening commit unlinks the
/// hardlink target `"hl"` so `Rename("anchor" -> "hl")` turns from POSIX no-op into a real rename.
fn assert_r17_p1_footprint_outgoing_target_unlinked() {
  let mut g_pos = seed_r18_rename_and_content();
  let mut g_ser = seed_r18_rename_and_content();
  let mut d = Draft::default();
  d.naming(OpKind::Rename, "hl", "anchor");
  d.mode("anchor", 0o755);
  d.attribute("anchor", "user.k", b"v");
  let inc = increment(d, 2, 21);
  let computed = g_pos.compute(&inc).expect("compute at v2");

  let mut un = Draft::default();
  un.alone(OpKind::Unlink, "hl");
  let v3 = increment(un, 2, 22);
  assert_eq!(g_pos.submit(&v3), Outcome::Accepted { version: 3 });
  assert_eq!(g_ser.submit(&v3), Outcome::Accepted { version: 3 });

  let judged = g_pos.judge_computed(&inc, computed).expect("judge at v3");
  let serial = g_ser.submit(&inc);
  assert!(
    matches!(
      judged,
      Judgment::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "anchor" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P1 footprint (outgoing rename target unlinked): {judged:?}"
  );
  assert!(
    matches!(
      serial,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "anchor" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P1 serial parity: {serial:?}"
  );
}

/// Verifies `R17-P1` `judge_computed` footprint parity when an intervening commit unlinks the
/// incoming rename source `"f"` after `Rename("f" -> "g") + SetMode("g")` was computed at v2.
fn assert_r17_p1_footprint_incoming_source_unlinked() {
  let mut g_pos2 = seed_r18_rename_and_content();
  let mut g_ser2 = seed_r18_rename_and_content();
  let inc2 = increment(rename_meta_draft("g", "f", "g"), 2, 23);
  let computed2 = g_pos2.compute(&inc2).expect("compute at v2");
  let mut del_f = Draft::default();
  del_f.alone(OpKind::Unlink, "f");
  let v3_f = increment(del_f, 2, 24);
  assert_eq!(g_pos2.submit(&v3_f), Outcome::Accepted { version: 3 });
  assert_eq!(g_ser2.submit(&v3_f), Outcome::Accepted { version: 3 });

  let judged2 = g_pos2
    .judge_computed(&inc2, computed2)
    .expect("judge at v3");
  let serial2 = g_ser2.submit(&inc2);
  assert!(
    matches!(
      judged2,
      Judgment::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "g" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P1 footprint (incoming rename source unlinked): {judged2:?}"
  );
  assert!(
    matches!(
      serial2,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "g" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P1 serial parity (source unlinked): {serial2:?}"
  );
}

/// Verifies `R17-P1` positive controls (1) valid file rename + dst metadata and (2) valid no-op
/// self-rename on a standing regular file + metadata.
fn assert_r17_p1_positive_rename_and_self_rename() {
  // (1) Valid file rename + dst mode/xattr
  let mut g1 = seed_r18_rename_and_content();
  let inc1 = increment(rename_meta_draft("g", "f", "g"), 2, 31);
  assert_eq!(g1.submit(&inc1), Outcome::Accepted { version: 3 });
  assert_eq!(g1.content_bytes("g"), Some(&b"orig"[..]));
  assert_eq!(g1.mode("g"), Some(0o755));
  assert_eq!(g1.xattr("g", "user.k"), Some(&b"v"[..]));
  assert_eq!(g1.head_identity(), g1.head_identity_from_scratch());

  // (2) Valid no-op self-rename on standing regular file + mode/xattr
  let mut g2 = seed_r18_rename_and_content();
  let inc2 = increment(rename_meta_draft("anchor", "anchor", "anchor"), 2, 32);
  assert_eq!(g2.submit(&inc2), Outcome::Accepted { version: 3 });
  assert_eq!(g2.mode("anchor"), Some(0o755));
  assert_eq!(g2.xattr("anchor", "user.k"), Some(&b"v"[..]));
}

/// Verifies `R17-P1` positive control (3): valid rename-away + rename-onto re-establishment at the
/// source path carrying identical mode/xattr.
fn assert_r17_p1_positive_rename_away_reestablish() {
  let mut g3 = seed_r18_rename_and_content();
  let mut d3 = Draft::default();
  d3.naming(OpKind::Rename, "g", "f");
  d3.naming(OpKind::Rename, "f", "other");
  d3.mode("f", 0o644);
  d3.attribute("f", "user.a", b"1");
  assert_eq!(
    g3.submit(&increment(d3, 2, 33)),
    Outcome::Accepted { version: 3 }
  );
  assert_eq!(g3.content_bytes("g"), Some(&b"orig"[..]));
  assert_eq!(g3.content_bytes("f"), Some(&b"other"[..]));
  assert_eq!(g3.mode("f"), Some(0o644));
  assert_eq!(g3.xattr("f", "user.a"), Some(&b"1"[..]));
  assert_eq!(g3.head_identity(), g3.head_identity_from_scratch());
}

/// Verifies `R17-P1` positive control (4): valid file rename replacing a FIFO with identical
/// mode/xattr across `CommitPhase::Replaced`.
fn assert_r17_p1_positive_rename_over_fifo() {
  let mut g4 = seed_r18_rename_and_content();
  let mut d4 = Draft::default();
  d4.naming(OpKind::Rename, "fifo", "f");
  d4.mode("fifo", 0o640);
  d4.attribute("fifo", "user.a", b"1");
  assert_eq!(
    g4.submit(&increment(d4, 2, 34)),
    Outcome::Accepted { version: 3 }
  );
  assert_eq!(g4.content_bytes("fifo"), Some(&b"orig"[..]));
  assert_eq!(g4.mode("fifo"), Some(0o640));
  assert_eq!(g4.xattr("fifo", "user.a"), Some(&b"1"[..]));
  assert_eq!(g4.head_identity(), g4.head_identity_from_scratch());
}

/// Round-18 `R17-P1` (`Green::metadata_established` and `renamed_sources` in metadata checks): Do
/// test self-rename on nonexistent path, symlink/hardlink rename to dst and over existing files,
/// POSIX no-op hardlink rename + meta on hardlink, rename-away source + meta on source, stale
/// self-rename on deleted file (`SetMode`/`SetXattr`/`RemoveXattr`), `judge_computed` footprint
/// invalidation when intervening commits toggle `same_file` or unlink rename sources, and positive
/// controls. Expect: every invalid case refuses `DeleteModify` with zero stray metadata in both
/// serial and computed paths, while every positive control accepts cleanly.
#[test]
fn round18_r17_p1_rename_metadata_establishment_and_renamed_source_refusal() {
  assert_r17_p1_negative_cases();
  assert_r17_p1_footprint_outgoing_target_unlinked();
  assert_r17_p1_footprint_incoming_source_unlinked();
  assert_r17_p1_positive_rename_and_self_rename();
  assert_r17_p1_positive_rename_away_reestablish();
  assert_r17_p1_positive_rename_over_fifo();
}

/// Verifies `R17-P2` footprint parity when `Rename("anchor" -> "hl")` transitions from no-op to
/// real rename after `"hl"` is unlinked.
fn assert_r17_p2_footprint_parity() {
  let mut g_pos = seed_r18_rename_and_content();
  let mut g_ser = seed_r18_rename_and_content();
  let mut d3 = Draft::default();
  d3.naming(OpKind::Rename, "hl", "anchor");
  d3.content(OpKind::Overwrite, "anchor", 0, b"edited");
  let inc3 = increment(d3, 2, 43);
  let computed3 = g_pos.compute(&inc3).expect("compute at v2");
  let mut un_hl = Draft::default();
  un_hl.alone(OpKind::Unlink, "hl");
  let v3 = increment(un_hl, 2, 44);
  assert_eq!(g_pos.submit(&v3), Outcome::Accepted { version: 3 });
  assert_eq!(g_ser.submit(&v3), Outcome::Accepted { version: 3 });
  let judged3 = g_pos.judge_computed(&inc3, computed3).expect("judge at v3");
  let serial3 = g_ser.submit(&inc3);
  assert!(
    matches!(
      judged3,
      Judgment::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "anchor" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P2 footprint parity: {judged3:?}"
  );
  assert!(
    matches!(
      serial3,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.path == "anchor" && w.class == MergeConflictClass::DeleteModify)
    ),
    "R17-P2 serial parity: {serial3:?}"
  );
}

/// Verifies `R17-P2` positive controls: `Rename("f" -> "g") + Overwrite("g")` and hardlink
/// hand-over `Unlink("anchor") + Overwrite("hl")`.
fn assert_r17_p2_positive_controls() {
  let mut g4 = seed_r18_rename_and_content();
  let mut d4 = Draft::default();
  d4.naming(OpKind::Rename, "g", "f");
  d4.content(OpKind::Overwrite, "g", 0, b"edit");
  assert_eq!(
    g4.submit(&increment(d4, 2, 45)),
    Outcome::Accepted { version: 3 }
  );
  assert_eq!(g4.content_bytes("f"), None);
  assert_eq!(g4.content_bytes("g"), Some(&b"edit"[..]));

  let mut g5 = seed_r18_rename_and_content();
  let mut d5 = Draft::default();
  d5.alone(OpKind::Unlink, "anchor");
  d5.content(OpKind::Overwrite, "hl", 0, b"handed");
  assert_eq!(
    g5.submit(&increment(d5, 2, 46)),
    Outcome::Accepted { version: 3 }
  );
  assert_eq!(g5.content_bytes("anchor"), None);
  assert_eq!(g5.content_bytes("hl"), Some(&b"handed"[..]));
}

/// Round-18 `R17-P2` (non-copied `Unlink`/`Rename` + content `Overwrite` without `Create`): Do
/// submit (1) `Unlink("f") + Overwrite("f", b"boom")`, (2) `Rename("f" -> "g") + Overwrite("f",
/// b"boom")`, (3) `judge_computed` footprint parity when `Rename("anchor" -> "hl") + Overwrite(
/// "anchor", ...)` transitions from no-op to real rename after `"hl"` is unlinked, and (4)
/// positive controls (`Unlink+Create+Insert`, `Rename("f" -> "g") + Overwrite("g")`, and hardlink
/// hand-over `Unlink("anchor") + Overwrite("hl")`). Expect: (1)–(3) refuse `DeleteModify` without
/// resurrecting or duplicating files; (4) accepts cleanly.
#[test]
fn round18_r17_p2_non_copied_unlink_or_rename_content_overwrite_refuses_delete_modify() {
  let mut d1 = Draft::default();
  d1.alone(OpKind::Unlink, "f");
  d1.content(OpKind::Overwrite, "f", 0, b"boom");
  let inc1 = increment(d1, 2, 41);
  assert_r18_refused_delete_modify(
    seed_r18_rename_and_content(),
    seed_r18_rename_and_content(),
    &inc1,
    "f",
    "unlink + overwrite without create",
  );

  let mut d2 = Draft::default();
  d2.naming(OpKind::Rename, "g", "f");
  d2.content(OpKind::Overwrite, "f", 0, b"boom");
  let inc2 = increment(d2, 2, 42);
  assert_r18_refused_delete_modify(
    seed_r18_rename_and_content(),
    seed_r18_rename_and_content(),
    &inc2,
    "f",
    "rename away + overwrite without create",
  );

  assert_r17_p2_footprint_parity();
  assert_r17_p2_positive_controls();
}

/// Seeds `f` and `dst` at v1 with mode/xattr, then returns `(g_at_v1, v2_meta_inc)` where `v2`
/// modifies `dst`'s mode and `user.a` xattr concurrently.
fn seed_r18_p1_concurrent_meta() -> (Green, Increment) {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"from_f");
  d1.mode("f", 0o644);
  d1.attribute("f", "user.a", b"v1_f");
  d1.alone(OpKind::Create, "dst");
  d1.content(OpKind::Insert, "dst", 0, b"old_dst");
  d1.mode("dst", 0o644);
  d1.attribute("dst", "user.a", b"v1_dst");
  assert_accepted_version(&mut g, d1, 0, 50, 1);

  let mut d2 = Draft::default();
  d2.mode("dst", 0o755);
  d2.attribute("dst", "user.a", b"userA");
  (g, increment(d2, 1, 51))
}

/// Returns whether `windows` contains a `MetaMeta` conflict on `"dst"`.
fn has_meta_meta_on_dst(windows: &[crate::ConflictWindow]) -> bool {
  windows
    .iter()
    .any(|w| w.path == "dst" && w.class == MergeConflictClass::MetaMeta)
}

/// Asserts that `inc` (computed at v1 before `v2` lands, then judged at v2, and submitted serially
/// at v2) refuses `MetaMeta` on `"dst"` and preserves `v2`'s metadata and bytes.
fn assert_r18_p1_refused_meta_meta(inc: &Increment, label: &str) {
  let (mut g_pos, v2) = seed_r18_p1_concurrent_meta();
  let (mut g_ser, _) = seed_r18_p1_concurrent_meta();
  let computed = g_pos.compute(inc).expect("compute at v1");
  assert_eq!(g_pos.submit(&v2), Outcome::Accepted { version: 2 });
  assert_eq!(g_ser.submit(&v2), Outcome::Accepted { version: 2 });
  let judged = g_pos.judge_computed(inc, computed).expect("judge at v2");
  let serial = g_ser.submit(inc);
  let Judgment::Conflict { windows: j_wins } = judged else {
    panic!("{label}: judge_computed must refuse MetaMeta: {judged:?}");
  };
  let Outcome::Conflict { windows: s_wins } = serial else {
    panic!("{label}: serial submit must refuse MetaMeta: {serial:?}");
  };
  assert!(has_meta_meta_on_dst(&j_wins), "{label}: {j_wins:?}");
  assert!(has_meta_meta_on_dst(&s_wins), "{label}: {s_wins:?}");
  assert_eq!(g_ser.mode("dst"), Some(0o755));
  assert_eq!(g_ser.xattr("dst", "user.a"), Some(&b"userA"[..]));
  assert_eq!(g_ser.content_bytes("dst"), Some(&b"old_dst"[..]));
}

/// Round-19 `R18-P1` (`Green::metadata_replaces_standing` keeps `MetaMeta` enforcement on
/// same-kind file-over-file renames): Do submit (1) `Rename(f -> dst) + SetMode(dst) +
/// SetXattr(dst)` from base=1 after v2 edits `dst`'s mode and xattr (both serial and `compute` at
/// v1 + `judge_computed` at v2), and (2) `Rename(f -> dst)` alone from base=1. Expect: (1) refuses
/// `MetaMeta` on `dst` preserving v2's edits; (2) accepts per `A-618`/`A-643` while preserving
/// v2's path-keyed mode `0o755` and xattr `"userA"`.
#[test]
fn round19_r18_p1_rename_over_file_refuses_concurrent_metadata_changes() {
  let mut with_meta = Draft::default();
  with_meta.naming(OpKind::Rename, "dst", "f");
  with_meta.mode("dst", 0o600);
  with_meta.attribute("dst", "user.a", b"userB");
  assert_r18_p1_refused_meta_meta(&increment(with_meta, 1, 52), "rename+meta");

  let (mut g_bare, v2) = seed_r18_p1_concurrent_meta();
  assert_eq!(g_bare.submit(&v2), Outcome::Accepted { version: 2 });
  let mut bare = Draft::default();
  bare.naming(OpKind::Rename, "dst", "f");
  assert_eq!(
    g_bare.submit(&increment(bare, 1, 53)),
    Outcome::Accepted { version: 3 }
  );
  assert_eq!(g_bare.content_bytes("dst"), Some(&b"from_f"[..]));
  assert_eq!(g_bare.content_bytes("f"), None);
  assert_eq!(g_bare.mode("dst"), Some(0o755));
  assert_eq!(g_bare.xattr("dst", "user.a"), Some(&b"userA"[..]));
}

/// Verifies `R18-P2` same-increment `Rename(f -> g) + Create(f)` with identical and new bytes.
fn assert_r18_p2_file_recreation() {
  for (id, body) in [(60, &b"orig"[..]), (61, &b"fresh"[..])] {
    let mut g = seed_r18_rename_and_content();
    let mut d = Draft::default();
    d.naming(OpKind::Rename, "g", "f");
    d.alone(OpKind::Create, "f");
    d.content(OpKind::Insert, "f", 0, body);
    assert_eq!(
      g.submit(&increment(d, 2, id)),
      Outcome::Accepted { version: 3 }
    );
    assert_eq!(g.content_bytes("f"), Some(body));
    assert_eq!(g.content_bytes("g"), Some(&b"orig"[..]));
  }
}

/// Verifies `R18-P2` same-increment `Rename(f -> g) + Mkdir(f)` drops old `f` metadata across
/// `CommitPhase::Replaced`, while FIFO rename + create stays refused (`TypeChanged`).
fn assert_r18_p2_dir_and_fifo_recreation() {
  let mut g3 = seed_r18_rename_and_content();
  let mut d3 = Draft::default();
  d3.naming(OpKind::Rename, "g", "f");
  d3.alone(OpKind::Mkdir, "f");
  assert_eq!(
    g3.submit(&increment(d3, 2, 62)),
    Outcome::Accepted { version: 3 }
  );
  assert!(g3.is_dir("f"));
  assert_eq!(g3.mode("f"), None);
  assert_eq!(g3.xattr("f", "user.a"), None);
  assert_eq!(g3.content_bytes("g"), Some(&b"orig"[..]));
  assert_eq!(g3.head_identity(), g3.head_identity_from_scratch());

  let mut g4 = seed_r18_rename_and_content();
  let mut d4 = Draft::default();
  d4.naming(OpKind::Rename, "g", "fifo");
  d4.alone(OpKind::Create, "fifo");
  d4.content(OpKind::Insert, "fifo", 0, b"nope");
  let Outcome::Conflict { windows } = g4.submit(&increment(d4, 2, 63)) else {
    panic!("FIFO rename + create must conflict");
  };
  assert!(
    windows
      .iter()
      .any(|w| w.path == "fifo" && w.class == MergeConflictClass::TypeChanged)
  );
}

/// Verifies `R18-P2` same-increment hardlink rename + same-target recreation alongside `R21-P4`
/// refusal when a direct `Link` retargets `hl` to a different target.
fn assert_r18_p2_hardlink_recreation() {
  let mut g2 = seed_r18_rename_and_content();
  let mut upd2 = Draft::default();
  upd2.naming(OpKind::Link, "hl", "anchor");
  assert_accepted_version(&mut g2, upd2, 2, 66, 3);
  let mut d2 = Draft::default();
  d2.naming(OpKind::Rename, "hl2", "hl");
  d2.naming(OpKind::Link, "hl", "anchor");
  assert_eq!(
    g2.submit(&increment(d2, 2, 67)),
    Outcome::Accepted { version: 4 }
  );
  assert_eq!(g2.hardlink("hl"), Some("anchor"));
  assert_eq!(g2.hardlink("hl2"), Some("anchor"));

  let mut g3 = seed_r18_rename_and_content();
  let mut upd3 = Draft::default();
  upd3.naming(OpKind::Link, "hl", "other");
  assert_accepted_version(&mut g3, upd3, 2, 68, 3);
  let mut d3_stale = Draft::default();
  d3_stale.naming(OpKind::Rename, "hl2", "hl");
  d3_stale.naming(OpKind::Link, "hl", "other");
  assert_rename_rename_conflict(&mut g3, &increment(d3_stale, 2, 69), "hl2");
  let mut d3_fresh = Draft::default();
  d3_fresh.naming(OpKind::Rename, "hl2", "hl");
  d3_fresh.naming(OpKind::Link, "hl", "other");
  assert_eq!(
    g3.submit(&increment(d3_fresh, 3, 70)),
    Outcome::Accepted { version: 4 }
  );
  assert_eq!(g3.hardlink("hl"), Some("other"));
  assert_eq!(g3.hardlink("hl2"), Some("other"));
}

fn assert_rename_rename_conflict(green: &mut Green, inc: &Increment, dst: &str) {
  assert!(matches!(
    green.submit(inc),
    Outcome::Conflict { ref windows }
      if windows
        .iter()
        .any(|w| w.path == dst && w.class == MergeConflictClass::RenameRename)
  ));
}

/// Verifies `R18-P2` same-increment symlink and hardlink rename + same-target recreation after
/// concurrent touch never silently deletes the recreated link.
fn assert_r18_p2_link_recreation() {
  let mut g1 = seed_r18_rename_and_content();
  let mut upd1 = Draft::default();
  upd1.naming(OpKind::Symlink, "sym", "t2");
  assert_accepted_version(&mut g1, upd1, 2, 64, 3);
  let mut d1 = Draft::default();
  d1.naming(OpKind::Rename, "sym2", "sym");
  d1.naming(OpKind::Symlink, "sym", "t2");
  assert_eq!(
    g1.submit(&increment(d1, 2, 65)),
    Outcome::Accepted { version: 4 }
  );
  assert_eq!(g1.symlink("sym"), Some("t2"));
  assert_eq!(g1.symlink("sym2"), Some("t2"));
  assert_r18_p2_hardlink_recreation();
}

/// Verifies `R18-P2` `judge_computed` footprint invalidation when `Rename(anchor -> hl)` toggles
/// from no-op to real rename after `"hl"` is unlinked, unlocking `Create`/`Mkdir`/`Symlink`/`Link`
/// at `"anchor"`.
fn assert_r18_p2_footprint_parity() {
  let make_draft = |kind: OpKind| {
    let mut d = Draft::default();
    d.naming(OpKind::Rename, "hl", "anchor");
    match kind {
      OpKind::Create => {
        d.alone(OpKind::Create, "anchor");
        d.content(OpKind::Insert, "anchor", 0, b"new");
      }
      OpKind::Mkdir => d.alone(OpKind::Mkdir, "anchor"),
      OpKind::Symlink => d.naming(OpKind::Symlink, "anchor", "t"),
      _ => d.naming(OpKind::Link, "anchor", "other"),
    }
    d
  };
  for (offset, kind) in [
    (70, OpKind::Create),
    (71, OpKind::Mkdir),
    (72, OpKind::Symlink),
    (73, OpKind::Link),
  ] {
    let mut g_pos = seed_r18_rename_and_content();
    let mut g_ser = seed_r18_rename_and_content();
    let inc = increment(make_draft(kind), 2, offset);
    let computed = g_pos.compute(&inc).expect("compute at v2");
    let mut un = Draft::default();
    un.alone(OpKind::Unlink, "hl");
    let v3 = increment(un, 2, offset + 10);
    assert_eq!(g_pos.submit(&v3), Outcome::Accepted { version: 3 });
    assert_eq!(g_ser.submit(&v3), Outcome::Accepted { version: 3 });
    let judged = g_pos.judge_computed(&inc, computed).expect("judge at v3");
    let serial = g_ser.submit(&inc);
    assert!(
      matches!(judged, Judgment::Accepted(_)),
      "{kind:?}: {judged:?}"
    );
    assert_eq!(serial, Outcome::Accepted { version: 4 }, "{kind:?}");
  }
}

/// Round-19 `R18-P2` (`renamed_sources` in `merge_{create,mkdir,symlink,hardlink}` and deciding
/// footprints): Do test file/dir/symlink/hardlink recreation at a renamed-away source, FIFO
/// negative control, and `judge_computed` footprint parity when `same_file` toggles. Expect: every
/// recreation accepts without silent deletion or bogus conflict, cross-kind drops stale metadata,
/// FIFO still refuses `TypeChanged`, and `judge_computed` matches serial `submit`.
#[test]
fn round19_r18_p2_rename_source_recreation_and_footprint_parity() {
  assert_r18_p2_file_recreation();
  assert_r18_p2_dir_and_fifo_recreation();
  assert_r18_p2_link_recreation();
  assert_r18_p2_footprint_parity();
}

/// Seeds symlinks `a -> ta`, `b -> tb` and hardlinks `hl_a -> f1`, `hl_b -> f2` for `R18-P3`.
fn seed_r18_p3_links() -> (
  Green,
  Increment,
  Vec<crate::chain_entry::Applied>,
  Increment,
  Vec<crate::chain_entry::Applied>,
) {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f1");
  d1.content(OpKind::Insert, "f1", 0, b"one");
  d1.alone(OpKind::Create, "f2");
  d1.content(OpKind::Insert, "f2", 0, b"two");
  d1.naming(OpKind::Symlink, "a", "ta");
  d1.naming(OpKind::Symlink, "b", "tb");
  let v1 = increment(d1, 0, 80);
  let (o1, a1) = g.submit_resolved(&v1);
  assert_eq!(o1, Outcome::Accepted { version: 1 });

  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl_a", "f1");
  d2.naming(OpKind::Link, "hl_b", "f2");
  let v2 = increment(d2, 1, 81);
  let (o2, a2) = g.submit_resolved(&v2);
  assert_eq!(o2, Outcome::Accepted { version: 2 });
  (g, v1, a1.expect("v1 applied"), v2, a2.expect("v2 applied"))
}

/// Submits `draft` over `seed_r18_p3_links`, asserts acceptance at v3 + replay/checkpoint parity,
/// and returns the resulting green.
fn run_r18_p3_case(draft: Draft, id: u64) -> Green {
  let (mut g, v1, a1, v2, a2) = seed_r18_p3_links();
  let v3 = increment(draft, 2, id);
  let (out, a3) = g.submit_resolved(&v3);
  assert_eq!(out, Outcome::Accepted { version: 3 });
  assert_identity_replay_and_checkpoint(
    &mut g,
    &[(&v1, &a1), (&v2, &a2), (&v3, a3.as_deref().unwrap_or(&[]))],
  );
  g
}

/// Verifies `R18-P3` staged symlink unlink+rename, rename chain, and swap with replay parity.
fn assert_r18_p3_symlink_cases() {
  let mut unlink_sym = Draft::default();
  unlink_sym.alone(OpKind::Unlink, "b");
  unlink_sym.naming(OpKind::Rename, "b", "a");
  let g1 = run_r18_p3_case(unlink_sym, 82);
  assert_eq!(g1.symlink("a"), None);
  assert_eq!(g1.symlink("b"), Some("ta"));

  let mut chain_sym = Draft::default();
  chain_sym.naming(OpKind::Rename, "c", "b");
  chain_sym.naming(OpKind::Rename, "b", "a");
  let g3 = run_r18_p3_case(chain_sym, 84);
  assert_eq!(g3.symlink("a"), None);
  assert_eq!(g3.symlink("b"), Some("ta"));
  assert_eq!(g3.symlink("c"), Some("tb"));

  let mut swap_sym = Draft::default();
  swap_sym.naming(OpKind::Rename, "a", "b");
  swap_sym.naming(OpKind::Rename, "b", "a");
  let g5 = run_r18_p3_case(swap_sym, 86);
  assert_eq!(g5.symlink("a"), Some("tb"));
  assert_eq!(g5.symlink("b"), Some("ta"));
}

/// Verifies `R18-P3` staged hardlink unlink+rename, rename chain, and swap with replay parity.
fn assert_r18_p3_hardlink_cases() {
  let mut unlink_hl = Draft::default();
  unlink_hl.alone(OpKind::Unlink, "hl_b");
  unlink_hl.naming(OpKind::Rename, "hl_b", "hl_a");
  let g2 = run_r18_p3_case(unlink_hl, 83);
  assert_eq!(g2.hardlink("hl_a"), None);
  assert_eq!(g2.hardlink("hl_b"), Some("f1"));

  let mut chain_hl = Draft::default();
  chain_hl.naming(OpKind::Rename, "hl_c", "hl_b");
  chain_hl.naming(OpKind::Rename, "hl_b", "hl_a");
  let g4 = run_r18_p3_case(chain_hl, 85);
  assert_eq!(g4.hardlink("hl_a"), None);
  assert_eq!(g4.hardlink("hl_b"), Some("f1"));
  assert_eq!(g4.hardlink("hl_c"), Some("f2"));

  let mut swap_hl = Draft::default();
  swap_hl.naming(OpKind::Rename, "hl_a", "hl_b");
  swap_hl.naming(OpKind::Rename, "hl_b", "hl_a");
  let g6 = run_r18_p3_case(swap_hl, 87);
  assert_eq!(g6.hardlink("hl_a"), Some("f2"));
  assert_eq!(g6.hardlink("hl_b"), Some("f1"));
}

/// Round-19 `R18-P3` (staged `Symlink`/`RemoveSymlink`/`Hardlink`/`RemoveHardlink` execution): Do
/// submit `Unlink(dst) + Rename(src -> dst)`, rename chains, and swaps for both symlinks and
/// hardlinks, verifying replay and checkpoint identity parity. Expect: all removals finish in
/// `CommitPhase::Removed` before any writes in `CommitPhase::Set`, so zero links are wiped.
#[test]
fn round19_r18_p3_staged_symlink_and_hardlink_rename_order_and_replay() {
  assert_r18_p3_symlink_cases();
  assert_r18_p3_hardlink_cases();
}

/// Asserts that no hardlink in `green` targets a missing file.
fn assert_no_dangling_hardlinks(green: &Green) {
  for (link, target) in green.hardlinks() {
    assert!(
      green.content_bytes(target).is_some(),
      "dangling hardlink {link} -> {target}"
    );
  }
}

/// Seeds `f1="secret_one"`, `f2="secret_two"`, `other="intruder"`, `hl_a->f1`, `hl_b->f2` for
/// `R19-P1`.
fn seed_r19_p1() -> (
  Green,
  Increment,
  Vec<crate::chain_entry::Applied>,
  Increment,
  Vec<crate::chain_entry::Applied>,
) {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f1");
  d1.content(OpKind::Insert, "f1", 0, b"secret_one");
  d1.alone(OpKind::Create, "f2");
  d1.content(OpKind::Insert, "f2", 0, b"secret_two");
  d1.alone(OpKind::Create, "other");
  d1.content(OpKind::Insert, "other", 0, b"intruder");
  let v1 = increment(d1, 0, 90);
  let (o1, a1) = g.submit_resolved(&v1);
  assert_eq!(o1, Outcome::Accepted { version: 1 });

  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl_a", "f1");
  d2.naming(OpKind::Link, "hl_b", "f2");
  let v2 = increment(d2, 1, 91);
  let (o2, a2) = g.submit_resolved(&v2);
  assert_eq!(o2, Outcome::Accepted { version: 2 });
  (g, v1, a1.expect("v1 applied"), v2, a2.expect("v2 applied"))
}

/// Submits `draft` over `seed_r19_p1`, asserts v3 acceptance, replay/checkpoint parity, and zero
/// dangling hardlinks.
fn run_r19_p1_case(draft: Draft, id: u64) -> Green {
  let (mut g, v1, a1, v2, a2) = seed_r19_p1();
  let v3 = increment(draft, 2, id);
  let (out, a3) = g.submit_resolved(&v3);
  assert_eq!(out, Outcome::Accepted { version: 3 });
  assert_identity_replay_and_checkpoint(
    &mut g,
    &[(&v1, &a1), (&v2, &a2), (&v3, a3.as_deref().unwrap_or(&[]))],
  );
  assert_no_dangling_hardlinks(&g);
  g
}

/// Verifies `R19-P1` Cases 1–3 (home unlinked alongside hardlink unlink+rename, chain, and swap).
fn assert_r19_p1_unlink_home_cases() {
  let mut c1 = Draft::default();
  c1.alone(OpKind::Unlink, "hl_b");
  c1.naming(OpKind::Rename, "hl_b", "hl_a");
  c1.alone(OpKind::Unlink, "f1");
  let g1 = run_r19_p1_case(c1, 92);
  assert_eq!(g1.content_bytes("hl_b"), Some(b"secret_one".as_slice()));
  assert_eq!(g1.hardlink("hl_b"), None);

  let mut c2 = Draft::default();
  c2.naming(OpKind::Rename, "hl_c", "hl_b");
  c2.naming(OpKind::Rename, "hl_b", "hl_a");
  c2.alone(OpKind::Unlink, "f1");
  let g2 = run_r19_p1_case(c2, 93);
  assert_eq!(g2.content_bytes("hl_b"), Some(b"secret_one".as_slice()));
  assert_eq!(g2.hardlink("hl_b"), None);
  assert_eq!(g2.hardlink("hl_c"), Some("f2"));

  let mut c3 = Draft::default();
  c3.naming(OpKind::Rename, "hl_a", "hl_b");
  c3.naming(OpKind::Rename, "hl_b", "hl_a");
  c3.alone(OpKind::Unlink, "f2");
  let g3 = run_r19_p1_case(c3, 94);
  assert_eq!(g3.content_bytes("hl_a"), Some(b"secret_two".as_slice()));
  assert_eq!(g3.hardlink("hl_a"), None);
  assert_eq!(g3.hardlink("hl_b"), Some("f1"));
}

/// Verifies `R19-P1` Cases 4–5 (home renamed or replaced alongside hardlink swap and chain).
fn assert_r19_p1_rename_replace_home_cases() {
  let mut c4 = Draft::default();
  c4.naming(OpKind::Rename, "hl_a", "hl_b");
  c4.naming(OpKind::Rename, "hl_b", "hl_a");
  c4.naming(OpKind::Rename, "f2_new", "f2");
  let g4 = run_r19_p1_case(c4, 95);
  assert_eq!(g4.hardlink("hl_a"), Some("f2_new"));
  assert_eq!(g4.hardlink("hl_b"), Some("f1"));

  let mut c5 = Draft::default();
  c5.naming(OpKind::Rename, "hl_c", "hl_b");
  c5.naming(OpKind::Rename, "hl_b", "hl_a");
  c5.naming(OpKind::Rename, "f1", "other");
  let g5 = run_r19_p1_case(c5, 96);
  assert_eq!(g5.content_bytes("f1"), Some(b"intruder".as_slice()));
  assert_eq!(g5.content_bytes("hl_b"), Some(b"secret_one".as_slice()));
  assert_eq!(g5.hardlink("hl_b"), None);
}

/// Round-20 `R19-P1` (`NodeMoves::link_one` `Removed`-before-`Set` precedence): Do submit all 5
/// hardlink unlink+rename / chain / swap combinations alongside home unlink, rename, or
/// replacement. Expect: surviving hardlinks inherit or follow their original home with zero data
/// loss, zero dangling links, and replay/checkpoint identity parity.
#[test]
fn round20_r19_p1_node_moves_hardlink_rename_preserves_survivors() {
  assert_r19_p1_unlink_home_cases();
  assert_r19_p1_rename_replace_home_cases();
}

/// Seeds `f="orig"`, `f1="one"`, `f2="two"`, `sa->"ta"`, `sb->"tb"`, `hl_a->f1`, `hl_b->f2`, and
/// concurrent v3 `"unrelated"="u"` for `R19-P2` rebase tests.
fn seed_r19_p2_rebase() -> Green {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "f");
  d1.content(OpKind::Insert, "f", 0, b"orig");
  d1.alone(OpKind::Create, "f1");
  d1.content(OpKind::Insert, "f1", 0, b"one");
  d1.alone(OpKind::Create, "f2");
  d1.content(OpKind::Insert, "f2", 0, b"two");
  d1.naming(OpKind::Symlink, "sa", "ta");
  d1.naming(OpKind::Symlink, "sb", "tb");
  assert_eq!(
    g.submit(&increment(d1, 0, 100)),
    Outcome::Accepted { version: 1 }
  );

  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl_a", "f1");
  d2.naming(OpKind::Link, "hl_b", "f2");
  assert_eq!(
    g.submit(&increment(d2, 1, 101)),
    Outcome::Accepted { version: 2 }
  );

  let mut d3 = Draft::default();
  d3.alone(OpKind::Create, "unrelated");
  d3.content(OpKind::Insert, "unrelated", 0, b"u");
  assert_eq!(
    g.submit(&increment(d3, 2, 102)),
    Outcome::Accepted { version: 3 }
  );
  g
}

/// Verifies `R19-P2` `Unlink+Create` rebase across `rebase` and `rebase_establishing_parts`.
fn assert_r19_p2_unlink_create_rebase(g: &Green) {
  let mut unlink_create = Draft::default();
  unlink_create.alone(OpKind::Unlink, "f");
  unlink_create.alone(OpKind::Create, "f");
  unlink_create.content(OpKind::Insert, "f", 0, b"fresh");
  let inc1 = increment(unlink_create, 2, 103);
  let super::Rebased::Rebased {
    changed, journal, ..
  } = g.rebase(&inc1)
  else {
    panic!("Unlink+Create must rebase cleanly");
  };
  assert_eq!(changed.get("f"), Some(&Some(b"fresh".to_vec())));
  assert_eq!(
    journal,
    vec![
      crate::VolumeOp::Unlink { path: "f".into() },
      crate::VolumeOp::Create { path: "f".into() },
      crate::VolumeOp::Insert {
        path: "f".into(),
        at: 0,
        len: 5,
      },
    ]
  );
  let super::RebasedParts::Rebased {
    changed: parts_changed,
    journal: parts_journal,
    ..
  } = g.rebase_establishing_parts(&inc1, BTreeSet::new())
  else {
    panic!("Unlink+Create parts must rebase cleanly");
  };
  assert_eq!(parts_journal, journal);
  assert!(matches!(
    parts_changed.get("f"),
    Some(Some(super::RebasedFile::Whole(bytes))) if bytes == b"fresh"
  ));
}

/// Verifies `R19-P2` `Rename+Create` and `Unlink+Rename` file rebase cases.
fn assert_r19_p2_file_rebase_cases() {
  let g = seed_r19_p2_rebase();
  assert_r19_p2_unlink_create_rebase(&g);

  let mut rename_create = Draft::default();
  rename_create.naming(OpKind::Rename, "g", "f");
  rename_create.alone(OpKind::Create, "f");
  rename_create.content(OpKind::Insert, "f", 0, b"hi");
  let inc2 = increment(rename_create, 2, 104);
  let super::Rebased::Rebased {
    changed, journal, ..
  } = g.rebase(&inc2)
  else {
    panic!("Rename+Create must rebase cleanly");
  };
  assert_eq!(changed.get("f"), Some(&Some(b"hi".to_vec())));
  assert_eq!(changed.get("g"), Some(&Some(b"orig".to_vec())));
  assert_eq!(
    journal,
    vec![
      crate::VolumeOp::Rename {
        from: "f".into(),
        to: "g".into(),
      },
      crate::VolumeOp::Create { path: "f".into() },
      crate::VolumeOp::Insert {
        path: "f".into(),
        at: 0,
        len: 2,
      },
    ]
  );

  let mut unlink_rename = Draft::default();
  unlink_rename.alone(OpKind::Unlink, "f");
  unlink_rename.naming(OpKind::Rename, "f", "f1");
  let inc3 = increment(unlink_rename, 2, 105);
  let super::Rebased::Rebased {
    changed, journal, ..
  } = g.rebase(&inc3)
  else {
    panic!("Unlink+Rename must rebase cleanly");
  };
  assert_eq!(changed.get("f"), Some(&Some(b"one".to_vec())));
  assert_eq!(changed.get("f1"), Some(&None));
  assert_eq!(
    journal,
    vec![
      crate::VolumeOp::Unlink { path: "f".into() },
      crate::VolumeOp::Rename {
        from: "f1".into(),
        to: "f".into(),
      },
    ]
  );
}

/// Verifies `R19-P2` symlink and hardlink rebase order (`Unlink+Rename` and rename chain) across
/// both `rebase` and `rebase_establishing_parts`.
fn assert_r19_p2_link_rebase_cases() {
  let g = seed_r19_p2_rebase();

  let mut sym_unlink = Draft::default();
  sym_unlink.alone(OpKind::Unlink, "sb");
  sym_unlink.naming(OpKind::Rename, "sb", "sa");
  let super::Rebased::Rebased { journal, .. } = g.rebase(&increment(sym_unlink, 2, 106)) else {
    panic!("symlink Unlink+Rename must rebase");
  };
  let pos_unlink = journal
    .iter()
    .rposition(|op| matches!(op, crate::VolumeOp::Unlink { path } if path == "sb"));
  let pos_sym = journal.iter().position(
    |op| matches!(op, crate::VolumeOp::Symlink { path, target } if path == "sb" && target == "ta"),
  );
  assert!(pos_unlink < pos_sym, "journal={journal:?}");

  let mut sym_chain = Draft::default();
  sym_chain.naming(OpKind::Rename, "sc", "sb");
  sym_chain.naming(OpKind::Rename, "sb", "sa");
  let super::Rebased::Rebased { journal, .. } = g.rebase(&increment(sym_chain, 2, 107)) else {
    panic!("symlink chain must rebase");
  };
  let pos_unlink = journal
    .iter()
    .rposition(|op| matches!(op, crate::VolumeOp::Unlink { path } if path == "sb"));
  let pos_sym = journal.iter().position(
    |op| matches!(op, crate::VolumeOp::Symlink { path, target } if path == "sb" && target == "ta"),
  );
  assert!(pos_unlink < pos_sym, "journal={journal:?}");

  let mut hl_unlink = Draft::default();
  hl_unlink.alone(OpKind::Unlink, "hl_b");
  hl_unlink.naming(OpKind::Rename, "hl_b", "hl_a");
  let inc_hl = increment(hl_unlink, 2, 108);
  let super::Rebased::Rebased { journal, .. } = g.rebase(&inc_hl) else {
    panic!("hardlink Unlink+Rename must rebase");
  };
  let super::RebasedParts::Rebased {
    journal: parts_journal,
    ..
  } = g.rebase_establishing_parts(&inc_hl, BTreeSet::new())
  else {
    panic!("hardlink Unlink+Rename parts must rebase");
  };
  assert_eq!(parts_journal, journal);
  let pos_unlink = journal
    .iter()
    .rposition(|op| matches!(op, crate::VolumeOp::Unlink { path } if path == "hl_b"));
  let pos_link = journal.iter().position(
    |op| matches!(op, crate::VolumeOp::Link { path, target } if path == "hl_b" && target == "f1"),
  );
  assert!(pos_unlink < pos_link, "journal={journal:?}");
}

/// Round-20 `R19-P2` (`Green::rebase` staged removal order & emptied-path tracking): Do rebase
/// `Unlink+Create`, `Rename+Create`, `Unlink+Rename`, and symlink/hardlink `Unlink+Rename` and
/// chains across `rebase` and `rebase_establishing_parts`. Expect: removals precede same-path
/// writes, recreated files emit `VolumeOp::Create` with `head_len = 0`, and `changed` holds the
/// recreated bytes.
#[test]
fn round20_r19_p2_rebase_staged_removals_and_recreates() {
  assert_r19_p2_file_rebase_cases();
  assert_r19_p2_link_rebase_cases();
}

/// Seeds `home="one"` and `hl -> home` for `R19-P3` same-file no-op rename + overwrite tests.
fn seed_r19_p3() -> Green {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "home");
  d1.content(OpKind::Insert, "home", 0, b"one");
  assert_eq!(
    g.submit(&increment(d1, 0, 110)),
    Outcome::Accepted { version: 1 }
  );
  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl", "home");
  assert_eq!(
    g.submit(&increment(d2, 1, 111)),
    Outcome::Accepted { version: 2 }
  );
  g
}

/// Verifies one `R19-P3` `(src, dst)` same-file rename + `Overwrite(dst, "new")` case across
/// serial `submit`, `judge_computed`, and `rebase`.
fn assert_r19_p3_case(src: &str, dst: &str, id: u64) {
  let mut d = Draft::default();
  d.naming(OpKind::Rename, dst, src);
  d.content(OpKind::Overwrite, dst, 0, b"new");
  let inc = increment(d, 2, id);

  let mut g = seed_r19_p3();
  assert_eq!(g.submit(&inc), Outcome::Accepted { version: 3 });
  assert_eq!(g.content_bytes("home"), Some(b"new".as_slice()));
  assert_eq!(g.hardlink("hl"), Some("home"));

  // Rebase over a concurrent unrelated v3 commit.
  let mut gr = seed_r19_p3();
  let mut unrelated = Draft::default();
  unrelated.alone(OpKind::Create, "other");
  unrelated.content(OpKind::Insert, "other", 0, b"x");
  assert_eq!(
    gr.submit(&increment(unrelated, 2, id + 10)),
    Outcome::Accepted { version: 3 }
  );
  let super::Rebased::Rebased {
    changed, journal, ..
  } = gr.rebase(&inc)
  else {
    panic!("same-file rename + overwrite ({src}->{dst}) must rebase cleanly");
  };
  assert_eq!(changed.get("home"), Some(&Some(b"new".to_vec())));
  assert_eq!(
    journal,
    vec![crate::VolumeOp::Overwrite {
      path: "home".into(),
      at: 0,
      len: 3,
    }]
  );

  // Incremental `judge_computed` across an unrelated v3 commit matches serial `submit`.
  let g1 = seed_r19_p3();
  let computed = g1.compute(&inc).expect("computed");
  let mut gr_serial = seed_r19_p3();
  let mut unrelated2 = Draft::default();
  unrelated2.alone(OpKind::Create, "other");
  unrelated2.content(OpKind::Insert, "other", 0, b"x");
  assert_eq!(
    gr_serial.submit(&increment(unrelated2, 2, id + 10)),
    Outcome::Accepted { version: 3 }
  );
  let serial_out = gr_serial.submit(&inc);
  let judged = gr.judge_computed(&inc, computed).expect("rejudged");
  assert_judged_equals_serial(&mut gr, &mut gr_serial, judged, serial_out, false, dst);
}

/// Round-20 `R19-P3` (no-op same-file `Rename` + content overwrite): Do submit, rebase, and
/// incrementally re-judge `Rename(home->home)+Overwrite(home)`, `Rename(hl->home)+Overwrite(home)`,
/// and `Rename(home->hl)+Overwrite(hl)`, plus a `judge_computed` invalidation when `hl` changes
/// from a separate file to a hardlink to `home`. Expect: all three cases accept and write `"new"`
/// to `"home"` (never dropping writes or returning `Identical`), and incremental re-judging
/// invalidates cleanly when `same_file` toggles.
#[test]
fn round20_r19_p3_noop_same_file_rename_preserves_content_writes() {
  assert_r19_p3_case("home", "home", 112);
  assert_r19_p3_case("hl", "home", 113);
  assert_r19_p3_case("home", "hl", 114);

  // Invalidation check: at v1 `other` is a separate file; at v2 `other` becomes a hardlink to
  // `home`. Judging `Rename(other->home)+Overwrite(home, "new")` via `judge_computed` must
  // re-judge cleanly and match fresh `judge`.
  let mut g = Green::new();
  let mut g_serial = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "home");
  d1.content(OpKind::Insert, "home", 0, b"one");
  d1.alone(OpKind::Create, "other");
  d1.content(OpKind::Insert, "other", 0, b"two");
  let v1 = increment(d1, 0, 115);
  assert_eq!(g.submit(&v1), Outcome::Accepted { version: 1 });
  assert_eq!(g_serial.submit(&v1), Outcome::Accepted { version: 1 });

  let mut edit = Draft::default();
  edit.naming(OpKind::Rename, "home", "other");
  edit.content(OpKind::Overwrite, "home", 0, b"new");
  let inc = increment(edit, 1, 116);
  let computed_at_v1 = g.compute(&inc).expect("computed at v1");

  let mut relink = Draft::default();
  relink.alone(OpKind::Unlink, "other");
  relink.naming(OpKind::Link, "other", "home");
  let v2 = increment(relink, 1, 117);
  assert_eq!(g.submit(&v2), Outcome::Accepted { version: 2 });
  assert_eq!(g_serial.submit(&v2), Outcome::Accepted { version: 2 });
  let serial_out = g_serial.submit(&inc);
  let judged = g
    .judge_computed(&inc, computed_at_v1)
    .expect("rejudged at v2");
  assert_eq!(
    serial_out,
    Outcome::Conflict {
      windows: vec![crate::ConflictWindow {
        path: "home".into(),
        range: crate::Range::new(0, 0),
        class: MergeConflictClass::RenameRename,
      }],
    }
  );
  assert_judged_equals_serial(
    &mut g,
    &mut g_serial,
    judged,
    serial_out,
    false,
    "relink other->home",
  );
  assert_eq!(g.content_bytes("home"), Some(b"one".as_slice()));
}

/// Round-21 `R20-P1` & `R20-S2` (no-op same-file rename conflicts + stale hardlink `placed`
/// invalidation): Do test (1A) two hardlinks to one file both no-op renamed + edited, (1B)
/// `Rename(other->home) + Rename(hl->hl) + Overwrite(hl)`, (1C) concurrent hardlink retarget
/// `hl: home1 -> home2` + stale-base `Rename(hl->hl) + Overwrite(hl)`, (1D) concurrent
/// `Unlink(b)+Link(b->a)` + stale-base `Rename(a->b)` (bare and with `Overwrite(b)`), and (S2)
/// `judge_computed` when `hl` is unlinked and recreated as a regular file after `compute`. Expect:
/// 1A/1B refuse `Overlap`, 1C/1D refuse with conflict leaving targets intact, and `judge_computed`
/// matches serial `submit` without reusing stale `placed` across hardlink changes.
fn assert_r20_p1_case_1a() {
  let mut g1a = Green::new();
  let mut d1 = Draft::default();
  d1.alone(OpKind::Create, "home");
  d1.content(OpKind::Insert, "home", 0, b"AAAAAAAAAA");
  assert_eq!(
    g1a.submit(&increment(d1, 0, 201)),
    Outcome::Accepted { version: 1 }
  );
  let mut d2 = Draft::default();
  d2.naming(OpKind::Link, "hl1", "home");
  d2.naming(OpKind::Link, "hl2", "home");
  assert_eq!(
    g1a.submit(&increment(d2, 1, 202)),
    Outcome::Accepted { version: 2 }
  );
  let mut d3 = Draft::default();
  d3.naming(OpKind::Rename, "hl1", "home");
  d3.content(OpKind::Overwrite, "hl1", 0, b"BBB");
  d3.naming(OpKind::Rename, "hl2", "home");
  d3.content(OpKind::Overwrite, "hl2", 5, b"CCC");
  let out1a = g1a.submit(&increment(d3, 2, 203));
  assert!(
    matches!(out1a, Outcome::Conflict { ref windows } if windows.iter().any(|w| w.class == MergeConflictClass::Overlap)),
    "1A must refuse Overlap: {out1a:?}"
  );
  assert_eq!(g1a.content_bytes("home"), Some(b"AAAAAAAAAA".as_slice()));
}

fn assert_r20_p1_case_1b() {
  let mut g1b = Green::new();
  let mut b1 = Draft::default();
  b1.alone(OpKind::Create, "home");
  b1.content(OpKind::Insert, "home", 0, b"AAAA");
  b1.alone(OpKind::Create, "other");
  b1.content(OpKind::Insert, "other", 0, b"XXXX");
  assert_eq!(
    g1b.submit(&increment(b1, 0, 204)),
    Outcome::Accepted { version: 1 }
  );
  let mut b2 = Draft::default();
  b2.naming(OpKind::Link, "hl", "home");
  assert_eq!(
    g1b.submit(&increment(b2, 1, 205)),
    Outcome::Accepted { version: 2 }
  );
  let mut b3 = Draft::default();
  b3.naming(OpKind::Rename, "home", "other");
  b3.naming(OpKind::Rename, "hl", "hl");
  b3.content(OpKind::Overwrite, "hl", 0, b"BB");
  let out1b = g1b.submit(&increment(b3, 2, 206));
  assert!(
    matches!(out1b, Outcome::Conflict { .. }),
    "1B must conflict: {out1b:?}"
  );
  assert_eq!(g1b.content_bytes("other"), Some(b"XXXX".as_slice()));
}

fn seed_both(g1: &mut Green, g2: &mut Green, draft: Draft, base: u64, id: u64, version: u64) {
  let inc = increment(draft, base, id);
  assert_eq!(g1.submit(&inc), Outcome::Accepted { version });
  assert_eq!(g2.submit(&inc), Outcome::Accepted { version });
}

fn assert_r20_p1_case_1c_s2() {
  let mut g1c = Green::new();
  let mut g1c_serial = Green::new();
  let mut c1 = Draft::default();
  c1.alone(OpKind::Create, "home1");
  c1.content(OpKind::Insert, "home1", 0, b"AAAA");
  c1.alone(OpKind::Create, "home2");
  c1.content(OpKind::Insert, "home2", 0, b"BBBB");
  seed_both(&mut g1c, &mut g1c_serial, c1, 0, 207, 1);
  let mut c2 = Draft::default();
  c2.naming(OpKind::Link, "hl", "home1");
  seed_both(&mut g1c, &mut g1c_serial, c2, 1, 208, 2);
  let mut c_work = Draft::default();
  c_work.naming(OpKind::Rename, "hl", "hl");
  c_work.content(OpKind::Overwrite, "hl", 0, b"XX");
  let inc_cw = increment(c_work, 2, 209);
  let computed_c = g1c.compute(&inc_cw).expect("compute at v2");
  let mut c3 = Draft::default();
  c3.alone(OpKind::Unlink, "hl");
  seed_both(&mut g1c, &mut g1c_serial, c3, 2, 210, 3);
  let mut c4 = Draft::default();
  c4.naming(OpKind::Link, "hl", "home2");
  seed_both(&mut g1c, &mut g1c_serial, c4, 3, 211, 4);
  let serial_c = g1c_serial.submit(&inc_cw);
  let judged_c = g1c.judge_computed(&inc_cw, computed_c).expect("rejudge 1C");
  assert!(
    matches!(serial_c, Outcome::Conflict { .. }),
    "1C must conflict: {serial_c:?}"
  );
  assert_judged_equals_serial(
    &mut g1c,
    &mut g1c_serial,
    judged_c,
    serial_c,
    false,
    "1C+S2",
  );
  assert_eq!(g1c.content_bytes("home2"), Some(b"BBBB".as_slice()));
}

fn assert_r20_p1_case_1d() {
  let mut g1d = Green::new();
  let mut d_seed = Draft::default();
  d_seed.alone(OpKind::Create, "a");
  d_seed.content(OpKind::Insert, "a", 0, b"AAAA");
  d_seed.alone(OpKind::Create, "b");
  d_seed.content(OpKind::Insert, "b", 0, b"BBBB");
  assert_eq!(
    g1d.submit(&increment(d_seed, 0, 212)),
    Outcome::Accepted { version: 1 }
  );
  let mut d_un = Draft::default();
  d_un.alone(OpKind::Unlink, "b");
  assert_eq!(
    g1d.submit(&increment(d_un, 1, 213)),
    Outcome::Accepted { version: 2 }
  );
  let mut d_ln = Draft::default();
  d_ln.naming(OpKind::Link, "b", "a");
  assert_eq!(
    g1d.submit(&increment(d_ln, 2, 214)),
    Outcome::Accepted { version: 3 }
  );
  let mut d_bare = Draft::default();
  d_bare.naming(OpKind::Rename, "b", "a");
  assert!(matches!(
    g1d.submit(&increment(d_bare, 1, 215)),
    Outcome::Conflict { .. }
  ));
  let mut d_edit = Draft::default();
  d_edit.naming(OpKind::Rename, "b", "a");
  d_edit.content(OpKind::Overwrite, "b", 0, b"CCCC");
  assert!(matches!(
    g1d.submit(&increment(d_edit, 1, 216)),
    Outcome::Conflict { .. }
  ));
  assert_eq!(g1d.content_bytes("a"), Some(b"AAAA".as_slice()));
}

#[test]
fn round21_r20_p1_s2_noop_same_file_rename_conflicts_and_placed_invalidation() {
  assert_r20_p1_case_1a();
  assert_r20_p1_case_1b();
  assert_r20_p1_case_1c_s2();
  assert_r20_p1_case_1d();
}

/// Helper adding a hardlink op with explicit `NodeOrigin` (`Base` or `Made`).
fn draft_link(draft: &mut Draft, path: &str, target: &str, origin: crate::ops_doc::NodeOrigin) {
  let target = draft.doc.paths.intern(target);
  let src = draft.doc.nodes.intern(crate::ops_doc::NodeRef {
    path: target,
    origin,
  });
  draft.op(OpKind::Link, path, (0, 0, src));
}

/// Round-21 `R20-P2` (`NodeMoves`, `apply_recorded`, and `in_replay_order` preserve
/// `NodeOrigin::Made` hardlinks against a same-increment recreated file): Do submit and replay
/// (including primary-to-replica `apply_recorded` and `computed_wire` round-trip) across (3A)
/// `Unlink(a)+Create(a,"NEW")+Link(l->a,Made)`, (3B) `Rename(a->b)+Create(a,"NEW")+Link(l->a,Made)`,
/// and (3C) the same with an existing base hardlink `k->a`. Expect: `l` links to new `"a"` (`"NEW"`),
/// `k` inherits `"OLD"` (3A) or repoints to `"b"` (3B), and primary ≡ replica identity hashes match.
fn run_made_hardlink_case(is_rename: bool, with_survivor: bool, base_id: u64) {
  use crate::ops_doc::NodeOrigin;
  let mut primary = Green::new();
  let mut replica = Green::new();
  let mut seed = Draft::default();
  seed.alone(OpKind::Create, "a");
  seed.content(OpKind::Insert, "a", 0, b"OLD");
  let inc1 = increment(seed, 0, base_id + 1);
  let Judgment::Accepted(held1) = primary.judge(&inc1) else {
    panic!("v1 judge must accept");
  };
  let (v1, applied1) = primary.commit_judged(held1).expect("v1 commit");
  assert_eq!(replica.apply_recorded(&mut inc1.clone(), &applied1), v1);
  let mut base_ver = v1;
  if with_survivor {
    let mut surv = Draft::default();
    draft_link(&mut surv, "k", "a", NodeOrigin::Base);
    let inc_k = increment(surv, v1, base_id + 2);
    let Judgment::Accepted(held_k) = primary.judge(&inc_k) else {
      panic!("v2 judge must accept");
    };
    let (v2, applied_k) = primary.commit_judged(held_k).expect("v2 commit");
    assert_eq!(replica.apply_recorded(&mut inc_k.clone(), &applied_k), v2);
    base_ver = v2;
  }

  let mut work = Draft::default();
  if is_rename {
    work.naming(OpKind::Rename, "b", "a");
  } else {
    work.alone(OpKind::Unlink, "a");
  }
  work.alone(OpKind::Create, "a");
  work.content(OpKind::Insert, "a", 0, b"NEW");
  draft_link(&mut work, "l", "a", NodeOrigin::Made);
  let inc_w = increment(work, base_ver, base_id + 3);
  let Judgment::Accepted(held_w) = primary.judge(&inc_w) else {
    panic!("work judge must accept");
  };
  let (version, applied_w) = primary.commit_judged(held_w).expect("work commit");
  assert_eq!(
    replica.apply_recorded(&mut inc_w.clone(), &applied_w),
    version
  );
  assert_made_hardlink_state(&mut primary, &mut replica, is_rename, with_survivor);
}

fn assert_survivor_state(who: &str, g: &Green, is_rename: bool, with_survivor: bool) {
  if is_rename {
    assert_eq!(g.content_bytes("b"), Some(b"OLD".as_slice()), "{who}: b");
    if with_survivor {
      assert_eq!(
        g.hardlink("k"),
        Some("b"),
        "{who}: k must follow OLD a to b"
      );
    }
    return;
  }
  if with_survivor {
    assert_eq!(
      g.content_bytes("k"),
      Some(b"OLD".as_slice()),
      "{who}: k inherits OLD"
    );
    assert_eq!(g.hardlink("k"), None, "{who}: k becomes home");
  }
}

fn assert_one_made_hardlink_green(who: &str, g: &Green, is_rename: bool, with_survivor: bool) {
  assert_eq!(g.content_bytes("a"), Some(b"NEW".as_slice()), "{who}: a");
  assert_eq!(g.hardlink("l"), Some("a"), "{who}: l must link to NEW a");
  assert_eq!(
    g.content_bytes("l"),
    None,
    "{who}: l must not resurrect OLD"
  );
  assert_survivor_state(who, g, is_rename, with_survivor);
}

fn assert_made_hardlink_state(
  primary: &mut Green,
  replica: &mut Green,
  is_rename: bool,
  with_survivor: bool,
) {
  assert_one_made_hardlink_green("primary", primary, is_rename, with_survivor);
  assert_one_made_hardlink_green("replica", replica, is_rename, with_survivor);
  assert_eq!(primary.head_identity(), replica.head_identity());
}

#[test]
fn round21_r20_p2_nodemoves_and_replay_preserve_made_hardlinks() {
  for (is_rename, with_survivor, base_id) in [
    (false, false, 300u64),
    (true, false, 310),
    (false, true, 320),
    (true, true, 330),
  ] {
    run_made_hardlink_case(is_rename, with_survivor, base_id);
  }
}

/// Independent strict in-memory POSIX filesystem oracle enforcing `ENOTEMPTY`, `ENOTDIR`,
/// `ENOENT`, `EEXIST`, `EISDIR`, and real hardlink inode aliasing for rebase-journal replay
/// (`A-947` Round 21 `R20-P3`).
#[derive(Clone, Debug)]
enum PosixEntry {
  File(u64),
  Special(u64, crate::special::SpecialNode),
  Dir,
  Symlink(String),
}

#[derive(Clone, Debug, Default)]
struct PosixFs {
  next_ino: u64,
  inodes: BTreeMap<u64, Vec<u8>>,
  entries: BTreeMap<String, PosixEntry>,
}

impl PosixFs {
  /// Builds an independent POSIX filesystem snapshot from `green`'s current HEAD state.
  fn from_green(green: &Green) -> Self {
    let mut fs = Self::default();
    let mut home_entry: BTreeMap<String, PosixEntry> = BTreeMap::new();
    for path in green.content.keys() {
      let bytes = green.content_bytes(&path).unwrap_or_default().to_vec();
      let ino = fs.alloc_inode(bytes);
      let entry = PosixEntry::File(ino);
      home_entry.insert(path.clone(), entry.clone());
      fs.entries.insert(path, entry);
    }
    for (path, node) in green.specials.iter() {
      let ino = fs.alloc_inode(Vec::new());
      let entry = PosixEntry::Special(ino, *node);
      home_entry.insert(path.clone(), entry.clone());
      fs.entries.insert(path, entry);
    }
    for (link, target) in green.hardlinks.iter() {
      let entry = home_entry
        .get(target.as_str())
        .cloned()
        .expect("green hardlink must name an existing content or special home");
      fs.entries.insert(link, entry);
    }
    for dir in green.dirs.keys() {
      fs.entries.insert(dir, PosixEntry::Dir);
    }
    for (path, target) in green.symlinks.iter() {
      fs.entries.insert(path, PosixEntry::Symlink(target.clone()));
    }
    fs
  }

  fn alloc_inode(&mut self, bytes: Vec<u8>) -> u64 {
    self.next_ino = self.next_ino.saturating_add(1);
    let ino = self.next_ino;
    self.inodes.insert(ino, bytes);
    ino
  }

  fn check_parents(&self, path: &str) -> Result<(), String> {
    let mut rest = path;
    while let Some((parent, _)) = rest.rsplit_once('/') {
      rest = parent;
      if rest.is_empty() {
        break;
      }
      match self.entries.get(rest) {
        Some(PosixEntry::Dir) => {}
        Some(other) => return Err(format!("ENOTDIR on parent {rest} ({other:?}) for {path}")),
        None => return Err(format!("ENOENT on parent {rest} for {path}")),
      }
    }
    Ok(())
  }

  fn apply_op(
    &mut self,
    op: &crate::increment::VolumeOp,
    changed: &BTreeMap<String, Option<Vec<u8>>>,
  ) -> Result<(), String> {
    self.apply_op_with(op, changed, None)
  }

  fn post_journal_entries(
    &self,
    journal: &[crate::increment::VolumeOp],
  ) -> Option<BTreeMap<String, PosixEntry>> {
    use crate::increment::VolumeOp;
    let mut sim = self.clone();
    let empty = BTreeMap::new();
    for op in journal {
      if matches!(
        op,
        VolumeOp::Overwrite { .. }
          | VolumeOp::Insert { .. }
          | VolumeOp::Extend { .. }
          | VolumeOp::Delete { .. }
          | VolumeOp::Truncate { .. }
      ) {
        continue;
      }
      sim.apply_op_with(op, &empty, None).ok()?;
    }
    Some(sim.entries)
  }

  fn apply_op_with(
    &mut self,
    op: &crate::increment::VolumeOp,
    changed: &BTreeMap<String, Option<Vec<u8>>>,
    post_entries: Option<&BTreeMap<String, PosixEntry>>,
  ) -> Result<(), String> {
    use crate::increment::VolumeOp;
    match op {
      VolumeOp::Create { path } => {
        self.check_parents(path)?;
        if self.entries.contains_key(path) {
          return Err(format!("EEXIST on Create({path})"));
        }
        let ino = self.alloc_inode(Vec::new());
        self.entries.insert(path.clone(), PosixEntry::File(ino));
        Ok(())
      }
      VolumeOp::Mkdir { path } => {
        self.check_parents(path)?;
        if self.entries.contains_key(path) {
          return Err(format!("EEXIST on Mkdir({path})"));
        }
        self.entries.insert(path.clone(), PosixEntry::Dir);
        Ok(())
      }
      VolumeOp::Symlink { path, target } => {
        self.check_parents(path)?;
        if self.entries.contains_key(path) {
          return Err(format!("EEXIST on Symlink({path} -> {target})"));
        }
        self
          .entries
          .insert(path.clone(), PosixEntry::Symlink(target.clone()));
        Ok(())
      }
      VolumeOp::Link { path, target } => {
        self.check_parents(path)?;
        if self.entries.contains_key(path) {
          return Err(format!("EEXIST on Link({path} -> {target})"));
        }
        let cloned = match self.entries.get(target) {
          Some(entry @ (PosixEntry::File(_) | PosixEntry::Special(..))) => entry.clone(),
          _ => return Err(format!("ENOENT/EPERM on Link({path} -> {target})")),
        };
        self.entries.insert(path.clone(), cloned);
        Ok(())
      }
      VolumeOp::Unlink { path } => match self.entries.get(path) {
        None => Err(format!("ENOENT on Unlink({path})")),
        Some(PosixEntry::Dir) => Err(format!("EISDIR on Unlink({path})")),
        Some(_) => {
          self.entries.remove(path);
          Ok(())
        }
      },
      VolumeOp::Rmdir { path } => {
        if !matches!(self.entries.get(path), Some(PosixEntry::Dir)) {
          return Err(format!("ENOENT/ENOTDIR on Rmdir({path})"));
        }
        let prefix = format!("{path}/");
        if self.entries.keys().any(|k| k.starts_with(&prefix)) {
          return Err(format!("ENOTEMPTY on Rmdir({path})"));
        }
        self.entries.remove(path);
        Ok(())
      }
      VolumeOp::Rename { from, to } => self.apply_rename(from, to),
      VolumeOp::Overwrite { path, at, len }
      | VolumeOp::Insert { path, at, len }
      | VolumeOp::Extend { path, at, len } => {
        self.apply_write(op, path, (*at, *len), changed, post_entries)
      }
      VolumeOp::Delete { path, at, len } => self.apply_delete(path, *at, *len),
      VolumeOp::Truncate { path, len } => self.apply_truncate(path, *len),
      VolumeOp::SetMode { path, .. }
      | VolumeOp::SetXattr { path, .. }
      | VolumeOp::RemoveXattr { path, .. } => {
        if self.entries.contains_key(path) {
          Ok(())
        } else {
          Err(format!("ENOENT on metadata op for {path}"))
        }
      }
      VolumeOp::Mknod { path, node, .. } => self.apply_mknod(path, *node),
      VolumeOp::Copy {
        from, to, replace, ..
      } => self.apply_copy(from, to, *replace),
    }
  }

  fn apply_mknod(&mut self, path: &str, node: crate::special::SpecialNode) -> Result<(), String> {
    self.check_parents(path)?;
    if self.entries.contains_key(path) {
      return Err(format!("EEXIST on Mknod({path})"));
    }
    let ino = self.alloc_inode(Vec::new());
    self
      .entries
      .insert(path.to_owned(), PosixEntry::Special(ino, node));
    Ok(())
  }

  fn apply_copy(&mut self, from: &str, to: &str, replace: bool) -> Result<(), String> {
    self.check_parents(to)?;
    if !replace && self.entries.contains_key(to) {
      return Err(format!("EEXIST on Copy({from} -> {to}, replace=false)"));
    }
    let from_pfx = format!("{from}/");
    let copied: Vec<(String, PosixEntry)> = self
      .entries
      .iter()
      .filter_map(|(k, v)| {
        let dst = if k.as_str() == from {
          to.to_owned()
        } else {
          let tail = k.strip_prefix(&from_pfx)?;
          format!("{to}/{tail}")
        };
        Some((dst, v.clone()))
      })
      .collect();
    if copied.is_empty() {
      return Err(format!("ENOENT on Copy source {from}"));
    }
    if replace {
      let to_pfx = format!("{to}/");
      self
        .entries
        .retain(|k, _| k.as_str() != to && !k.starts_with(&to_pfx));
    }
    let mut ino_map: BTreeMap<u64, u64> = BTreeMap::new();
    for (dst, entry) in copied {
      let cloned = match entry {
        PosixEntry::File(old_ino) => {
          let new_ino = *ino_map.entry(old_ino).or_insert_with(|| {
            let bytes = self.inodes.get(&old_ino).cloned().unwrap_or_default();
            self.alloc_inode(bytes)
          });
          PosixEntry::File(new_ino)
        }
        PosixEntry::Special(old_ino, node) => {
          let new_ino = *ino_map
            .entry(old_ino)
            .or_insert_with(|| self.alloc_inode(Vec::new()));
          PosixEntry::Special(new_ino, node)
        }
        other => other,
      };
      self.entries.insert(dst, cloned);
    }
    Ok(())
  }

  fn apply_rename(&mut self, from: &str, to: &str) -> Result<(), String> {
    self.check_parents(to)?;
    let Some(src_entry) = self.entries.get(from).cloned() else {
      return Err(format!("ENOENT on Rename({from} -> {to})"));
    };
    if matches!(self.entries.get(to), Some(PosixEntry::Dir)) {
      return Err(format!("EISDIR on Rename({from} -> {to})"));
    }
    if from == to {
      return Ok(());
    }
    if let (&PosixEntry::File(a), Some(&PosixEntry::File(b))) = (&src_entry, self.entries.get(to))
      && a == b
    {
      return Ok(());
    }
    self.entries.remove(from);
    self.entries.insert(to.to_owned(), src_entry);
    Ok(())
  }

  fn resolve_write_bytes<'a>(
    &self,
    path: &str,
    ino: u64,
    changed: &'a BTreeMap<String, Option<Vec<u8>>>,
    post_entries: Option<&BTreeMap<String, PosixEntry>>,
  ) -> Option<&'a [u8]> {
    if let Some(post) = post_entries {
      let keeps_ino = matches!(post.get(path), Some(&PosixEntry::File(id)) if id == ino);
      if keeps_ino && let Some(bytes) = changed.get(path).and_then(Option::as_deref) {
        return Some(bytes);
      }
      if let Some(bytes) = post.iter().find_map(|(surviving, entry)| {
        matches!(entry, &PosixEntry::File(id) if id == ino)
          .then(|| changed.get(surviving).and_then(Option::as_deref))
          .flatten()
      }) {
        return Some(bytes);
      }
    }
    changed.get(path).and_then(Option::as_deref).or_else(|| {
      self.entries.iter().find_map(|(alias, entry)| {
        (alias != path && matches!(entry, &PosixEntry::File(id) if id == ino))
          .then(|| changed.get(alias).and_then(Option::as_deref))
          .flatten()
      })
    })
  }

  fn apply_write(
    &mut self,
    op: &crate::increment::VolumeOp,
    path: &str,
    (at, len): (u64, u64),
    changed: &BTreeMap<String, Option<Vec<u8>>>,
    post_entries: Option<&BTreeMap<String, PosixEntry>>,
  ) -> Result<(), String> {
    use crate::increment::VolumeOp;
    let Some(&PosixEntry::File(ino)) = self.entries.get(path) else {
      return Err(format!("ENOENT/EISDIR on write({path})"));
    };
    let at_u = usize::try_from(at).unwrap_or(usize::MAX);
    let len_u = usize::try_from(len).unwrap_or(usize::MAX);
    let target_bytes = self.resolve_write_bytes(path, ino, changed, post_entries);
    let Some(bytes) = target_bytes else {
      return Err(format!("missing changed bytes for {path} at {at}+{len}"));
    };
    let Some(slice) = bytes.get(at_u..at_u.saturating_add(len_u)) else {
      return Err(format!(
        "missing changed bytes for {path} at {at}+{len} (len={})",
        bytes.len()
      ));
    };
    let slice = slice.to_owned();
    let buf = self.inodes.entry(ino).or_default();
    match op {
      VolumeOp::Overwrite { .. } => {
        if at_u.saturating_add(len_u) > buf.len() {
          return Err(format!(
            "Overwrite out of bounds on {path}: {at}+{len} > {}",
            buf.len()
          ));
        }
        buf[at_u..at_u + len_u].copy_from_slice(&slice);
      }
      VolumeOp::Insert { .. } => {
        if at_u > buf.len() {
          return Err(format!("Insert past EOF on {path}: {at} > {}", buf.len()));
        }
        buf.splice(at_u..at_u, slice);
      }
      VolumeOp::Extend { .. } => {
        if at_u > buf.len() {
          buf.resize(at_u, 0);
        }
        buf.splice(at_u..at_u, slice);
      }
      _ => {}
    }
    Ok(())
  }

  fn apply_delete(&mut self, path: &str, at: u64, len: u64) -> Result<(), String> {
    let Some(&PosixEntry::File(ino)) = self.entries.get(path) else {
      return Err(format!("ENOENT on Delete({path})"));
    };
    let at_u = usize::try_from(at).unwrap_or(usize::MAX);
    let len_u = usize::try_from(len).unwrap_or(usize::MAX);
    let buf = self.inodes.entry(ino).or_default();
    if at_u.saturating_add(len_u) > buf.len() {
      return Err(format!("Delete out of bounds on {path}"));
    }
    buf.drain(at_u..at_u + len_u);
    Ok(())
  }

  fn apply_truncate(&mut self, path: &str, len: u64) -> Result<(), String> {
    let Some(&PosixEntry::File(ino)) = self.entries.get(path) else {
      return Err(format!("ENOENT on Truncate({path})"));
    };
    let len_u = usize::try_from(len).unwrap_or(usize::MAX);
    self.inodes.entry(ino).or_default().resize(len_u, 0);
    Ok(())
  }

  fn assert_hardlink_classes_match(
    &self,
    green: &Green,
    posix_files: &BTreeMap<String, Vec<u8>>,
    label: &str,
  ) {
    let paths: Vec<&String> = posix_files.keys().collect();
    for p1 in &paths {
      for p2 in &paths {
        let same_posix = matches!(
          (self.entries.get(*p1), self.entries.get(*p2)),
          (Some(PosixEntry::File(i1)), Some(PosixEntry::File(i2))) if i1 == i2
        );
        let same_green = green.hardlink(p1).unwrap_or(p1) == green.hardlink(p2).unwrap_or(p2);
        assert_eq!(
          same_posix, same_green,
          "{label}: hardlink aliasing mismatch between {p1} and {p2} (posix={same_posix}, green={same_green})"
        );
      }
    }
  }

  fn assert_matches_green(&self, green: &Green, label: &str) {
    let green_dirs: BTreeSet<String> = green.dirs.keys().collect();
    let posix_dirs: BTreeSet<String> = self
      .entries
      .iter()
      .filter(|(_, v)| matches!(v, PosixEntry::Dir))
      .map(|(k, _)| k.clone())
      .collect();
    assert_eq!(posix_dirs, green_dirs, "{label}: directory sets diverged");

    let green_syms: BTreeMap<String, String> =
      green.symlinks.iter().map(|(k, v)| (k, v.clone())).collect();
    let posix_syms: BTreeMap<String, String> = self
      .entries
      .iter()
      .filter_map(|(k, v)| match v {
        PosixEntry::Symlink(t) => Some((k.clone(), t.clone())),
        _ => None,
      })
      .collect();
    assert_eq!(posix_syms, green_syms, "{label}: symlinks diverged");

    let mut green_specials: BTreeMap<String, crate::special::SpecialNode> =
      green.specials.iter().map(|(k, v)| (k, *v)).collect();
    for (link, target) in green.hardlinks.iter() {
      if let Some(node) = green.specials.get(target) {
        green_specials.insert(link, *node);
      }
    }
    let posix_specials: BTreeMap<String, crate::special::SpecialNode> = self
      .entries
      .iter()
      .filter_map(|(k, v)| match v {
        PosixEntry::Special(_, node) => Some((k.clone(), *node)),
        _ => None,
      })
      .collect();
    assert_eq!(posix_specials, green_specials, "{label}: specials diverged");

    let mut green_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for path in green.content.keys() {
      green_files.insert(
        path.clone(),
        green.content_bytes(&path).unwrap_or_default().to_vec(),
      );
    }
    for (link, target) in green.hardlinks.iter() {
      if green.content.contains_key(target) {
        green_files.insert(
          link,
          green.content_bytes(target).unwrap_or_default().to_vec(),
        );
      }
    }
    let posix_files: BTreeMap<String, Vec<u8>> = self
      .entries
      .iter()
      .filter_map(|(k, v)| match v {
        PosixEntry::File(ino) => {
          Some((k.clone(), self.inodes.get(ino).cloned().unwrap_or_default()))
        }
        _ => None,
      })
      .collect();
    assert_eq!(posix_files, green_files, "{label}: file bytes diverged");
    self.assert_hardlink_classes_match(green, &posix_files, label);
  }
}

fn replay_posix_journal(
  pre_fs: &PosixFs,
  journal: &[crate::increment::VolumeOp],
  changed: &BTreeMap<String, Option<Vec<u8>>>,
  head: &Green,
  label: &str,
) {
  let post_entries = pre_fs.post_journal_entries(journal);
  let mut fs = pre_fs.clone();
  for (step, op) in journal.iter().enumerate() {
    fs.apply_op_with(op, changed, post_entries.as_ref())
      .unwrap_or_else(|err| {
        panic!("{label}: journal failed at step {step} ({op:?}): {err}\njournal={journal:?}")
      });
  }
  fs.assert_matches_green(head, label);
}

/// Runs `Green::rebase`, `Green::rebase_establishing_parts`, and `Green::submit` on `inc`, replays
/// BOTH rebase journals on strict `PosixFs` from the pre-submit HEAD, asserts zero cycle-fallback
/// events in `in_replay_order`, and asserts exact POSIX replay validity + byte/link/dir/symlink
/// equality with `Green::submit`'s final HEAD.
fn assert_posix_rebase_oracle(mut head: Green, inc: &Increment, label: &str) {
  let pre_fs = PosixFs::from_green(&head);
  let fallbacks_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let rebased = head.rebase(inc);
  let rebased_parts = head.rebase_establishing_parts(inc, BTreeSet::new());
  let fallbacks_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  assert_eq!(
    fallbacks_after, fallbacks_before,
    "{label}: in_replay_order fell back to cycle order"
  );
  let submit_out = head.submit(inc);
  if !matches!(
    submit_out,
    Outcome::Accepted { .. } | Outcome::Identical { .. }
  ) {
    assert!(
      matches!(rebased, Rebased::Conflict { .. }),
      "{label}: submit refused ({submit_out:?}) but rebase returned {rebased:?}"
    );
    return;
  }
  let Rebased::Rebased {
    changed, journal, ..
  } = rebased
  else {
    panic!("{label}: submit accepted ({submit_out:?}) but rebase returned {rebased:?}");
  };
  replay_posix_journal(
    &pre_fs,
    &journal,
    &changed,
    &head,
    &format!("{label} [rebase]"),
  );

  let RebasedParts::Rebased {
    changed: p_changed,
    journal: p_journal,
    ..
  } = rebased_parts
  else {
    panic!("{label}: rebase_establishing_parts returned {rebased_parts:?}");
  };
  assert_eq!(
    journal, p_journal,
    "{label}: rebase and rebase_establishing_parts journals diverged"
  );
  let p_flat: BTreeMap<String, Option<Vec<u8>>> = p_changed
    .iter()
    .map(|(k, v)| {
      let bytes = v.as_ref().map(|file| match file {
        RebasedFile::Whole(b) => b.clone(),
        RebasedFile::Parts { .. } => head
          .content_bytes(head.hardlink(k).unwrap_or(k))
          .unwrap_or_default()
          .to_vec(),
      });
      (k.clone(), bytes)
    })
    .collect();
  replay_posix_journal(
    &pre_fs,
    &p_journal,
    &p_flat,
    &head,
    &format!("{label} [rebase_parts]"),
  );
}

fn oracle_head(seed_fn: impl FnOnce(&mut Draft)) -> Green {
  let mut g = Green::new();
  let mut d1 = Draft::default();
  seed_fn(&mut d1);
  assert_eq!(
    g.submit(&increment(d1, 0, 401)),
    Outcome::Accepted { version: 1 }
  );
  let mut d2 = Draft::default();
  d2.alone(OpKind::Create, "unrelated");
  d2.content(OpKind::Insert, "unrelated", 0, b"u");
  assert_eq!(
    g.submit(&increment(d2, 1, 402)),
    Outcome::Accepted { version: 2 }
  );
  g
}

fn assert_posix_oracle_dir_and_rename_matrix() {
  // 1. Dir -> file replacement (Case 2A)
  let h = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "a");
    d.alone(OpKind::Create, "a/x");
    d.content(OpKind::Insert, "a/x", 0, b"old");
  });
  let mut w = Draft::default();
  w.alone(OpKind::Unlink, "a/x");
  w.alone(OpKind::Rmdir, "a");
  w.alone(OpKind::Create, "a");
  w.content(OpKind::Insert, "a", 0, b"newfile");
  assert_posix_rebase_oracle(h, &increment(w, 1, 403), "2A dir->file");

  // 2. File -> dir replacement + child
  let h = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"oldfile");
  });
  let mut w = Draft::default();
  w.alone(OpKind::Unlink, "a");
  w.alone(OpKind::Mkdir, "a");
  w.alone(OpKind::Create, "a/child");
  w.content(OpKind::Insert, "a/child", 0, b"kid");
  assert_posix_rebase_oracle(h, &increment(w, 1, 404), "file->dir+child");

  // 3. Nested dir removals (Case 2C)
  let h = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "a");
    d.alone(OpKind::Mkdir, "a/sub");
    d.alone(OpKind::Create, "a/sub/z");
    d.content(OpKind::Insert, "a/sub/z", 0, b"zz");
  });
  let mut w = Draft::default();
  w.alone(OpKind::Unlink, "a/sub/z");
  w.alone(OpKind::Rmdir, "a/sub");
  w.alone(OpKind::Rmdir, "a");
  assert_posix_rebase_oracle(h, &increment(w, 1, 405), "2C nested rmdir");

  // 4. Chained regular-file renames (Case 2B) + 3-step chain
  let h = oracle_head(|d| {
    for (p, b) in [("a", b"AAAA"), ("c", b"CCCC"), ("d", b"DDDD")] {
      d.alone(OpKind::Create, p);
      d.content(OpKind::Insert, p, 0, b);
    }
  });
  let mut w = Draft::default();
  w.naming(OpKind::Rename, "b", "a");
  w.naming(OpKind::Rename, "a", "c");
  w.naming(OpKind::Rename, "c", "d");
  assert_posix_rebase_oracle(h, &increment(w, 1, 406), "2B 3-chain renames");

  // 5. Regular-file 2-swap and 3-swap cycles
  let seed_abc = |d: &mut Draft| {
    for (p, b) in [("a", b"AAAA"), ("b", b"BBBB"), ("c", b"CCCC")] {
      d.alone(OpKind::Create, p);
      d.content(OpKind::Insert, p, 0, b);
    }
  };
  let mut w2 = Draft::default();
  w2.naming(OpKind::Rename, "b", "a");
  w2.naming(OpKind::Rename, "a", "b");
  assert_posix_rebase_oracle(
    oracle_head(seed_abc),
    &increment(w2, 1, 407),
    "2-swap cycle",
  );
  let mut w3 = Draft::default();
  w3.naming(OpKind::Rename, "b", "a");
  w3.naming(OpKind::Rename, "c", "b");
  w3.naming(OpKind::Rename, "a", "c");
  assert_posix_rebase_oracle(
    oracle_head(seed_abc),
    &increment(w3, 1, 408),
    "3-swap cycle",
  );
}

fn assert_posix_oracle_link_and_move_matrix() {
  use crate::ops_doc::NodeOrigin;
  // 6. Mkdir + Link(Base) inside new dir + Unlink target
  let h = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"OLD");
    d.alone(OpKind::Create, "d");
    d.content(OpKind::Insert, "d", 0, b"file");
  });
  let mut w = Draft::default();
  w.alone(OpKind::Unlink, "d");
  w.alone(OpKind::Mkdir, "d");
  draft_link(&mut w, "d/l", "a", NodeOrigin::Base);
  w.alone(OpKind::Unlink, "a");
  assert_posix_rebase_oracle(h, &increment(w, 1, 409), "unlink+mkdir+base-link+unlink");

  // 7. Made hardlinks on recreated file (Cases 3A & 3B) + existing survivor
  let seed_made = |d: &mut Draft| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"OLD");
    draft_link(d, "k", "a", NodeOrigin::Made);
  };
  let mut w3a = Draft::default();
  w3a.alone(OpKind::Unlink, "a");
  w3a.alone(OpKind::Create, "a");
  w3a.content(OpKind::Insert, "a", 0, b"NEW");
  draft_link(&mut w3a, "l", "a", NodeOrigin::Made);
  assert_posix_rebase_oracle(
    oracle_head(seed_made),
    &increment(w3a, 1, 410),
    "3A made link + survivor",
  );
  let mut w3b = Draft::default();
  w3b.naming(OpKind::Rename, "b", "a");
  w3b.alone(OpKind::Create, "a");
  w3b.content(OpKind::Insert, "a", 0, b"NEW");
  draft_link(&mut w3b, "l", "a", NodeOrigin::Made);
  assert_posix_rebase_oracle(
    oracle_head(seed_made),
    &increment(w3b, 1, 411),
    "3B rename+create+made link",
  );

  // 8. Rename child out of dir + Rmdir dir + Create regular file at dir + Mkdir new dir + Rename into it
  let h = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "a");
    d.alone(OpKind::Create, "a/x");
    d.content(OpKind::Insert, "a/x", 0, b"moved");
  });
  let mut w = Draft::default();
  w.alone(OpKind::Mkdir, "b");
  w.naming(OpKind::Rename, "b/x", "a/x");
  w.alone(OpKind::Rmdir, "a");
  w.alone(OpKind::Create, "a");
  w.content(OpKind::Insert, "a", 0, b"nowfile");
  assert_posix_rebase_oracle(h, &increment(w, 1, 412), "mkdir+rename-out+rmdir+create");
}

fn try_posix(local: &mut PosixFs, op: &crate::increment::VolumeOp) -> bool {
  local.apply_op(op, &BTreeMap::new()).is_ok()
}

fn same_posix_file(local: &PosixFs, a: &str, b: &str) -> bool {
  matches!(
    (local.entries.get(a), local.entries.get(b)),
    (Some(PosixEntry::File(i1)), Some(PosixEntry::File(i2))) if i1 == i2
  )
}

fn push_random_posix_op_base_link_and_dirs(
  draft: &mut Draft,
  local: &mut PosixFs,
  touched: &mut BTreeSet<String>,
  idx: usize,
  (kind, target, dst_dir): (u8, &str, &str),
) {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;
  match kind {
    11 if matches!(local.entries.get(target), Some(PosixEntry::File(_)))
      && try_posix(
        local,
        &VolumeOp::Link {
          path: format!("{dst_dir}/lb{idx}"),
          target: target.into(),
        },
      ) =>
    {
      draft_link(
        draft,
        &format!("{dst_dir}/lb{idx}"),
        target,
        NodeOrigin::Base,
      );
      touched.insert(format!("{dst_dir}/lb{idx}"));
    }
    12 if !touched.contains("d2/y")
      && !touched.contains("d2")
      && try_posix(
        local,
        &VolumeOp::Unlink {
          path: "d2/y".into(),
        },
      )
      && try_posix(local, &VolumeOp::Rmdir { path: "d2".into() })
      && try_posix(local, &VolumeOp::Mkdir { path: "d2".into() }) =>
    {
      draft.alone(OpKind::Unlink, "d2/y");
      draft.alone(OpKind::Rmdir, "d2");
      draft.alone(OpKind::Mkdir, "d2");
      touched.insert("d2/y".to_owned());
      touched.insert("d2".to_owned());
    }
    13 if !touched.contains("d/x")
      && !touched.contains("d/hb2")
      && !touched.contains("d")
      && try_posix(local, &VolumeOp::Unlink { path: "d/x".into() })
      && try_posix(
        local,
        &VolumeOp::Unlink {
          path: "d/hb2".into(),
        },
      )
      && try_posix(local, &VolumeOp::Rmdir { path: "d".into() })
      && try_posix(local, &VolumeOp::Mkdir { path: "d".into() }) =>
    {
      draft.alone(OpKind::Unlink, "d/x");
      draft.alone(OpKind::Unlink, "d/hb2");
      draft.alone(OpKind::Rmdir, "d");
      draft.alone(OpKind::Mkdir, "d");
      touched.insert("d/x".to_owned());
      touched.insert("d/hb2".to_owned());
      touched.insert("d".to_owned());
    }
    14 if !touched.contains("a")
      && try_posix(local, &VolumeOp::Unlink { path: "a".into() })
      && try_posix(local, &VolumeOp::Mkdir { path: "a".into() }) =>
    {
      draft.alone(OpKind::Unlink, "a");
      draft.alone(OpKind::Mkdir, "a");
      draft_link(draft, "a/k", "a", NodeOrigin::Base);
      touched.insert("a".to_owned());
      touched.insert("a/k".to_owned());
    }
    _ if matches!(local.entries.get(target), Some(PosixEntry::File(_)))
      && try_posix(
        local,
        &VolumeOp::Link {
          path: format!("lb{idx}"),
          target: target.into(),
        },
      ) =>
    {
      draft_link(draft, &format!("lb{idx}"), target, NodeOrigin::Base);
    }
    _ => {}
  }
}

fn push_random_posix_op_hi(
  draft: &mut Draft,
  local: &mut PosixFs,
  (created_c, written, touched): (bool, &mut BTreeSet<String>, &mut BTreeSet<String>),
  idx: usize,
  (kind, a, b): (u8, &str, &str),
) {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;
  match kind {
    5 if try_posix(local, &VolumeOp::Mkdir { path: "m".into() })
      && try_posix(local, &VolumeOp::Create { path: "m/f".into() }) =>
    {
      draft.alone(OpKind::Mkdir, "m");
      draft.alone(OpKind::Create, "m/f");
      draft.content(OpKind::Insert, "m/f", 0, b"MM");
      touched.insert("m".to_owned());
      touched.insert("m/f".to_owned());
    }
    6 if try_posix(
      local,
      &VolumeOp::Symlink {
        path: "s2".into(),
        target: a.into(),
      },
    ) =>
    {
      draft.naming(OpKind::Symlink, "s2", a);
      touched.insert("s2".to_owned());
    }
    7 if created_c
      && try_posix(
        local,
        &VolumeOp::Link {
          path: format!("lm{idx}"),
          target: "c".into(),
        },
      ) =>
    {
      draft_link(draft, &format!("lm{idx}"), "c", NodeOrigin::Made);
    }
    8 if !touched.contains("b")
      && !touched.contains("hb")
      && try_posix(local, &VolumeOp::Unlink { path: "b".into() })
      && try_posix(local, &VolumeOp::Mkdir { path: "b".into() })
      && try_posix(
        local,
        &VolumeOp::Rename {
          from: "hb".into(),
          to: "b/k".into(),
        },
      ) =>
    {
      draft.alone(OpKind::Unlink, "b");
      draft.alone(OpKind::Mkdir, "b");
      draft.naming(OpKind::Rename, "b/k", "hb");
      touched.insert("b".to_owned());
      touched.insert("hb".to_owned());
      touched.insert("b/k".to_owned());
    }
    9 if !touched.contains("a")
      && try_posix(
        local,
        &VolumeOp::Rename {
          from: "a".into(),
          to: "r_ed".into(),
        },
      )
      && written.insert("r_ed".to_owned()) =>
    {
      draft.naming(OpKind::Rename, "r_ed", "a");
      draft.content(OpKind::Overwrite, "r_ed", 0, b"PQ");
      touched.insert("a".to_owned());
      touched.insert("r_ed".to_owned());
    }
    10 if !touched.contains("hb")
      && try_posix(
        local,
        &VolumeOp::Rename {
          from: "hb".into(),
          to: "h_ed".into(),
        },
      )
      && written.insert("h_ed".to_owned()) =>
    {
      draft.naming(OpKind::Rename, "h_ed", "hb");
      draft.content(OpKind::Insert, "h_ed", 0, b"NO");
      touched.insert("hb".to_owned());
      touched.insert("h_ed".to_owned());
    }
    _ => {
      let dst_dir = if b == "d2" || b == "d2/y" { "d2" } else { "d" };
      push_random_posix_op_base_link_and_dirs(draft, local, touched, idx, (kind, a, dst_dir));
    }
  }
}

fn push_random_posix_op(
  draft: &mut Draft,
  local: &mut PosixFs,
  (created_c, written, touched): (&mut bool, &mut BTreeSet<String>, &mut BTreeSet<String>),
  idx: usize,
  (kind, p1, p2): (u8, usize, usize),
) {
  use crate::increment::VolumeOp;
  let pool = ["a", "b", "c", "d", "d/x", "hb", "d/hb2", "d2", "d2/y", "ha"];
  let a = pool[p1];
  let b = pool[p2];
  match kind {
    0 if try_posix(local, &VolumeOp::Create { path: "c".into() }) => {
      draft.alone(OpKind::Create, "c");
      draft.content(OpKind::Insert, "c", 0, b"CCCC");
      touched.insert("c".to_owned());
      *created_c = true;
    }
    1 if !touched.contains(a) && try_posix(local, &VolumeOp::Unlink { path: a.into() }) => {
      draft.alone(OpKind::Unlink, a);
      touched.insert(a.to_owned());
    }
    2 if !touched.contains("d/x")
      && !touched.contains("d/hb2")
      && !touched.contains("d")
      && try_posix(local, &VolumeOp::Unlink { path: "d/x".into() })
      && try_posix(
        local,
        &VolumeOp::Unlink {
          path: "d/hb2".into(),
        },
      )
      && try_posix(local, &VolumeOp::Rmdir { path: "d".into() }) =>
    {
      draft.alone(OpKind::Unlink, "d/x");
      draft.alone(OpKind::Unlink, "d/hb2");
      draft.alone(OpKind::Rmdir, "d");
      touched.insert("d/x".to_owned());
      touched.insert("d/hb2".to_owned());
      touched.insert("d".to_owned());
    }
    3 if a != b
      && a != "d"
      && b != "d"
      && a != "d2"
      && b != "d2"
      && !same_posix_file(local, a, b)
      && !touched.contains(a)
      && try_posix(
        local,
        &VolumeOp::Rename {
          from: a.into(),
          to: b.into(),
        },
      ) =>
    {
      draft.naming(OpKind::Rename, b, a);
      touched.insert(a.to_owned());
      touched.insert(b.to_owned());
    }
    4 if matches!(local.entries.get(a), Some(PosixEntry::File(_)))
      && written.insert(a.to_owned()) =>
    {
      draft.content(OpKind::Overwrite, a, 0, b"ZZ");
      touched.insert(a.to_owned());
    }
    _ => push_random_posix_op_hi(
      draft,
      local,
      (*created_c, written, touched),
      idx,
      (kind, a, b),
    ),
  }
}

/// Round-21 `R20-P3` (executable POSIX-tree + rebase-journal replay oracle): Do run BOTH a
/// comprehensive deterministic edge-case matrix (Cases 2A/2B/2C, 2/3-file swap cycles,
/// `Mkdir`+`Create`/`Rename`/`Link(Base)`+`Unlink`, `Made` hardlinks on recreated files, dir->file,
/// file->dir, recreated dirs, symlink/hardlink chains & swaps) AND a 128-case randomized proptest
/// generator (upgraded in Round 23 `R22-S2` with hardlink+vacate/mkdir+rename+post-rename-edits
/// and strict `PosixFs::apply_write`, and in Round 24 `R23-P1`–`R23-P3`/`R23-S4` with raw
/// `NodeOrigin::Base` hardlinks, multi-dir `Rmdir`/`Mkdir`, multi-alias hardlinks, handed+refilled
/// writes, and zero-cycle fallback non-vacuity) through `assert_posix_rebase_oracle`. Expect:
/// every rebase and rebase_parts journal replays step-by-step on strict `PosixFs` with zero
/// `ENOTEMPTY`/`ENOTDIR`/`ENOENT`/`EEXIST`/`EISDIR`/missing-bytes errors, zero cycle fallbacks,
/// and matches `Green::submit` byte-for-byte, symlink-for-symlink, dir-for-dir, and
/// hardlink-equivalence-class for equivalence-class.
#[test]
fn round21_r20_p3_posix_rebase_journal_oracle_matrix_and_proptest() {
  assert_posix_oracle_dir_and_rename_matrix();
  assert_posix_oracle_link_and_move_matrix();

  let mut runner = TestRunner::new(slates_test_seeds::unseeded(Config {
    cases: slates_test_seeds::cases(128),
    ..Config::default()
  }));
  let strat = prop::collection::vec((0u8..16, 0usize..10, 0usize..10), 1..9);
  let res = runner.run(&strat, |ops| {
    let head = oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAAA");
      draft_link(d, "ha", "a", crate::ops_doc::NodeOrigin::Made);
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBBB");
      draft_link(d, "hb", "b", crate::ops_doc::NodeOrigin::Made);
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/x");
      d.content(OpKind::Insert, "d/x", 0, b"DDDD");
      draft_link(d, "d/hb2", "b", crate::ops_doc::NodeOrigin::Made);
      d.alone(OpKind::Mkdir, "d2");
      d.alone(OpKind::Create, "d2/y");
      d.content(OpKind::Insert, "d2/y", 0, b"YYYY");
      d.naming(OpKind::Symlink, "s", "a");
    });
    let mut local = PosixFs::from_green(&head);
    let mut draft = Draft::default();
    let mut created_c = false;
    let mut written = BTreeSet::new();
    let mut touched = BTreeSet::new();
    for (idx, op) in ops.into_iter().enumerate() {
      push_random_posix_op(
        &mut draft,
        &mut local,
        (&mut created_c, &mut written, &mut touched),
        idx,
        op,
      );
    }
    let inc = increment(draft, 1, 500);
    assert_posix_rebase_oracle(head, &inc, "proptest-posix-rebase");
    Ok(())
  });
  if let Err(err) = res {
    panic!("POSIX rebase oracle failed: {err}");
  }
}

/// Round-22 `R21-P1` (hardlink+rename cycles and chained renames in `in_replay_order`): Do rebase
/// and submit (1) the 4-op cycle `Rename(a->c) + Rename(b->d) + Link(a->Base(b)) +
/// Link(b->Base(a))` and (2) chained renames `Rename(b->c) + Rename(a->b) + Link(x->Base(a)) +
/// Link(y->Base(b))`. Expect: both `rebase` and `rebase_establishing_parts` replay on strict
/// `PosixFs` matching `Green::submit` byte-for-byte and inode-for-inode with zero corruption.
#[test]
fn round22_r21_p1_hardlink_rename_cycles_and_chains_preserve_content_and_inodes() {
  use crate::ops_doc::NodeOrigin;
  let h1 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w1 = Draft::default();
  w1.naming(OpKind::Rename, "c", "a");
  w1.naming(OpKind::Rename, "d", "b");
  draft_link(&mut w1, "a", "b", NodeOrigin::Base);
  draft_link(&mut w1, "b", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h1, &increment(w1, 1, 601), "R21-P1 4-op cycle");

  let h2 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w2 = Draft::default();
  w2.naming(OpKind::Rename, "c", "b");
  w2.naming(OpKind::Rename, "b", "a");
  draft_link(&mut w2, "x", "a", NodeOrigin::Base);
  draft_link(&mut w2, "y", "b", NodeOrigin::Base);
  assert_posix_rebase_oracle(h2, &increment(w2, 1, 602), "R21-P1 chained rename");
}

/// Round-22 `R21-P2` (`break_rename_cycles` preserves hardlink inode identity and post-rename
/// edits on swap cycles): Do run single-linked, double-linked, double-linked + edited, 3-way
/// all-linked, and same-increment `Base`-linked swap cycles through `assert_posix_rebase_oracle`.
/// Expect: every hardlink equivalence class and every edited byte matches `Green::submit` across
/// both `rebase` and `rebase_establishing_parts`.
#[test]
fn round22_r21_p2_swap_cycle_preserves_hardlink_inodes_and_post_rename_edits() {
  use crate::ops_doc::NodeOrigin;
  // 1. Single hardlink hb -> b
  let h1 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
    draft_link(d, "hb", "b", NodeOrigin::Made);
  });
  let mut w1 = Draft::default();
  w1.naming(OpKind::Rename, "b", "a");
  w1.naming(OpKind::Rename, "a", "b");
  assert_posix_rebase_oracle(h1, &increment(w1, 1, 611), "R21-P2 single link swap");

  // 2. Double hardlinks ha -> a, hb -> b (forces LinkFromSurvivor) + post-rename edits
  let h2 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
    draft_link(d, "ha", "a", NodeOrigin::Made);
    draft_link(d, "hb", "b", NodeOrigin::Made);
  });
  let mut w2 = Draft::default();
  w2.naming(OpKind::Rename, "b", "a");
  w2.naming(OpKind::Rename, "a", "b");
  w2.content(OpKind::Overwrite, "a", 0, b"X");
  w2.content(OpKind::Overwrite, "b", 0, b"Y");
  assert_posix_rebase_oracle(h2, &increment(w2, 1, 612), "R21-P2 double link swap+edits");

  // 3. 3-cycle with hardlinks on all three nodes
  let h3 = oracle_head(|d| {
    for (p, l, b) in [
      ("a", "ha", b"AAA"),
      ("b", "hb", b"BBB"),
      ("c", "hc", b"CCC"),
    ] {
      d.alone(OpKind::Create, p);
      d.content(OpKind::Insert, p, 0, b);
      draft_link(d, l, p, NodeOrigin::Made);
    }
  });
  let mut w3 = Draft::default();
  w3.naming(OpKind::Rename, "b", "a");
  w3.naming(OpKind::Rename, "c", "b");
  w3.naming(OpKind::Rename, "a", "c");
  assert_posix_rebase_oracle(h3, &increment(w3, 1, 613), "R21-P2 3-cycle all linked");

  // 4. Swap cycle with new Base hardlinks created in the same increment
  let h4 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w4 = Draft::default();
  w4.naming(OpKind::Rename, "b", "a");
  w4.naming(OpKind::Rename, "a", "b");
  draft_link(&mut w4, "xa", "a", NodeOrigin::Base);
  draft_link(&mut w4, "xb", "b", NodeOrigin::Base);
  assert_posix_rebase_oracle(h4, &increment(w4, 1, 614), "R21-P2 new Base links swap");
}

/// Round-22 `R21-P3`, `R21-S3`, `R21-S4` (`CopyTree` parent `Mkdir` ordering, strict `PosixFs`
/// `Copy` & `Mknod`, and internal copied-tree hardlinks marked `made = true`): Do replay (1)
/// `compose_volume [Mkdir("parent"), Copy(src -> parent/dst)]` where `src` contains an internal
/// hardlink `src/hl -> src/f`, and (2) `Mkdir("dev") + Mknod("dev/fifo", Fifo)`. Expect: strict
/// `PosixFs` accepts every op with zero `ENOENT`, matches `Green::submit` byte/inode/special
/// state, and `copy_link_effects` marks internal copied hardlinks `made = true`.
#[test]
fn round22_r21_p3_s3_s4_copytree_parent_mkdir_mknod_and_internal_copied_hardlinks() {
  use super::Effect;
  use crate::increment::{Base, VolumeOp, compose_volume};
  use crate::ops_doc::NodeOrigin;
  use crate::special::{SpecialKind, SpecialNode};
  let mut g = Green::new();
  let mut seed = Draft::default();
  seed.alone(OpKind::Mkdir, "src");
  seed.alone(OpKind::Create, "src/f");
  seed.content(OpKind::Insert, "src/f", 0, b"HELLO");
  draft_link(&mut seed, "src/hl", "src/f", NodeOrigin::Made);
  assert_eq!(
    g.submit(&increment(seed, 0, 621)),
    Outcome::Accepted { version: 1 }
  );

  // Verify R21-S4 directly: internal copied-tree hardlinks carry `made = true`.
  let copy_fx = vec![Effect::CopyTree {
    dst: "parent/dst".to_owned(),
    from: "src".to_owned(),
    version: 1,
    replace: false,
    fix: None,
  }];
  let link_fx = g.copy_link_effects(&copy_fx);
  assert!(
    link_fx.iter().any(
      |fx| matches!(fx, Effect::Hardlink(p, t, true) if p == "parent/dst/hl" && t == "parent/dst/f")
    ),
    "internal copied hardlink must carry made = true"
  );

  let mut base = Base::default();
  base.dirs.push("src".to_owned());
  base.files.push(("src/f".to_owned(), 5));
  base
    .hardlinks
    .push(("src/hl".to_owned(), "src/f".to_owned()));
  let doc = compose_volume(
    &base,
    &[
      VolumeOp::Mkdir {
        path: "parent".to_owned(),
      },
      VolumeOp::Copy {
        from: "src".to_owned(),
        to: "parent/dst".to_owned(),
        version: 1,
        replace: false,
      },
    ],
  )
  .expect("compose_volume");
  let mut id = [0u8; 32];
  id[0] = 222;
  let inc = Increment {
    id,
    base: 1,
    doc,
    post_state: Vec::new(),
    evidence: Vec::new(),
    named: Default::default(),
  };
  assert_posix_rebase_oracle(g, &inc, "R21-P3/S3/S4 mkdir+copy with internal hardlink");

  // Strict PosixFs verification of Mknod under a newly created parent directory.
  let h_dev = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"A");
  });
  let fifo = SpecialNode {
    kind: SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let payload = fifo.encode();
  let mut w_dev = Draft::default();
  w_dev.alone(OpKind::Mkdir, "dev");
  w_dev.content(OpKind::Mknod, "dev/fifo", 0, &payload);
  let inc_dev = increment(w_dev, 1, 623);
  assert_posix_rebase_oracle(h_dev, &inc_dev, "R21-S3 mkdir+mknod");
}

fn seed_r21_p4_xy() -> Green {
  use crate::ops_doc::NodeOrigin;
  let mut g = Green::new();
  let mut d1 = Draft::default();
  for (p, b) in [("x", b"XX"), ("y", b"YY"), ("c", b"CC")] {
    d1.alone(OpKind::Create, p);
    d1.content(OpKind::Insert, p, 0, b);
  }
  assert_eq!(
    g.submit(&increment(d1, 0, 631)),
    Outcome::Accepted { version: 1 }
  );
  let mut d2 = Draft::default();
  draft_link(&mut d2, "a", "x", NodeOrigin::Base);
  draft_link(&mut d2, "b", "y", NodeOrigin::Base);
  assert_eq!(
    g.submit(&increment(d2, 1, 632)),
    Outcome::Accepted { version: 2 }
  );
  g
}

fn assert_rebase_and_submit_rename_rename(green: &mut Green, inc: &Increment, dst: &str) {
  assert!(matches!(
    green.rebase(inc),
    Rebased::Conflict { ref windows }
      if windows
        .iter()
        .any(|w| w.path == dst && w.class == MergeConflictClass::RenameRename)
  ));
  assert_rename_rename_conflict(green, inc, dst);
}

/// Round-22 `R21-P4` (stale retargeted hardlink sources refused in `merge_rename` while preserving
/// `NodeMoves` repoints): Do (1) directly retarget `Link(a -> y)` over `a -> x` and submit stale
/// `Rename(a -> b)` (`b -> y`) and `Rename(a -> c)`, (2) overwrite `a` with `Made` hardlink to a
/// recreated `x` and submit stale `Rename(a -> c)`, and (3) positive control: rename `x -> z`
/// (repointing `a -> z` via `NodeMoves`) and submit stale `Rename(a -> c)`. Expect: (1) and (2)
/// refuse `RenameRename` on both `submit` and `rebase`, while (3) succeeds (`A-646` parity).
#[test]
fn round22_r21_p4_merge_rename_refuses_stale_retargeted_hardlink_and_preserves_repoint() {
  use crate::ops_doc::NodeOrigin;

  // 1. Direct retarget `Link(a -> y)` without `Unlink(a)`
  let mut g1 = seed_r21_p4_xy();
  let mut retarget = Draft::default();
  draft_link(&mut retarget, "a", "y", NodeOrigin::Base);
  assert_eq!(
    g1.submit(&increment(retarget, 2, 633)),
    Outcome::Accepted { version: 3 }
  );
  for (dst, tag) in [("b", 634), ("c", 635)] {
    let mut ren = Draft::default();
    ren.naming(OpKind::Rename, dst, "a");
    assert_rebase_and_submit_rename_rename(&mut g1, &increment(ren, 2, tag), dst);
  }

  // 2. Retarget `Link(a -> x, Made)` over existing `a -> x` after recreating `x`
  let mut g2 = seed_r21_p4_xy();
  let mut recreate = Draft::default();
  recreate.alone(OpKind::Unlink, "x");
  recreate.alone(OpKind::Create, "x");
  recreate.content(OpKind::Insert, "x", 0, b"NEWX");
  draft_link(&mut recreate, "a", "x", NodeOrigin::Made);
  assert_eq!(
    g2.submit(&increment(recreate, 2, 636)),
    Outcome::Accepted { version: 3 }
  );
  let mut ren2 = Draft::default();
  ren2.naming(OpKind::Rename, "c", "a");
  assert_rebase_and_submit_rename_rename(&mut g2, &increment(ren2, 2, 637), "c");

  // 3. Positive control: `Rename(x -> z)` repoints `a -> z` via NodeMoves -> stale `Rename(a -> c)` accepted
  let mut g3 = seed_r21_p4_xy();
  let mut mv = Draft::default();
  mv.naming(OpKind::Rename, "z", "x");
  assert_eq!(
    g3.submit(&increment(mv, 2, 638)),
    Outcome::Accepted { version: 3 }
  );
  let mut ren3 = Draft::default();
  ren3.naming(OpKind::Rename, "c", "a");
  assert!(matches!(
    g3.submit(&increment(ren3, 2, 639)),
    Outcome::Accepted { version: 4 }
  ));
  assert_eq!(g3.hardlink("c"), Some("z"));
  assert_eq!(g3.hardlink("a"), None);
}

fn seed_cleared_same_file_head() -> Green {
  use crate::ops_doc::NodeOrigin;
  oracle_head(|d| {
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
    draft_link(d, "a", "b", NodeOrigin::Made);
    draft_link(d, "c", "b", NodeOrigin::Made);
  })
}

/// Round-22 `R21-P5` (cleared-destination same-file renames across `submit`, `rebase`,
/// `rebase_establishing_parts`, and `judge_computed`): Do run (A) `Rename(b->d) + Rename(a->b)`,
/// (B) `Unlink(b) + Rename(a->b)` (+ variants with `Create(a)` and `Link(a->Base(b))`), (C)
/// `Unlink(a) + Rename(b->a) + SetMode(a)` and `Rename(a->d) + Rename(b->a)`, and (D) multi-hop
/// `Unlink(b) + Rename(a->b) + Rename(c->a)` plus `judge_computed` parity. Expect: every variant
/// executes on strict `PosixFs` matching `Green::submit` and `judge_computed` matches `submit`.
#[test]
fn round22_r21_p5_cleared_destination_same_file_renames_submit_rebase_and_computed() {
  use crate::ops_doc::NodeOrigin;

  // Subcase A: Rename(b -> d) + Rename(a -> b)
  let mut wa = Draft::default();
  wa.naming(OpKind::Rename, "d", "b");
  wa.naming(OpKind::Rename, "b", "a");
  let inc_a = increment(wa, 1, 641);
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &inc_a,
    "R21-P5a rename+rename",
  );

  // Subcase B: Unlink(b) + Rename(a -> b), plus Create(a) and Link(a -> Base(b))
  let mut wb1 = Draft::default();
  wb1.alone(OpKind::Unlink, "b");
  wb1.naming(OpKind::Rename, "b", "a");
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &increment(wb1, 1, 642),
    "R21-P5b unlink+rename",
  );

  let mut wb2 = Draft::default();
  wb2.alone(OpKind::Unlink, "b");
  wb2.naming(OpKind::Rename, "b", "a");
  wb2.alone(OpKind::Create, "a");
  wb2.content(OpKind::Insert, "a", 0, b"NEW");
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &increment(wb2, 1, 643),
    "R21-P5b2 unlink+rename+create",
  );

  let mut wb3 = Draft::default();
  wb3.alone(OpKind::Unlink, "b");
  wb3.naming(OpKind::Rename, "b", "a");
  draft_link(&mut wb3, "a", "b", NodeOrigin::Base);
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &increment(wb3, 1, 644),
    "R21-P5b3 unlink+rename+relink",
  );

  // Subcase C: Unlink(a) + Rename(b -> a) + SetMode(a) AND Rename(a -> d) + Rename(b -> a)
  let mut wc1 = Draft::default();
  wc1.alone(OpKind::Unlink, "a");
  wc1.naming(OpKind::Rename, "a", "b");
  wc1.op(OpKind::SetMode, "a", (0, 0o755, u64::MAX));
  let inc_c1 = increment(wc1, 1, 645);
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &inc_c1,
    "R21-P5c1 unlink(link)+rename(file->link)+mode",
  );
  let mut gc1 = seed_cleared_same_file_head();
  assert!(matches!(gc1.submit(&inc_c1), Outcome::Accepted { .. }));
  assert_eq!(gc1.mode("a"), Some(0o755));

  let mut wc2 = Draft::default();
  wc2.naming(OpKind::Rename, "d", "a");
  wc2.naming(OpKind::Rename, "a", "b");
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &increment(wc2, 1, 646),
    "R21-P5c2 rename(link->d)+rename(file->link)",
  );

  // Subcase D: Multi-hop chain Unlink(b) + Rename(a -> b) + Rename(c -> a) + judge_computed parity
  let mut wd = Draft::default();
  wd.alone(OpKind::Unlink, "b");
  wd.naming(OpKind::Rename, "b", "a");
  wd.naming(OpKind::Rename, "a", "c");
  let inc_d = increment(wd, 1, 647);
  assert_posix_rebase_oracle(
    seed_cleared_same_file_head(),
    &inc_d,
    "R21-P5d multi-hop cleared chain",
  );
  let mut g_live = seed_cleared_same_file_head();
  let mut g_comp = seed_cleared_same_file_head();
  let computed = g_comp.compute(&inc_d).expect("compute");
  let judged = g_comp
    .judge_computed(&inc_d, computed)
    .expect("judge_computed");
  let serial_out = g_live.submit(&inc_d);
  assert_judged_equals_serial(
    &mut g_comp,
    &mut g_live,
    judged,
    serial_out,
    false,
    "R21-P5d multi-hop",
  );
  assert_eq!(g_comp.hardlink("c"), None);
  assert_eq!(g_comp.content_bytes("a"), Some(b"BBB".as_slice()));
  assert_eq!(g_comp.hardlink("b"), Some("a"));
}

fn assert_r22_p1_b1_cases() {
  use crate::ops_doc::NodeOrigin;

  // B1a: HEAD has a="AAA", b->a, c="CCC"; Rename(c->a) + Rename(b->c)
  let h1 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "b", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "c");
    d.content(OpKind::Insert, "c", 0, b"CCC");
  });
  let mut w1 = Draft::default();
  w1.naming(OpKind::Rename, "a", "c");
  w1.naming(OpKind::Rename, "c", "b");
  assert_posix_rebase_oracle(h1, &increment(w1, 1, 701), "R22-P1 B1a mv c a; mv b c");

  // B1b: HEAD has x="XXX", y->x; Unlink(x) + Mkdir(x) + Rename(y->x/k)
  let h2 = oracle_head(|d| {
    d.alone(OpKind::Create, "x");
    d.content(OpKind::Insert, "x", 0, b"XXX");
    draft_link(d, "y", "x", NodeOrigin::Made);
  });
  let mut w2 = Draft::default();
  w2.alone(OpKind::Unlink, "x");
  w2.alone(OpKind::Mkdir, "x");
  w2.naming(OpKind::Rename, "x/k", "y");
  assert_posix_rebase_oracle(
    h2,
    &increment(w2, 1, 702),
    "R22-P1 B1b unlink x; mkdir x; mv y x/k",
  );
}

fn assert_r22_p1_cycle_and_overwrite_cases() {
  use crate::ops_doc::NodeOrigin;

  // T1: Rename(b->a) + Rename(h->b) + Create(h, "NEW") (vacated + occupied alias)
  let h_t1 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "h", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w_t1 = Draft::default();
  w_t1.naming(OpKind::Rename, "a", "b");
  w_t1.naming(OpKind::Rename, "b", "h");
  w_t1.alone(OpKind::Create, "h");
  w_t1.content(OpKind::Insert, "h", 0, b"NEW");
  assert_posix_rebase_oracle(h_t1, &increment(w_t1, 1, 703), "R22-P1 T1 occupied alias");

  // T2: Unlink(a) + Rename(c->h) + Rename(h->c) (retargeting to h would cycle; keeping a is acyclic)
  let h_t2 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "h", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "c");
    d.content(OpKind::Insert, "c", 0, b"CCC");
  });
  let mut w_t2 = Draft::default();
  w_t2.alone(OpKind::Unlink, "a");
  w_t2.naming(OpKind::Rename, "h", "c");
  w_t2.naming(OpKind::Rename, "c", "h");
  assert_posix_rebase_oracle(
    h_t2,
    &increment(w_t2, 1, 704),
    "R22-P1 T2 swap c<->h + unlink a",
  );

  // T7: Unlink(a) + Unlink(b) + Rename(ha->hb) + Rename(hb->ha) (no mutual keep_alive cycle)
  let h_t7 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "ha", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
    draft_link(d, "hb", "b", NodeOrigin::Made);
  });
  let mut w_t7 = Draft::default();
  w_t7.alone(OpKind::Unlink, "a");
  w_t7.alone(OpKind::Unlink, "b");
  w_t7.naming(OpKind::Rename, "hb", "ha");
  w_t7.naming(OpKind::Rename, "ha", "hb");
  assert_posix_rebase_oracle(h_t7, &increment(w_t7, 1, 705), "R22-P1 T7 dual link swap");

  // T8: 3-way rotation Rename(b->a) + Rename(ha->b) + Rename(hb->ha)
  let h_t8 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "ha", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
    draft_link(d, "hb", "b", NodeOrigin::Made);
  });
  let mut w_t8 = Draft::default();
  w_t8.naming(OpKind::Rename, "a", "b");
  w_t8.naming(OpKind::Rename, "b", "ha");
  w_t8.naming(OpKind::Rename, "ha", "hb");
  assert_posix_rebase_oracle(h_t8, &increment(w_t8, 1, 706), "R22-P1 T8 3-way rotation");

  // R22-S1: Direct Hardlink overwrite of alias `b1` without RemoveHardlink + self-link `Unlink(a) + Rename(b2->a)`
  let h_s1 = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "b1", "a", NodeOrigin::Made);
    draft_link(d, "b2", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "x");
    d.content(OpKind::Insert, "x", 0, b"XXX");
  });
  let mut w_s1 = Draft::default();
  w_s1.alone(OpKind::Unlink, "a");
  w_s1.naming(OpKind::Rename, "a", "b2");
  draft_link(&mut w_s1, "b1", "x", NodeOrigin::Base);
  assert_posix_rebase_oracle(
    h_s1,
    &increment(w_s1, 1, 707),
    "R22-S1 direct hardlink overwrite + self-link",
  );

  // R22-S1b: Single alias directly overwritten by Hardlink(b->x) while a is unlinked & recreated via Rename(b->a)
  let h_s1b = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "b", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "x");
    d.content(OpKind::Insert, "x", 0, b"XXX");
  });
  let mut w_s1b = Draft::default();
  w_s1b.alone(OpKind::Unlink, "a");
  w_s1b.alone(OpKind::Mkdir, "a");
  draft_link(&mut w_s1b, "a/k", "a", NodeOrigin::Base);
  draft_link(&mut w_s1b, "b", "x", NodeOrigin::Base);
  assert_posix_rebase_oracle(
    h_s1b,
    &increment(w_s1b, 1, 708),
    "R22-S1b keep_alive wired to occupies direct hardlink overwrite",
  );
}

/// Round-23 `R22-P1` + `R22-S1` (`retarget_base_hardlinks` vacated/occupied alias fallback without
/// introducing 3-way cycles, `pick_self_link_alias` preferring `!occupied`, and `keep_alive` wired
/// to both `vacates` and `occupies`): Do run B1a, B1b, T1, T2, T7, T8, and direct `Hardlink`
/// overwrite variants through `assert_posix_rebase_oracle`. Expect: both `rebase` and
/// `rebase_establishing_parts` execute cleanly on strict `PosixFs` matching `Green::submit`.
#[test]
fn round23_r22_p1_s1_retarget_vacated_hardlinks_and_keep_alive_occupies() {
  assert_r22_p1_b1_cases();
  assert_r22_p1_cycle_and_overwrite_cases();
}

/// Round-23 `R22-P2` (`merge_rename` never silently drops post-rename content ops on hardlink or
/// symlink sources): Do test (1) B2a `Rename(h->dst) + Insert(dst, 0, "NEW")`, (2) B2b
/// `Unlink(a) + Rename(h->a) + Insert(a, 0, "NEW")`, (3) B2c empty file `a` + `Rename(h->dst) +
/// Insert`, (4) `Rename(h->dst) + Overwrite(dst, 0, "X")`, (5) `Rename(sym->dst) + Insert(dst)`,
/// and (6) positive controls: pure hardlink/symlink renames with no content ops still accept, and
/// a stale regular file replaced by a hardlink after `base` still refuses `RenameRename`. Expect:
/// all 5 non-empty post-rename edit cases refuse `TypeChanged` across `submit`, `rebase`, and
/// `judge_computed` (zero silent drops), while pure renames still accept.
#[test]
fn round23_r22_p2_merge_rename_refuses_post_rename_edits_on_hardlink_and_symlink() {
  use crate::ops_doc::NodeOrigin;
  let seed = |bytes: &[u8]| {
    let mut g = Green::new();
    let mut d = Draft::default();
    d.alone(OpKind::Create, "a");
    if !bytes.is_empty() {
      d.content(OpKind::Insert, "a", 0, bytes);
    }
    draft_link(&mut d, "h", "a", NodeOrigin::Made);
    d.naming(OpKind::Symlink, "sym", "a");
    assert_eq!(
      g.submit(&increment(d, 0, 710)),
      Outcome::Accepted { version: 1 }
    );
    g
  };

  let assert_type_changed = |mut g: Green, inc: Increment, dst: &str, label: &str| {
    let reb = g.rebase(&inc);
    assert!(
      matches!(reb, Rebased::Conflict { ref windows } if windows.iter().any(|w| w.path == dst && w.class == MergeConflictClass::TypeChanged)),
      "{label}: rebase expected TypeChanged on {dst}, got {reb:?}"
    );
    let computed = g.compute(&inc).expect("compute");
    let judged = g.judge_computed(&inc, computed).expect("judge_computed");
    let sub = g.submit(&inc);
    assert!(
      matches!(sub, Outcome::Conflict { ref windows } if windows.iter().any(|w| w.path == dst && w.class == MergeConflictClass::TypeChanged)),
      "{label}: submit expected TypeChanged on {dst}, got {sub:?}"
    );
    assert!(
      matches!(judged, Judgment::Conflict { ref windows } if windows.iter().any(|w| w.path == dst && w.class == MergeConflictClass::TypeChanged)),
      "{label}: judge_computed expected TypeChanged on {dst}, got {judged:?}"
    );
  };

  // B2a: Rename(h->dst) + Insert
  let mut w_a = Draft::default();
  w_a.naming(OpKind::Rename, "dst", "h");
  w_a.content(OpKind::Insert, "dst", 0, b"NEW");
  assert_type_changed(seed(b"AAA"), increment(w_a, 1, 711), "dst", "B2a");

  // B2b: Unlink(a) + Rename(h->a) + Insert
  let mut w_b = Draft::default();
  w_b.alone(OpKind::Unlink, "a");
  w_b.naming(OpKind::Rename, "a", "h");
  w_b.content(OpKind::Insert, "a", 0, b"NEW");
  assert_type_changed(seed(b"AAA"), increment(w_b, 1, 712), "a", "B2b");

  // B2c: empty file + Rename(h->dst) + Insert
  let mut w_c = Draft::default();
  w_c.naming(OpKind::Rename, "dst", "h");
  w_c.content(OpKind::Insert, "dst", 0, b"HELLO");
  assert_type_changed(seed(b""), increment(w_c, 1, 713), "dst", "B2c");

  // Overwrite on renamed hardlink
  let mut w_ov = Draft::default();
  w_ov.naming(OpKind::Rename, "dst", "h");
  w_ov.content(OpKind::Overwrite, "dst", 0, b"X");
  assert_type_changed(seed(b"AAA"), increment(w_ov, 1, 714), "dst", "B2 overwrite");

  // Symlink rename + Insert
  let mut w_sym = Draft::default();
  w_sym.naming(OpKind::Rename, "dst", "sym");
  w_sym.content(OpKind::Insert, "dst", 0, b"NOPE");
  assert_type_changed(
    seed(b"AAA"),
    increment(w_sym, 1, 715),
    "dst",
    "symlink+Insert",
  );

  // Positive controls: pure hardlink and symlink renames without content ops still accept.
  let mut g_ok = seed(b"AAA");
  let mut w_ok = Draft::default();
  w_ok.naming(OpKind::Rename, "h2", "h");
  w_ok.naming(OpKind::Rename, "sym2", "sym");
  assert_eq!(
    g_ok.submit(&increment(w_ok, 1, 716)),
    Outcome::Accepted { version: 2 }
  );
  assert_eq!(g_ok.hardlink("h2"), Some("a"));
  assert_eq!(g_ok.symlink("sym2"), Some("a"));
}

/// Round-23 `R22-P3` + `R22-S2` (`Green::rebased_from` retains every `changed` entry written by
/// `VolumeOp::{Overwrite, Insert, Extend}` in `journal`, and strict `PosixFs::apply_write` fails
/// closed on missing bytes instead of zero-filling): Do rebase and replay (1) B3a identical-byte
/// swap cycle, (2) B3b `Unlink(a) + Create(a, SAME)`, and (3) B3c `LinkFromSurvivor` swap + edits
/// producing bytes matching old HEAD. Expect: `changed` retains every journal-written path and
/// strict `PosixFs` replays both `rebase` and `rebase_establishing_parts` cleanly.
#[test]
fn round23_r22_p3_rebased_from_retains_journal_written_paths_and_strict_posix() {
  use crate::ops_doc::NodeOrigin;

  // B3a: Swap identical-byte files a="SAME", b="SAME"
  let h_a = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"SAME");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"SAME");
  });
  let mut w_a = Draft::default();
  w_a.naming(OpKind::Rename, "b", "a");
  w_a.naming(OpKind::Rename, "a", "b");
  assert_posix_rebase_oracle(h_a, &increment(w_a, 1, 720), "R22-P3 B3a identical swap");

  // B3b: Unlink(a) + Create(a, "SAME")
  let h_b = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"SAME");
  });
  let mut w_b = Draft::default();
  w_b.alone(OpKind::Unlink, "a");
  w_b.alone(OpKind::Create, "a");
  w_b.content(OpKind::Insert, "a", 0, b"SAME");
  assert_posix_rebase_oracle(
    h_b,
    &increment(w_b, 1, 721),
    "R22-P3 B3b unlink+create same",
  );

  // B3c: LinkFromSurvivor swap + post-rename edits matching old HEAD bytes
  let h_c = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "ha", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"XAA");
    draft_link(d, "hb", "b", NodeOrigin::Made);
  });
  let mut w_c = Draft::default();
  w_c.naming(OpKind::Rename, "b", "a");
  w_c.naming(OpKind::Rename, "a", "b");
  w_c.content(OpKind::Overwrite, "b", 0, b"X");
  w_c.content(OpKind::Overwrite, "a", 0, b"A");
  assert_posix_rebase_oracle(
    h_c,
    &increment(w_c, 1, 722),
    "R22-P3 B3c LinkFromSurvivor swap+edits",
  );
}

fn assert_r23_p1_b1_cases() {
  use crate::ops_doc::NodeOrigin;

  // B1a: Rename(a->b) + Link(a,b,Base) [no HEAD hardlinks]
  let h_a = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w_a = Draft::default();
  w_a.naming(OpKind::Rename, "b", "a");
  draft_link(&mut w_a, "a", "b", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_a, &increment(w_a, 1, 801), "R23-P1 B1a");

  // B1b: 3-way Rename(a->b) + Rename(b->c) + Link(a,c,Base) [no HEAD hardlinks]
  let h_b = oracle_head(|d| {
    for (p, b) in [("a", b"AAA"), ("b", b"BBB"), ("c", b"CCC")] {
      d.alone(OpKind::Create, p);
      d.content(OpKind::Insert, p, 0, b);
    }
  });
  let mut w_b = Draft::default();
  w_b.naming(OpKind::Rename, "b", "a");
  w_b.naming(OpKind::Rename, "c", "b");
  draft_link(&mut w_b, "a", "c", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_b, &increment(w_b, 1, 802), "R23-P1 B1b");

  // B1c: Unlink(a) + Mkdir(a) + Link(a/k,a,Base) [no HEAD hardlinks] + multi-follower shared inode
  let h_c = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
  });
  let mut w_c = Draft::default();
  w_c.alone(OpKind::Unlink, "a");
  w_c.alone(OpKind::Mkdir, "a");
  draft_link(&mut w_c, "a/k", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_c, &increment(w_c, 1, 803), "R23-P1 B1c");

  // B1d: Dual dir-replace with HEAD hardlink b->a (a/k + b/k share original inode)
  let h_d = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    draft_link(d, "b", "a", NodeOrigin::Made);
  });
  let mut w_d = Draft::default();
  w_d.alone(OpKind::Unlink, "a");
  w_d.alone(OpKind::Mkdir, "a");
  draft_link(&mut w_d, "a/k", "a", NodeOrigin::Base);
  w_d.alone(OpKind::Unlink, "b");
  w_d.alone(OpKind::Mkdir, "b");
  draft_link(&mut w_d, "b/k", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_d, &increment(w_d, 1, 804), "R23-P1 B1d");
}

fn assert_r23_p2_p3_and_coupled_cases() {
  use crate::ops_doc::NodeOrigin;

  // B2: pick_self_link_alias 4-cycle when external alias `z` is acyclic
  let h_b2 = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d");
    d.alone(OpKind::Create, "d/a");
    d.content(OpKind::Insert, "d/a", 0, b"AAA");
    draft_link(d, "d/b1", "d/a", NodeOrigin::Made);
    draft_link(d, "z", "d/a", NodeOrigin::Made);
  });
  let mut w_b2 = Draft::default();
  w_b2.alone(OpKind::Unlink, "d/a");
  w_b2.alone(OpKind::Unlink, "d/b1");
  w_b2.alone(OpKind::Rmdir, "d");
  w_b2.alone(OpKind::Mkdir, "d");
  w_b2.naming(OpKind::Rename, "d/a", "z");
  assert_posix_rebase_oracle(h_b2, &increment(w_b2, 1, 805), "R23-P2 B2");

  // B3: retarget_pending_unhomed greedy 6-cycle when `hz` is acyclic
  let h_b3 = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d");
    d.alone(OpKind::Create, "d/a");
    d.content(OpKind::Insert, "d/a", 0, b"AAA");
    draft_link(d, "d/ha", "d/a", NodeOrigin::Made);
    d.alone(OpKind::Create, "z");
    d.content(OpKind::Insert, "z", 0, b"ZZZ");
    draft_link(d, "hz", "z", NodeOrigin::Made);
  });
  let mut w_b3 = Draft::default();
  w_b3.alone(OpKind::Unlink, "d/a");
  w_b3.alone(OpKind::Rmdir, "d");
  w_b3.alone(OpKind::Mkdir, "d");
  w_b3.alone(OpKind::Unlink, "z");
  w_b3.alone(OpKind::Mkdir, "z");
  w_b3.naming(OpKind::Rename, "d/kz", "hz");
  w_b3.naming(OpKind::Rename, "z/ka", "d/ha");
  assert_posix_rebase_oracle(h_b3, &increment(w_b3, 1, 806), "R23-P3 B3");

  // Coupled 3-inode irreducible cycle (d1/k -> d2/a, d2/k -> d3/a, d3/k -> d1/a)
  let h_3 = oracle_head(|d| {
    for (dir, file, bytes) in [
      ("d1", "d1/a", b"111"),
      ("d2", "d2/a", b"222"),
      ("d3", "d3/a", b"333"),
    ] {
      d.alone(OpKind::Mkdir, dir);
      d.alone(OpKind::Create, file);
      d.content(OpKind::Insert, file, 0, bytes);
    }
  });
  let mut w_3 = Draft::default();
  for (dir, file) in [("d1", "d1/a"), ("d2", "d2/a"), ("d3", "d3/a")] {
    w_3.alone(OpKind::Unlink, file);
    w_3.alone(OpKind::Rmdir, dir);
    w_3.alone(OpKind::Mkdir, dir);
  }
  draft_link(&mut w_3, "d1/k", "d2/a", NodeOrigin::Base);
  draft_link(&mut w_3, "d2/k", "d3/a", NodeOrigin::Base);
  draft_link(&mut w_3, "d3/k", "d1/a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_3, &increment(w_3, 1, 807), "R23 coupled 3-inode cycle");
}

fn assert_r23_materialized_edge_cases() {
  use crate::ops_doc::NodeOrigin;

  // Multi-follower materialized group: both a/k1 and a/k2 must share the exact same inode.
  let h_mf = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.mode("a", 0o755);
    d.attribute("a", "user.k", b"val");
  });
  let mut w_mf = Draft::default();
  w_mf.alone(OpKind::Unlink, "a");
  w_mf.alone(OpKind::Mkdir, "a");
  draft_link(&mut w_mf, "a/k1", "a", NodeOrigin::Base);
  draft_link(&mut w_mf, "a/k2", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_mf, &increment(w_mf, 1, 808), "R23-P1 multi-follower+meta");

  // Materialized Base hardlink directly overwriting an existing HEAD hardlink without RemoveHardlink.
  let h_ov = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "x");
    d.content(OpKind::Insert, "x", 0, b"XXX");
    draft_link(d, "h", "x", NodeOrigin::Made);
  });
  let mut w_ov = Draft::default();
  w_ov.alone(OpKind::Unlink, "a");
  w_ov.alone(OpKind::Mkdir, "a");
  draft_link(&mut w_ov, "a/k", "a", NodeOrigin::Base);
  draft_link(&mut w_ov, "h", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(
    h_ov,
    &increment(w_ov, 1, 809),
    "R23-P1 direct hardlink overwrite",
  );

  // Solvable 3-inode coupled cycle with external alias (zero materialization needed).
  let h_s3 = oracle_head(|d| {
    for (dir, file, bytes) in [
      ("d1", "d1/a", b"111"),
      ("d2", "d2/a", b"222"),
      ("d3", "d3/a", b"333"),
    ] {
      d.alone(OpKind::Mkdir, dir);
      d.alone(OpKind::Create, file);
      d.content(OpKind::Insert, file, 0, bytes);
    }
    draft_link(d, "ext2", "d2/a", NodeOrigin::Made);
  });
  let mut w_s3 = Draft::default();
  for (dir, file) in [("d1", "d1/a"), ("d2", "d2/a"), ("d3", "d3/a")] {
    w_s3.alone(OpKind::Unlink, file);
    w_s3.alone(OpKind::Rmdir, dir);
    w_s3.alone(OpKind::Mkdir, dir);
  }
  w_s3.alone(OpKind::Unlink, "ext2");
  draft_link(&mut w_s3, "d1/k", "d2/a", NodeOrigin::Base);
  draft_link(&mut w_s3, "d2/k", "d3/a", NodeOrigin::Base);
  draft_link(&mut w_s3, "d3/k", "d1/a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_s3, &increment(w_s3, 1, 811), "R23 solvable 3-inode cycle");

  // Swap cycle with Rmdir(d)+Mkdir(d) around one swapped file.
  let h_sw = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d");
    d.alone(OpKind::Create, "d/x");
    d.content(OpKind::Insert, "d/x", 0, b"XXX");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w_sw = Draft::default();
  w_sw.alone(OpKind::Rmdir, "d");
  w_sw.alone(OpKind::Mkdir, "d");
  w_sw.naming(OpKind::Rename, "b", "d/x");
  w_sw.naming(OpKind::Rename, "d/x", "b");
  assert_posix_rebase_oracle(h_sw, &increment(w_sw, 1, 812), "R23 swap+rmdir+mkdir");

  // Materialized SpecialNode (FIFO) with two Base hardlink followers sharing one inode.
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let payload = fifo.encode();
  let h_sp = oracle_head(|d| {
    d.content(OpKind::Mknod, "fifo", 0, &payload);
    d.mode("fifo", 0o640);
  });
  let mut w_sp = Draft::default();
  w_sp.alone(OpKind::Unlink, "fifo");
  w_sp.alone(OpKind::Mkdir, "fifo");
  draft_link(&mut w_sp, "fifo/k1", "fifo", NodeOrigin::Base);
  draft_link(&mut w_sp, "fifo/k2", "fifo", NodeOrigin::Base);
  assert_posix_rebase_oracle(h_sp, &increment(w_sp, 1, 813), "R23 materialized FIFO");
}

/// Round-24 `R23-P1` (`B1a`..`B1d`), `R23-P2` (`B2`), `R23-P3` (`B3`), and coupled 3-inode
/// `Base`-hardlink cycles: Do run all 11 scenarios through `assert_posix_rebase_oracle`. Expect:
/// unified cycle-free resolution produces zero graph cycles, replays cleanly on strict `PosixFs`,
/// and matches `Green::submit` byte-for-byte and inode-for-inode across both `rebase` and
/// `rebase_establishing_parts`.
#[test]
fn round24_r23_p1_p2_p3_base_hardlink_cycles_and_coupled_groups() {
  assert_r23_p1_b1_cases();
  assert_r23_p2_p3_and_coupled_cases();
  assert_r23_materialized_edge_cases();
}

/// Round-24 `R23-S4` (`PosixFs::apply_write` resolves handed+refilled writes via surviving
/// post-journal inode path instead of refilled path bytes): Do seed `a="AAAA"`, `h->a`,
/// `b="BBBB"` and run `Overwrite(h, 0, "XX") + Rename(b -> a)` through
/// `assert_posix_rebase_oracle`. Expect: `PosixFs` writes `"XX"` onto the handed inode so
/// `h="XXAA"` and `a="BBBB"` match `Green::submit` exactly.
#[test]
fn round24_r23_s4_posix_fs_handed_refilled_write() {
  use crate::ops_doc::NodeOrigin;
  let head = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAAA");
    draft_link(d, "h", "a", NodeOrigin::Made);
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBBB");
  });
  let mut w = Draft::default();
  w.content(OpKind::Overwrite, "h", 0, b"XX");
  w.naming(OpKind::Rename, "a", "b");
  assert_posix_rebase_oracle(head, &increment(w, 1, 810), "R23-S4 handed+refilled");
}

/// Round-24b regression: (1) top-level HEAD hardlink `h -> d/g` forced to be the sole acyclic
/// group leader for `d/g` before `Rmdir("d") + Mkdir("d")`, with follower `d/l` chained onto `h`:
/// recomposing and resubmitting the restated journal against HEAD must accept cleanly without a
/// dangling `NodeOrigin::Made("h")` `TypeChanged` refusal; and (2) an irreducible coupled cycle
/// whose materialized group contains both a HEAD hardlink (`d1/h`) and a fresh path (`d1/k`)
/// prefers `d1/k` as the materialized leader so `d1/h` is never recreated as a file.
#[test]
fn round24b_relinked_head_hardlink_follower_and_materialized_leader_recompose() {
  use crate::increment::{VolumeOp, compose_volume_planned};
  use crate::ops_doc::NodeOrigin;

  let head_forced = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d");
    d.alone(OpKind::Create, "d/g");
    d.content(OpKind::Insert, "d/g", 0, b"GGG");
    draft_link(d, "h", "d/g", NodeOrigin::Made);
  });
  let mut w_forced = Draft::default();
  w_forced.alone(OpKind::Unlink, "d/g");
  w_forced.alone(OpKind::Rmdir, "d");
  w_forced.alone(OpKind::Mkdir, "d");
  draft_link(&mut w_forced, "h", "d/g", NodeOrigin::Base);
  draft_link(&mut w_forced, "d/l", "d/g", NodeOrigin::Base);
  let inc_forced = increment(w_forced, 1, 820);
  let Rebased::Rebased {
    version, journal, ..
  } = head_forced.rebase(&inc_forced)
  else {
    panic!("forced leader rebase must accept");
  };
  let (doc, plan) = compose_volume_planned(&head_forced.base_for(version, &journal), &journal)
    .expect("restated journal must recompose cleanly");
  assert!(plan.is_empty(), "pure namespace journal writes no bytes");
  let mut resub = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d");
    d.alone(OpKind::Create, "d/g");
    d.content(OpKind::Insert, "d/g", 0, b"GGG");
    draft_link(d, "h", "d/g", NodeOrigin::Made);
  });
  let resub_inc = Increment {
    id: [0x81; 32],
    base: version,
    doc,
    post_state: Vec::new(),
    evidence: Vec::new(),
    named: Default::default(),
  };
  assert!(
    matches!(resub.submit(&resub_inc), Outcome::Accepted { .. }),
    "resubmitted restated journal must accept without TypeChanged"
  );
  assert_eq!(
    resub.content_bytes(resub.hardlink("d/l").unwrap_or("d/l")),
    Some(b"GGG".as_slice())
  );
  assert_eq!(
    resub.content_bytes(resub.hardlink("h").unwrap_or("h")),
    Some(b"GGG".as_slice())
  );
  assert_posix_rebase_oracle(head_forced, &inc_forced, "R24b forced HEAD-link leader");

  let head_mat = oracle_head(|d| {
    d.alone(OpKind::Mkdir, "d1");
    d.alone(OpKind::Create, "d1/a");
    d.content(OpKind::Insert, "d1/a", 0, b"111");
    draft_link(d, "d1/h", "d1/a", NodeOrigin::Made);
    d.alone(OpKind::Mkdir, "d2");
    d.alone(OpKind::Create, "d2/a");
    d.content(OpKind::Insert, "d2/a", 0, b"222");
  });
  let mut w_mat = Draft::default();
  w_mat.alone(OpKind::Unlink, "d1/a");
  w_mat.alone(OpKind::Unlink, "d1/h");
  w_mat.alone(OpKind::Rmdir, "d1");
  w_mat.alone(OpKind::Mkdir, "d1");
  w_mat.alone(OpKind::Unlink, "d2/a");
  w_mat.alone(OpKind::Rmdir, "d2");
  w_mat.alone(OpKind::Mkdir, "d2");
  draft_link(&mut w_mat, "d1/h", "d2/a", NodeOrigin::Base);
  draft_link(&mut w_mat, "d1/k", "d2/a", NodeOrigin::Base);
  draft_link(&mut w_mat, "d2/k", "d1/a", NodeOrigin::Base);
  let inc_mat = increment(w_mat, 1, 821);
  let Rebased::Rebased {
    journal: mat_journal,
    ..
  } = head_mat.rebase(&inc_mat)
  else {
    panic!("materialized leader rebase must accept");
  };
  assert!(
    !mat_journal
      .iter()
      .any(|op| matches!(op, VolumeOp::Create { path } if path == "d1/h")),
    "materialized leader must prefer non-HEAD-hardlink d1/k over HEAD hardlink d1/h: {mat_journal:?}"
  );
  assert_posix_rebase_oracle(head_mat, &inc_mat, "R24b materialized non-hardlink leader");
}

/// Maps every file and hardlink in `green` to `(bytes, equivalence_class)` for exact resubmission
/// comparison (`A-947` Round-25).
fn green_inode_view(green: &Green) -> BTreeMap<String, (Vec<u8>, BTreeSet<String>)> {
  let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
  for (path, _) in green.files_bytes() {
    groups.entry(path.clone()).or_default().insert(path);
  }
  for (link, home) in green.hardlinks() {
    groups.entry(home.to_owned()).or_default().insert(link);
  }
  let mut out = BTreeMap::new();
  for (home, names) in groups {
    let bytes = green.content_bytes(&home).unwrap_or_default().to_vec();
    for name in &names {
      out.insert(name.clone(), (bytes.clone(), names.clone()));
    }
  }
  out
}

/// Materializes post-rebase file bytes for every file/hardlink in `green` updated by `changed`.
fn files_after_changed(
  green: &Green,
  changed: &BTreeMap<String, Option<Vec<u8>>>,
) -> BTreeMap<String, Vec<u8>> {
  let mut files: BTreeMap<String, Vec<u8>> =
    green.files_bytes().map(|(p, b)| (p, b.to_vec())).collect();
  for (link, home) in green.hardlinks() {
    if let Some(bytes) = green.content_bytes(home) {
      files.insert(link, bytes.to_vec());
    }
  }
  for (path, after) in changed {
    match after {
      Some(bytes) => {
        files.insert(path.clone(), bytes.clone());
      }
      None => {
        files.remove(path);
      }
    }
  }
  files
}

/// Packs one `OpKind::Mknod` payload from `journal` into `post_state`.
fn pack_mknod_op(
  doc: &crate::ops_doc::OpsDoc,
  op: &Op,
  journal: &[crate::increment::VolumeOp],
  post_state: &mut Vec<u8>,
  label: &str,
) {
  let path = doc.paths.path(op.path).expect("mknod path");
  let len = usize::try_from(op.len).expect("mknod len");
  let dst = usize::try_from(op.src).expect("mknod dst");
  let encoded = journal
    .iter()
    .rev()
    .find_map(|vop| match vop {
      crate::increment::VolumeOp::Mknod { path: vp, node, .. } if vp == path => Some(node.encode()),
      _ => None,
    })
    .unwrap_or_else(|| panic!("{label}: missing Mknod node for {path}"));
  assert_eq!(encoded.len(), len, "{label}: mknod len mismatch");
  if post_state.len() < dst + len {
    post_state.resize(dst + len, 0);
  }
  post_state[dst..dst + len].copy_from_slice(&encoded);
}

/// Packs post-state bytes for `doc` according to `plan` from `files` and `journal` xattr/mknod values.
fn pack_post_state(
  doc: &crate::ops_doc::OpsDoc,
  plan: &crate::increment::PostStatePlan,
  files: &BTreeMap<String, Vec<u8>>,
  journal: &[crate::increment::VolumeOp],
  label: &str,
) -> Vec<u8> {
  let mut post_state = Vec::new();
  for op in &doc.ops {
    match op.kind {
      OpKind::Insert | OpKind::Overwrite | OpKind::Extend => {
        let path = doc.paths.path(op.path).expect("op path");
        let from = usize::try_from(*plan.get(&op.src).expect("plan entry")).expect("from");
        let len = usize::try_from(op.len).expect("len");
        let dst = usize::try_from(op.src).expect("dst");
        if post_state.len() < dst + len {
          post_state.resize(dst + len, 0);
        }
        let bytes = files
          .get(path)
          .unwrap_or_else(|| panic!("{label}: missing file '{path}' for post_state"));
        post_state[dst..dst + len].copy_from_slice(&bytes[from..from + len]);
      }
      OpKind::SetXattr => {
        let path = doc.paths.path(op.path).expect("xattr path");
        let name = doc.paths.path(op.at).expect("xattr name");
        let len = usize::try_from(op.len).expect("xattr len");
        let dst = usize::try_from(op.src).expect("xattr dst");
        let value = journal
          .iter()
          .rev()
          .find_map(|vop| match vop {
            crate::increment::VolumeOp::SetXattr {
              path: vp,
              name: vn,
              value,
            } if vp == path && vn == name => Some(value.as_slice()),
            _ => None,
          })
          .unwrap_or_else(|| panic!("{label}: missing xattr value for ({path}, {name})"));
        assert_eq!(value.len(), len, "{label}: xattr len mismatch");
        if post_state.len() < dst + len {
          post_state.resize(dst + len, 0);
        }
        post_state[dst..dst + len].copy_from_slice(value);
      }
      OpKind::Mknod => pack_mknod_op(doc, op, journal, &mut post_state, label),
      _ => {}
    }
  }
  post_state
}

/// Composes `journal` over `head` using `changed` bytes, resubmits to a fresh `make_head()`, and
/// returns the resulting `Green` (`A-947` Round-25).
fn compose_and_submit_journal(
  make_head: impl Fn() -> Green,
  version: u64,
  journal: &[crate::increment::VolumeOp],
  changed: &BTreeMap<String, Option<Vec<u8>>>,
  label: &str,
) -> Green {
  use crate::increment::compose_volume_planned;
  let mut green = make_head();
  let base = green.base_for(version, journal);
  let (doc, plan) = compose_volume_planned(&base, journal)
    .unwrap_or_else(|err| panic!("{label}: compose_volume_planned failed: {err:?}"));
  let files = files_after_changed(&green, changed);
  let post_state = pack_post_state(&doc, &plan, &files, journal, label);
  let inc = Increment {
    id: [0x95; 32],
    base: version,
    doc,
    post_state,
    evidence: Vec::new(),
    named: Default::default(),
  };
  let outcome = green.submit(&inc);
  assert!(
    matches!(
      outcome,
      Outcome::Accepted { .. } | Outcome::Identical { .. }
    ),
    "{label}: resubmit failed: {outcome:?}"
  );
  green
}

/// Runs `assert_posix_rebase_oracle` AND verifies `compose_volume_planned` -> `Green::submit`
/// reproduces `Green::submit(&inc)` byte-for-byte and inode-for-inode (`A-947` Round-25).
fn assert_rebase_posix_and_resubmit(make_head: impl Fn() -> Green, inc: &Increment, label: &str) {
  let mut direct = make_head();
  assert!(
    matches!(direct.submit(inc), Outcome::Accepted { .. }),
    "{label}: direct submit must accept"
  );
  let head = make_head();
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase must accept");
  };
  assert_posix_rebase_oracle(head, inc, label);
  let resub = compose_and_submit_journal(&make_head, version, &journal, &changed, label);
  assert_eq!(
    green_inode_view(&resub),
    green_inode_view(&direct),
    "{label}: resubmitted green diverged from direct submit"
  );
}

/// Round-25 `R24-P1`: Do rebase `B1a` (`Rename(d/a->b)+Rmdir(d)+Mkdir(d)+Rename(b->d/y)`),
/// `B1b` (`B1a` + `Link(l,b,Base)` and inside-dir sibling `Link(d/l,b,Base)`), `B1c`
/// (`Mkdir(a)+Rename(a->a/x)+Link(l,a,Base)`), and `B1d` (`Mkdir(a)+Mkdir(b)+Rename(a->b/x)+
/// Rename(b->a/y)`). Expect: `REPLAY_CYCLE_FALLBACKS == 0`, strict `PosixFs` parity across both
/// `rebase` and `rebase_establishing_parts`, exact bytes/inodes (never 0-byte Stage-4
/// materialization), and clean `compose_volume_planned` -> `Green::submit` round-trip on `B1a`/`B1b`.
#[test]
fn round25_r24_p1_rename_dir_cycles_and_stage1_canonical_homes() {
  use crate::ops_doc::NodeOrigin;
  let make_b1_ab = || {
    oracle_head(|d| {
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/a");
      d.content(OpKind::Insert, "d/a", 0, b"AAA");
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBB");
    })
  };
  let mut w1a = Draft::default();
  w1a.naming(OpKind::Rename, "b", "d/a");
  w1a.alone(OpKind::Rmdir, "d");
  w1a.alone(OpKind::Mkdir, "d");
  w1a.naming(OpKind::Rename, "d/y", "b");
  assert_rebase_posix_and_resubmit(make_b1_ab, &increment(w1a, 1, 901), "R24-P1 B1a");

  for (id, link_path, label) in [
    (902, "l", "R24-P1 B1b outer link"),
    (903, "d/l", "R24-P1 B1b inner-dir link"),
  ] {
    let mut w1b = Draft::default();
    w1b.naming(OpKind::Rename, "b", "d/a");
    w1b.alone(OpKind::Rmdir, "d");
    w1b.alone(OpKind::Mkdir, "d");
    w1b.naming(OpKind::Rename, "d/y", "b");
    draft_link(&mut w1b, link_path, "b", NodeOrigin::Base);
    assert_rebase_posix_and_resubmit(make_b1_ab, &increment(w1b, 1, id), label);
  }

  let h1c = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
  });
  let mut w1c = Draft::default();
  w1c.alone(OpKind::Mkdir, "a");
  w1c.naming(OpKind::Rename, "a/x", "a");
  draft_link(&mut w1c, "l", "a", NodeOrigin::Base);
  assert_posix_rebase_oracle(h1c, &increment(w1c, 1, 904), "R24-P1 B1c");

  let h1d = oracle_head(|d| {
    d.alone(OpKind::Create, "a");
    d.content(OpKind::Insert, "a", 0, b"AAA");
    d.alone(OpKind::Create, "b");
    d.content(OpKind::Insert, "b", 0, b"BBB");
  });
  let mut w1d = Draft::default();
  w1d.alone(OpKind::Mkdir, "a");
  w1d.alone(OpKind::Mkdir, "b");
  w1d.naming(OpKind::Rename, "b/x", "a");
  w1d.naming(OpKind::Rename, "a/y", "b");
  assert_posix_rebase_oracle(h1d, &increment(w1d, 1, 905), "R24-P1 B1d");
}

/// Round-25 `R24-P2` (`B2a`, `B2b`, `B2c`, Codex `recompose.rs`, and write-and-rename over linked
/// base file): Do rebase and compose+resubmit every materialized-leader and file/hardlink
/// transition scenario. Expect: `hx` keeps `"XXX"` on a distinct inode in `B2a` (and under
/// `Create(tmp) + Rename(tmp -> d/x)`), fresh leader `d/y` is chosen in `B2b`, and sole
/// HEAD-hardlink materialized entries (`d/h`, `d1/h`/`d2/h`) compose and resubmit cleanly.
#[test]
fn round25_r24_p2_materialized_leader_and_recompose_preserves_inodes() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  let make_b2a = || {
    oracle_head(|d| {
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/a");
      d.content(OpKind::Insert, "d/a", 0, b"AAA");
      d.alone(OpKind::Create, "d/x");
      d.content(OpKind::Insert, "d/x", 0, b"XXX");
      draft_link(d, "hx", "d/x", NodeOrigin::Made);
    })
  };
  let mut w2a = Draft::default();
  w2a.alone(OpKind::Unlink, "d/a");
  w2a.alone(OpKind::Unlink, "d/x");
  w2a.alone(OpKind::Rmdir, "d");
  w2a.alone(OpKind::Mkdir, "d");
  draft_link(&mut w2a, "d/x", "d/a", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_b2a, &increment(w2a, 1, 910), "R24-P2 B2a");

  // Sibling: write-and-rename over base file with surviving hardlink preserves `hx == "XXX"`.
  let war_journal = [
    VolumeOp::Create { path: "tmp".into() },
    VolumeOp::Insert {
      path: "tmp".into(),
      at: 0,
      len: 3,
    },
    VolumeOp::Rename {
      from: "tmp".into(),
      to: "d/x".into(),
    },
  ];
  let war_changed = BTreeMap::from([("d/x".to_owned(), Some(b"NEW".to_vec()))]);
  let war_green =
    compose_and_submit_journal(make_b2a, 1, &war_journal, &war_changed, "R24-P2 war linked");
  let war_view = green_inode_view(&war_green);
  assert_eq!(
    war_view["d/x"],
    (b"NEW".to_vec(), BTreeSet::from(["d/x".to_owned()]))
  );
  assert_eq!(
    war_view["hx"],
    (b"XXX".to_vec(), BTreeSet::from(["hx".to_owned()]))
  );

  let make_b2b = || {
    oracle_head(|d| {
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/a");
      d.content(OpKind::Insert, "d/a", 0, b"AAA");
      d.alone(OpKind::Create, "d/x");
      d.content(OpKind::Insert, "d/x", 0, b"XXX");
    })
  };
  let mut w2b = Draft::default();
  w2b.alone(OpKind::Unlink, "d/a");
  w2b.alone(OpKind::Unlink, "d/x");
  w2b.alone(OpKind::Rmdir, "d");
  w2b.alone(OpKind::Mkdir, "d");
  draft_link(&mut w2b, "d/x", "d/a", NodeOrigin::Base);
  draft_link(&mut w2b, "d/y", "d/a", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_b2b, &increment(w2b, 1, 911), "R24-P2 B2b");

  let make_b2c = || {
    oracle_head(|d| {
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/a");
      d.content(OpKind::Insert, "d/a", 0, b"AAA");
      d.alone(OpKind::Create, "d/b");
      d.content(OpKind::Insert, "d/b", 0, b"BBB");
      draft_link(d, "d/h", "d/b", NodeOrigin::Made);
    })
  };
  let mut w2c = Draft::default();
  w2c.alone(OpKind::Unlink, "d/a");
  w2c.alone(OpKind::Unlink, "d/b");
  w2c.alone(OpKind::Unlink, "d/h");
  w2c.alone(OpKind::Rmdir, "d");
  w2c.alone(OpKind::Mkdir, "d");
  draft_link(&mut w2c, "d/h", "d/a", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_b2c, &increment(w2c, 1, 912), "R24-P2 B2c");

  for (id, with_old_links) in [(913, false), (914, true)] {
    let make_codex = move || {
      let mut green = Green::new();
      let mut seed = Draft::default();
      for (dir, bytes) in [("d1", b"111"), ("d2", b"222")] {
        seed.alone(OpKind::Mkdir, dir);
        seed.alone(OpKind::Create, &format!("{dir}/a"));
        seed.content(OpKind::Insert, &format!("{dir}/a"), 0, bytes);
        if with_old_links {
          draft_link(
            &mut seed,
            &format!("{dir}/h"),
            &format!("{dir}/a"),
            NodeOrigin::Made,
          );
        }
      }
      assert_eq!(
        green.submit(&increment(seed, 0, 1)),
        Outcome::Accepted { version: 1 }
      );
      let mut other = Draft::default();
      other.alone(OpKind::Create, "independent");
      other.content(OpKind::Insert, "independent", 0, b"u");
      assert_eq!(
        green.submit(&increment(other, 1, 2)),
        Outcome::Accepted { version: 2 }
      );
      green
    };
    let mut work = Draft::default();
    for dir in ["d1", "d2"] {
      work.alone(OpKind::Unlink, &format!("{dir}/a"));
      if with_old_links {
        work.alone(OpKind::Unlink, &format!("{dir}/h"));
      }
      work.alone(OpKind::Rmdir, dir);
      work.alone(OpKind::Mkdir, dir);
    }
    draft_link(&mut work, "d1/h", "d2/a", NodeOrigin::Base);
    draft_link(&mut work, "d2/h", "d1/a", NodeOrigin::Base);
    assert_rebase_posix_and_resubmit(
      make_codex,
      &increment(work, 1, id),
      if with_old_links {
        "R24-P2 codex old_links=true"
      } else {
        "R24-P2 codex old_links=false"
      },
    );
  }
}

/// Round-25 `R24-P3`: Do (1) rebase shrunk proptest case `[(4, 5, 0), (3, 9, 1)]`
/// (`Overwrite("hb", "ZZ") + Rename("ha" -> "b")`), and (2) submit/rebase/`judge_computed`
/// multi-heir handed writes `[(4, 5, 0), (1, 1, 0), (4, 6, 0)]` (`Overwrite("hb") + Unlink("b") +
/// Overwrite("d/hb2")`, including after an intervening unlink of `d/hb2`). Expect: case (1) emits
/// at most one `Unlink("b")` and passes strict `PosixFs` across both rebase paths; case (2)
/// refuses `TypeChanged` consistently across `submit`, `rebase`, and `judge_computed` (never
/// forking one inode into two unlinked files) and matches `submit` after `d/hb2` is unlinked.
#[test]
fn round25_r24_p3_single_unlink_and_multi_heir_handed_write_refusal() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  let make_head = || {
    oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAAA");
      draft_link(d, "ha", "a", NodeOrigin::Made);
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBBB");
      draft_link(d, "hb", "b", NodeOrigin::Made);
      d.alone(OpKind::Mkdir, "d");
      d.alone(OpKind::Create, "d/x");
      d.content(OpKind::Insert, "d/x", 0, b"DDDD");
      draft_link(d, "d/hb2", "b", NodeOrigin::Made);
    })
  };

  let mut w_double = Draft::default();
  w_double.content(OpKind::Overwrite, "hb", 0, b"ZZ");
  w_double.naming(OpKind::Rename, "b", "ha");
  let inc_double = increment(w_double, 1, 920);
  let head = make_head();
  let Rebased::Rebased { journal, .. } = head.rebase(&inc_double) else {
    panic!("R24-P3 shrunk case must rebase");
  };
  let unlink_b_count = journal
    .iter()
    .filter(|op| matches!(op, VolumeOp::Unlink { path } if path == "b"))
    .count();
  assert_eq!(
    unlink_b_count, 1,
    "must emit exactly one Unlink(b): {journal:?}"
  );
  assert_posix_rebase_oracle(head, &inc_double, "R24-P3 [(4,5,0),(3,9,1)]");

  let mut w_multi = Draft::default();
  w_multi.content(OpKind::Overwrite, "hb", 0, b"XX");
  w_multi.alone(OpKind::Unlink, "b");
  w_multi.content(OpKind::Overwrite, "d/hb2", 0, b"YY");
  let inc_multi = increment(w_multi, 1, 921);
  let mut g_serial = make_head();
  let g_copy = make_head();
  let computed = g_copy.compute(&inc_multi).expect("compute");
  let direct_v1 = g_serial.submit(&inc_multi);
  assert!(
    matches!(direct_v1, Outcome::Conflict { .. }),
    "multi-heir handed write must conflict instead of forking inode: {direct_v1:?}"
  );
  assert_posix_rebase_oracle(make_head(), &inc_multi, "R24-P3 multi-heir handed write");

  // Intervening commit unlinks `d/hb2`: verify `judge_computed` stays bit-exact with serial submit.
  let mut unlink_hb2 = Draft::default();
  unlink_hb2.alone(OpKind::Unlink, "d/hb2");
  let inc_v2 = increment(unlink_hb2, 1, 922);
  let mut g_direct = make_head();
  let mut g_computed = make_head();
  assert_eq!(g_direct.submit(&inc_v2), Outcome::Accepted { version: 3 });
  assert_eq!(g_computed.submit(&inc_v2), Outcome::Accepted { version: 3 });
  let judged = g_computed
    .judge_computed(&inc_multi, computed)
    .expect("judge_computed must not refuse position");
  let serial_v2 = g_direct.submit(&inc_multi);
  assert_judged_equals_serial(
    &mut g_computed,
    &mut g_direct,
    judged,
    serial_v2,
    false,
    "R24-P3 multi-heir judge_computed after sibling link removal",
  );
}

/// Round-25 `R24-P4`, `R24-P5`, `R24-P6`: Do compose+submit `B3a`/`B3b` (including 0-byte base
/// file), rebase+compose+resubmit `B4` (`LinkFromSurvivor` swap cycle), and compose+submit
/// `R24-P6` (`Create("a"); Link("l", "a"); Rename("a", "a")`). Expect: every scenario accepts with
/// exact bytes and exact hardlink equivalence classes.
#[test]
fn round25_r24_p4_p5_p6_recompose_made_origin_swap_cycle_and_self_rename() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  for (label, base_bytes, journal, final_bytes) in [
    (
      "R24-P4 B3a",
      &b"FFF"[..],
      vec![
        VolumeOp::Unlink { path: "f".into() },
        VolumeOp::Create { path: "f".into() },
        VolumeOp::Insert {
          path: "f".into(),
          at: 0,
          len: 3,
        },
        VolumeOp::Link {
          path: "l".into(),
          target: "f".into(),
        },
      ],
      &b"NEW"[..],
    ),
    (
      "R24-P4 B3a empty",
      &b""[..],
      vec![
        VolumeOp::Unlink { path: "f".into() },
        VolumeOp::Create { path: "f".into() },
        VolumeOp::Link {
          path: "l".into(),
          target: "f".into(),
        },
      ],
      &b""[..],
    ),
    (
      "R24-P4 B3b",
      &b"FFF"[..],
      vec![
        VolumeOp::Create { path: "tmp".into() },
        VolumeOp::Insert {
          path: "tmp".into(),
          at: 0,
          len: 3,
        },
        VolumeOp::Rename {
          from: "tmp".into(),
          to: "f".into(),
        },
        VolumeOp::Link {
          path: "l".into(),
          target: "f".into(),
        },
      ],
      &b"NEW"[..],
    ),
  ] {
    let make_head = move || {
      oracle_head(|d| {
        d.alone(OpKind::Create, "f");
        if !base_bytes.is_empty() {
          d.content(OpKind::Insert, "f", 0, base_bytes);
        }
      })
    };
    let changed = BTreeMap::from([("f".to_owned(), Some(final_bytes.to_vec()))]);
    let green = compose_and_submit_journal(make_head, 1, &journal, &changed, label);
    let view = green_inode_view(&green);
    let pair = BTreeSet::from(["f".to_owned(), "l".to_owned()]);
    assert_eq!(view["f"], (final_bytes.to_vec(), pair.clone()), "{label}");
    assert_eq!(view["l"], (final_bytes.to_vec(), pair), "{label}");
  }

  let make_b4 = || {
    oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAA");
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBB");
    })
  };
  let mut w4 = Draft::default();
  w4.naming(OpKind::Rename, "b", "a");
  w4.naming(OpKind::Rename, "a", "b");
  draft_link(&mut w4, "la", "a", NodeOrigin::Base);
  draft_link(&mut w4, "lb", "b", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_b4, &increment(w4, 1, 930), "R24-P5 B4");

  let make_empty = Green::new;
  let p6_journal = [
    VolumeOp::Create { path: "a".into() },
    VolumeOp::Insert {
      path: "a".into(),
      at: 0,
      len: 3,
    },
    VolumeOp::Link {
      path: "l".into(),
      target: "a".into(),
    },
    VolumeOp::Rename {
      from: "a".into(),
      to: "a".into(),
    },
  ];
  let p6_changed = BTreeMap::from([("a".to_owned(), Some(b"AAA".to_vec()))]);
  let p6_green = compose_and_submit_journal(
    make_empty,
    0,
    &p6_journal,
    &p6_changed,
    "R24-P6 self-rename",
  );
  let p6_view = green_inode_view(&p6_green);
  let pair = BTreeSet::from(["a".to_owned(), "l".to_owned()]);
  assert_eq!(p6_view["a"], (b"AAA".to_vec(), pair.clone()));
  assert_eq!(p6_view["l"], (b"AAA".to_vec(), pair));
}

/// Round-26 `R25-P1`: Do rebase, replay on strict `PosixFs`, recompose via `compose_volume_planned`,
/// and resubmit `LinkFromSurvivor` swaps with post-rename edits across (1) untouched HEAD hardlinks
/// (`repro_b1`), (2) `NewBaseLink` with zero HEAD hardlinks, and (3) `B3c` identical-byte swap with
/// edits matching old HEAD bytes. Expect: both `rebase` and `rebase_establishing_parts` recompose
/// cleanly and resubmit to exact byte and hardlink inode-partition parity with direct `submit`.
#[test]
fn round26_r25_p1_link_from_survivor_post_rename_edits_recompose_and_submit() {
  use crate::ops_doc::NodeOrigin;

  // 1. Untouched HEAD hardlinks (`ha -> a`, `hb -> b`) swap with post-rename edits (`repro_b1`).
  let make_head_links = || {
    oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAA");
      draft_link(d, "ha", "a", NodeOrigin::Made);
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBB");
      draft_link(d, "hb", "b", NodeOrigin::Made);
    })
  };
  let mut w1 = Draft::default();
  w1.naming(OpKind::Rename, "b", "a");
  w1.naming(OpKind::Rename, "a", "b");
  w1.content(OpKind::Overwrite, "b", 0, b"X");
  w1.content(OpKind::Overwrite, "a", 0, b"Y");
  assert_rebase_posix_and_resubmit(
    make_head_links,
    &increment(w1, 1, 940),
    "R25-P1 untouched HEAD links swap+edits",
  );

  // 2. Zero HEAD hardlinks (`NewBaseLink` cycle break) with post-rename edits.
  let make_no_head_links = || {
    oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAA");
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"BBB");
    })
  };
  let mut w2 = Draft::default();
  w2.naming(OpKind::Rename, "b", "a");
  w2.naming(OpKind::Rename, "a", "b");
  w2.content(OpKind::Overwrite, "b", 0, b"X");
  w2.content(OpKind::Overwrite, "a", 0, b"Y");
  draft_link(&mut w2, "la", "a", NodeOrigin::Base);
  draft_link(&mut w2, "lb", "b", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(
    make_no_head_links,
    &increment(w2, 1, 941),
    "R25-P1 NewBaseLink swap+edits",
  );

  // 3. `B3c` swap + post-rename edits landing on old HEAD bytes must also recompose + resubmit.
  let make_b3c = || {
    oracle_head(|d| {
      d.alone(OpKind::Create, "a");
      d.content(OpKind::Insert, "a", 0, b"AAA");
      draft_link(d, "ha", "a", NodeOrigin::Made);
      d.alone(OpKind::Create, "b");
      d.content(OpKind::Insert, "b", 0, b"XAA");
      draft_link(d, "hb", "b", NodeOrigin::Made);
    })
  };
  let mut w3 = Draft::default();
  w3.naming(OpKind::Rename, "b", "a");
  w3.naming(OpKind::Rename, "a", "b");
  w3.content(OpKind::Overwrite, "b", 0, b"X");
  w3.content(OpKind::Overwrite, "a", 0, b"A");
  assert_rebase_posix_and_resubmit(make_b3c, &increment(w3, 1, 942), "R25-P1 B3c resubmit");
}

/// Helper: asserts `inc` conflicts at `path` with `MergeConflictClass::TypeChanged`.
fn assert_type_changed(mut green: Green, inc: &Increment, path: &str, label: &str) {
  let outcome = green.submit(inc);
  assert!(
    matches!(
      outcome,
      Outcome::Conflict { ref windows }
        if windows
          .iter()
          .any(|w| w.path == path && w.class == MergeConflictClass::TypeChanged)
    ),
    "{label}: expected TypeChanged at {path}, got {outcome:?}"
  );
}

/// Round-26 `R25-P2`: Do (1) compose + submit `[Rename(a->b), Link(a, b)]` (`repro_b2`), (2) rebase,
/// replay, recompose, and resubmit `Rename(a->b) + Link(a, Made(b))` over an intervening HEAD edit
/// to `a`, and (3) assert negative controls (bare self-link, no-op `Rename(a->a) + Link(a, Made(a))`,
/// `Unlink(a) + Link(a, Base(a))`, no-op same-file `Rename(a->ha) + Link(a, Base(a))`) still refuse
/// with `TypeChanged`.
#[test]
fn round26_r25_p2_rename_and_link_back_submits_and_rebases_cleanly() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  let make_single = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec())],
      ..crate::origin::Origin::default()
    })
  };
  let journal = [
    VolumeOp::Rename {
      from: "a".into(),
      to: "b".into(),
    },
    VolumeOp::Link {
      path: "a".into(),
      target: "b".into(),
    },
  ];
  let green = compose_and_submit_journal(make_single, 0, &journal, &BTreeMap::new(), "R25-P2");
  let view = green_inode_view(&green);
  let pair = BTreeSet::from(["a".to_owned(), "b".to_owned()]);
  assert_eq!(view["a"], (b"AAA".to_vec(), pair.clone()));
  assert_eq!(view["b"], (b"AAA".to_vec(), pair));

  // Rebase + PosixFs + recompose + resubmit over an intervening content edit on `a`.
  let make_edited_head = || {
    let mut g = make_single();
    let mut edit = Draft::default();
    edit.content(OpKind::Overwrite, "a", 0, b"Z");
    assert_eq!(
      g.submit(&increment(edit, 0, 1)),
      Outcome::Accepted { version: 1 }
    );
    g
  };
  let mut w_rebase = Draft::default();
  w_rebase.naming(OpKind::Rename, "b", "a");
  draft_link(&mut w_rebase, "a", "b", NodeOrigin::Made);
  assert_rebase_posix_and_resubmit(
    make_edited_head,
    &increment(w_rebase, 0, 945),
    "R25-P2 rebase over intervening edit",
  );

  // Negative controls: self-links without a genuine rename-away must stay refused `TypeChanged`.
  let mut bare_self = Draft::default();
  draft_link(&mut bare_self, "a", "a", NodeOrigin::Base);
  assert_type_changed(
    make_single(),
    &increment(bare_self, 0, 946),
    "a",
    "bare self-link",
  );

  let mut noop_self = Draft::default();
  noop_self.naming(OpKind::Rename, "a", "a");
  draft_link(&mut noop_self, "a", "a", NodeOrigin::Made);
  assert_type_changed(
    make_single(),
    &increment(noop_self, 0, 947),
    "a",
    "noop self-rename",
  );

  let mut unlink_self = Draft::default();
  unlink_self.alone(OpKind::Unlink, "a");
  draft_link(&mut unlink_self, "a", "a", NodeOrigin::Base);
  assert_type_changed(
    make_single(),
    &increment(unlink_self, 0, 948),
    "a",
    "unlink+self-link",
  );

  let make_with_ha = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec())],
      hardlinks: vec![("ha".into(), "a".into())],
      ..crate::origin::Origin::default()
    })
  };
  let mut noop_same_file = Draft::default();
  noop_same_file.naming(OpKind::Rename, "ha", "a");
  draft_link(&mut noop_same_file, "a", "a", NodeOrigin::Base);
  assert_type_changed(
    make_with_ha(),
    &increment(noop_same_file, 0, 949),
    "a",
    "noop same-file rename+self-link",
  );
}

/// Round-26 `R25-P3`: Do rebase identical-byte in-place mapped edits (both pure `Overwrite` and
/// shifting `Delete + Insert` producing identical bytes) across BOTH `Green::rebase` and
/// `Green::rebase_establishing_parts`. Expect: both omit the unchanged path from `changed` and emit
/// an empty `journal` (`A-202`), while a differing edit still emits `RebasedFile::Parts`.
#[test]
fn round26_r25_p3_identical_mapped_edits_omitted_across_both_rebase_paths() {
  let green = Green::with_origin(crate::origin::Origin {
    files: vec![("d/x".into(), vec![237, 237, 237])],
    ..crate::origin::Origin::default()
  });

  // 1. Pure identical-byte overwrite (`repro_b3`).
  let mut same_ow = Draft::default();
  same_ow.content(OpKind::Overwrite, "d/x", 0, &[237, 237]);
  let inc_ow = increment(same_ow, 0, 950);

  // 2. Identical-byte delete + insert.
  let mut same_shift = Draft::default();
  let dx_path = same_shift.doc.paths.intern("d/x");
  same_shift.doc.ops.push(Op {
    kind: OpKind::Delete,
    flags: 0,
    path: dx_path,
    at: 0,
    len: 1,
    src: u64::MAX,
  });
  same_shift.content(OpKind::Insert, "d/x", 0, &[237]);
  let inc_shift = increment(same_shift, 0, 951);

  for (label, inc) in [("overwrite", &inc_ow), ("delete+insert", &inc_shift)] {
    let Rebased::Rebased {
      changed, journal, ..
    } = green.rebase(inc)
    else {
      panic!("{label}: rebase must accept");
    };
    assert!(changed.is_empty(), "{label}: rebase changed={changed:?}");
    assert!(journal.is_empty(), "{label}: rebase journal={journal:?}");

    let RebasedParts::Rebased {
      changed: p_changed,
      journal: p_journal,
      ..
    } = green.rebase_establishing_parts(inc, BTreeSet::new())
    else {
      panic!("{label}: rebase_establishing_parts must accept");
    };
    assert!(p_changed.is_empty(), "{label}: parts changed={p_changed:?}");
    assert!(p_journal.is_empty(), "{label}: parts journal={p_journal:?}");
  }

  // 3. Positive control: a genuinely differing edit still produces `Parts` and a journal write.
  let mut diff = Draft::default();
  diff.content(OpKind::Overwrite, "d/x", 0, &[1, 2]);
  let RebasedParts::Rebased {
    changed, journal, ..
  } = green.rebase_establishing_parts(&increment(diff, 0, 952), BTreeSet::new())
  else {
    panic!("differing edit must rebase");
  };
  assert!(matches!(
    changed.get("d/x"),
    Some(Some(RebasedFile::Parts { .. }))
  ));
  assert_eq!(journal.len(), 1);
}

/// Round-26 `R25-P4` + `R25-S1`: Do (1) rebase, replay on `PosixFs`, recompose, and resubmit `B1a`
/// (`Rename(a->b) + Link(a, Base(b))`) WITH mode and xattr on `b` (exercising materialized `Create`,
/// `Insert`, `SetMode`, and `SetXattr` over renamed-away base path `a`), (2) repeat with a follower
/// hardlink `Link(x, Base(b))`, and (3) compose + submit `R25-S1` double `Unlink(a) + Create(a)`
/// under surviving base hardlink `ha -> a`. Expect: exact bytes, metadata, and hardlink partitions.
#[test]
fn round26_r25_p4_and_s1_materialized_renamed_base_and_double_recreate_recompose() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  let make_b1a_meta = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec()), ("b".into(), b"BBB".to_vec())],
      modes: vec![("a".into(), 0o644), ("b".into(), 0o755)],
      xattrs: vec![("b".into(), "user.k".into(), b"val".to_vec())],
      ..crate::origin::Origin::default()
    })
  };
  let mut w_b1a = Draft::default();
  w_b1a.naming(OpKind::Rename, "b", "a");
  draft_link(&mut w_b1a, "a", "b", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_b1a_meta, &increment(w_b1a, 0, 955), "R25-P4 B1a+meta");

  let mut w_b1a_follow = Draft::default();
  w_b1a_follow.naming(OpKind::Rename, "b", "a");
  draft_link(&mut w_b1a_follow, "a", "b", NodeOrigin::Base);
  draft_link(&mut w_b1a_follow, "x", "b", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(
    make_b1a_meta,
    &increment(w_b1a_follow, 0, 956),
    "R25-P4 B1a+follower",
  );

  // R25-S1: double Unlink(a) + Create(a) under surviving hardlink ha -> a.
  let make_linked = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec())],
      hardlinks: vec![("ha".into(), "a".into())],
      ..crate::origin::Origin::default()
    })
  };
  let double_journal = [
    VolumeOp::Unlink { path: "a".into() },
    VolumeOp::Create { path: "a".into() },
    VolumeOp::Insert {
      path: "a".into(),
      at: 0,
      len: 4,
    },
    VolumeOp::Unlink { path: "a".into() },
    VolumeOp::Create { path: "a".into() },
    VolumeOp::Insert {
      path: "a".into(),
      at: 0,
      len: 4,
    },
  ];
  let changed = BTreeMap::from([("a".to_owned(), Some(b"NEW2".to_vec()))]);
  let green = compose_and_submit_journal(make_linked, 0, &double_journal, &changed, "R25-S1");
  let view = green_inode_view(&green);
  assert_eq!(
    view["a"],
    (b"NEW2".to_vec(), BTreeSet::from(["a".to_owned()]))
  );
  assert_eq!(
    view["ha"],
    (b"AAA".to_vec(), BTreeSet::from(["ha".to_owned()]))
  );
}

/// Round-27 `R26-M1`: Do rebase, replay on `PosixFs`, recompose, pack post-state, and resubmit a
/// directory+rename cycle whose `LinkFromSurvivor` target (`d1/m` and chained follower `d1/m2`) is
/// materialized, covering both `Overwrite` (`"BBB" -> "YBB"`) and `Insert` (`"BBB" -> "YYBBB"`)
/// plus post-rename `SetMode`/`SetXattr`. Expect: both `Rebased::changed` and
/// `RebasedParts::changed` carry final post-edit bytes on the materialized leader, zero OOB
/// post-state reads, and exact byte/inode/metadata parity with direct `Green::submit`.
#[test]
fn round27_r26_m1_materialized_link_from_survivor_post_rename_edits() {
  use crate::ops_doc::NodeOrigin;

  let make_head = |with_follower: bool| {
    let mut files = vec![
      ("d1/a".into(), b"AAA".to_vec()),
      ("d2/b".into(), b"BBB".to_vec()),
    ];
    if with_follower {
      // Occupied at HEAD so `pick_materialized_leader` elects absent `d1/z_leader` as leader while
      // `index_base_links_by_home` still links `d1/y` onto follower `d1/m` (2-hop fold!).
      files.push(("d1/m".into(), b"OLD".to_vec()));
    }
    Green::with_origin(crate::origin::Origin {
      files,
      dirs: vec!["d1".into(), "d2".into()],
      ..crate::origin::Origin::default()
    })
  };
  for (id, label, kind, patch, expected_y, with_follower) in [
    (
      960u64,
      "M1 Overwrite",
      OpKind::Overwrite,
      &b"Y"[..],
      &b"YBB"[..],
      false,
    ),
    (
      961u64,
      "M1 Insert",
      OpKind::Insert,
      &b"YY"[..],
      &b"YYBBB"[..],
      false,
    ),
    (
      962u64,
      "M1 Insert+Follower+Meta",
      OpKind::Insert,
      &b"ZZ"[..],
      &b"ZZBBB"[..],
      true,
    ),
  ] {
    let mut w = Draft::default();
    w.alone(OpKind::Rmdir, "d1");
    w.alone(OpKind::Mkdir, "d1");
    w.alone(OpKind::Rmdir, "d2");
    w.alone(OpKind::Mkdir, "d2");
    w.naming(OpKind::Rename, "d2/x", "d1/a");
    w.naming(OpKind::Rename, "d1/y", "d2/b");
    draft_link(&mut w, "d2/l", "d1/a", NodeOrigin::Base);
    draft_link(&mut w, "d1/m", "d2/b", NodeOrigin::Base);
    if with_follower {
      w.alone(OpKind::Unlink, "d1/m");
      draft_link(&mut w, "d1/z_leader", "d2/b", NodeOrigin::Base);
      w.mode("d1/y", 0o755);
      w.attribute("d1/y", "user.k", b"v");
    }
    w.content(kind, "d2/x", 0, b"X");
    w.content(kind, "d1/y", 0, patch);
    let inc = increment(w, 0, id);

    let head = make_head(with_follower);
    let Rebased::Rebased {
      version,
      changed,
      journal,
    } = head.rebase(&inc)
    else {
      panic!("{label}: rebase must accept");
    };
    let RebasedParts::Rebased {
      changed: p_changed, ..
    } = head.rebase_establishing_parts(&inc, BTreeSet::new())
    else {
      panic!("{label}: rebase_establishing_parts must accept");
    };
    let leader = if with_follower { "d1/z_leader" } else { "d1/m" };
    assert_eq!(
      changed.get(leader).and_then(|v| v.as_deref()),
      Some(expected_y),
      "{label}: Rebased::changed[{leader}] must hold post-edit bytes"
    );
    let parts_bytes = p_changed.get(leader).and_then(|entry| match entry {
      Some(RebasedFile::Whole(bytes)) => Some(bytes.as_slice()),
      _ => None,
    });
    assert_eq!(
      parts_bytes,
      Some(expected_y),
      "{label}: RebasedParts::changed[{leader}] must hold post-edit bytes"
    );
    assert_rebase_posix_and_resubmit(|| make_head(with_follower), &inc, label);
    if with_follower {
      let resub =
        compose_and_submit_journal(|| make_head(true), version, &journal, &changed, label);
      let home = resub.hardlink("d1/y").unwrap_or("d1/y");
      assert_eq!(resub.mode(home), Some(0o755), "{label}: mode mismatch");
      assert_eq!(
        resub.xattr(home, "user.k"),
        Some(&b"v"[..]),
        "{label}: xattr mismatch"
      );
    }
  }
}

/// Round-27 `R26-M2`: Do rebase 200 disjoint rename swap pairs (`a_i <-> b_i`) across both
/// `rebase` and `rebase_establishing_parts`, plus an overlapping multi-cycle fixture (`a->b->c->a`
/// and `x<->y`). Expect: `BREAK_CYCLE_GRAPH_BUILDS` increases by at most 2 per call for 200
/// disjoint swap pairs (deterministic O(1) wave count, never O(cycles) = 201), zero
/// `REPLAY_CYCLE_FALLBACKS`, and strict `PosixFs` + resubmit parity.
#[test]
fn round27_r26_m2_disjoint_rename_cycles_break_in_constant_graph_builds() {
  const PAIRS: usize = 200;
  let mut files = Vec::with_capacity(PAIRS * 2);
  let mut draft = Draft::default();
  for idx in 0..PAIRS {
    let a = format!("a{idx:04}");
    let b = format!("b{idx:04}");
    files.push((a.clone(), vec![b'a'; 4]));
    files.push((b.clone(), vec![b'b'; 4]));
    draft.naming(OpKind::Rename, &b, &a);
    draft.naming(OpKind::Rename, &a, &b);
  }
  let green = Green::with_origin(crate::origin::Origin {
    files,
    ..crate::origin::Origin::default()
  });
  let inc = increment(draft, 0, 965);

  let fb_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let b1 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let Rebased::Rebased { journal, .. } = green.rebase(&inc) else {
    panic!("200 swap pairs must rebase");
  };
  let b2 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = green.rebase_establishing_parts(&inc, BTreeSet::new())
  else {
    panic!("200 swap pairs parts must rebase");
  };
  let b3 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let fb_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);

  let whole_builds = b2.saturating_sub(b1);
  let parts_builds = b3.saturating_sub(b2);
  assert!(
    (1..=2).contains(&whole_builds),
    "expected <= 2 graph builds for {PAIRS} disjoint swaps in rebase, got {whole_builds}"
  );
  assert!(
    (1..=2).contains(&parts_builds),
    "expected <= 2 graph builds for {PAIRS} disjoint swaps in rebase_parts, got {parts_builds}"
  );
  assert_eq!(fb_after, fb_before, "expected 0 replay cycle fallbacks");
  assert_eq!(journal, p_journal);

  // Overlapping + disjoint multi-cycle parity check (a->b->c->a + x<->y).
  let make_multi = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![
        ("a".into(), b"A".to_vec()),
        ("b".into(), b"B".to_vec()),
        ("c".into(), b"C".to_vec()),
        ("x".into(), b"X".to_vec()),
        ("y".into(), b"Y".to_vec()),
      ],
      ..crate::origin::Origin::default()
    })
  };
  let mut multi = Draft::default();
  multi.naming(OpKind::Rename, "b", "a");
  multi.naming(OpKind::Rename, "c", "b");
  multi.naming(OpKind::Rename, "a", "c");
  multi.naming(OpKind::Rename, "y", "x");
  multi.naming(OpKind::Rename, "x", "y");
  assert_posix_rebase_oracle(make_multi(), &increment(multi, 0, 966), "M2 multi-cycle");
}

/// Round-27 `R26-M3`: Do (1) compose, submit, and rebase `[Unlink(b), Create(c), Link(b, hb)]`
/// over surviving hard link `hb -> b`, (2) submit and rebase raw `OpsDoc` `[Unlink(b), Link(b,
/// Base(alias))]` for both `b < hb` and `a < b`, and (3) verify bare `Unlink(b) + Link(b, Base(b))`
/// and dead-alias `Unlink(b) + Unlink(hb) + Link(b, Base(hb))` still refuse `TypeChanged`. Expect:
/// valid surviving-alias cases succeed with exact inode preservation and invalid cases refuse.
#[test]
fn round27_r26_m3_unlink_relink_via_surviving_hardlink_submit_and_rebase() {
  use crate::increment::{VolumeOp, compose_volume_planned};
  use crate::ops_doc::NodeOrigin;

  let make_head = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("b".into(), b"BBB".to_vec())],
      hardlinks: vec![("hb".into(), "b".into())],
      ..crate::origin::Origin::default()
    })
  };
  let journal = [
    VolumeOp::Unlink { path: "b".into() },
    VolumeOp::Create { path: "c".into() },
    VolumeOp::Link {
      path: "b".into(),
      target: "hb".into(),
    },
  ];
  let head = make_head();
  let (doc, _) = compose_volume_planned(&head.base_for(0, &journal), &journal).expect("compose M3");
  let composed = Increment {
    id: [0x67; 32],
    base: 0,
    doc,
    post_state: Vec::new(),
    evidence: Vec::new(),
    named: Default::default(),
  };
  assert_rebase_posix_and_resubmit(make_head, &composed, "M3 composed");

  // Raw OpsDoc with surviving alias (both b < hb and a < b).
  let mut raw_hb = Draft::default();
  raw_hb.alone(OpKind::Unlink, "b");
  draft_link(&mut raw_hb, "b", "hb", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_head, &increment(raw_hb, 0, 968), "M3 raw b<hb");

  let make_head_a = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("b".into(), b"BBB".to_vec())],
      hardlinks: vec![("a".into(), "b".into())],
      ..crate::origin::Origin::default()
    })
  };
  let mut raw_a = Draft::default();
  raw_a.alone(OpKind::Unlink, "b");
  draft_link(&mut raw_a, "b", "a", NodeOrigin::Base);
  assert_rebase_posix_and_resubmit(make_head_a, &increment(raw_a, 0, 969), "M3 raw a<b");

  // Negative controls: bare self-link and dead alias still refuse TypeChanged.
  let mut bare = Draft::default();
  bare.alone(OpKind::Unlink, "b");
  draft_link(&mut bare, "b", "b", NodeOrigin::Base);
  let mut g1 = make_head();
  assert!(matches!(
    g1.submit(&increment(bare, 0, 970)),
    Outcome::Conflict { ref windows }
      if windows.iter().any(|w| w.path == "b" && w.class == MergeConflictClass::TypeChanged)
  ));

  let mut dead_alias = Draft::default();
  dead_alias.alone(OpKind::Unlink, "b");
  dead_alias.alone(OpKind::Unlink, "hb");
  draft_link(&mut dead_alias, "b", "hb", NodeOrigin::Base);
  let mut g2 = make_head();
  assert!(matches!(
    g2.submit(&increment(dead_alias, 0, 971)),
    Outcome::Conflict { ref windows }
      if windows.iter().any(|w| w.path == "b" && w.class == MergeConflictClass::TypeChanged)
  ));
}

/// Round-27 `R26-M4`: Do rebase, replay, recompose (asserting `base_for` == `base_at`), and
/// resubmit swap cycles over hardlinked files (`ha -> a`, `hb -> b`) with `SetMode`, `SetXattr`,
/// and `RemoveXattr` on the `LinkFromSurvivor` destination `a`. Expect: exact bytes, hardlink
/// partitions, and final mode/xattr parity with direct `Green::submit`.
#[test]
fn round27_r26_m4_link_from_survivor_metadata_recompose_and_submit() {
  use crate::increment::compose_volume_planned;

  let make_head = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec()), ("b".into(), b"BBB".to_vec())],
      hardlinks: vec![("ha".into(), "a".into()), ("hb".into(), "b".into())],
      xattrs: vec![("a".into(), "user.old".into(), b"old".to_vec())],
      ..crate::origin::Origin::default()
    })
  };
  for (id, label, kind) in [
    (972u64, "M4 swap+SetMode", 0u8),
    (973u64, "M4 swap+SetXattr", 1u8),
    (974u64, "M4 swap+RemoveXattr", 2u8),
  ] {
    let mut w = Draft::default();
    w.naming(OpKind::Rename, "b", "a");
    w.naming(OpKind::Rename, "a", "b");
    match kind {
      0 => w.mode("a", 0o755),
      1 => w.attribute("a", "user.k", b"v"),
      _ => w.attribute("a", "user.old", b""),
    }
    let inc = increment(w, 0, id);
    let mut direct = make_head();
    assert!(matches!(direct.submit(&inc), Outcome::Accepted { .. }));

    let head = make_head();
    let Rebased::Rebased {
      version,
      changed,
      journal,
    } = head.rebase(&inc)
    else {
      panic!("{label}: rebase must accept");
    };
    assert_eq!(
      compose_volume_planned(&head.base_for(version, &journal), &journal)
        .map(|(d, p)| (d.encode(), p)),
      compose_volume_planned(&head.base_at(version), &journal).map(|(d, p)| (d.encode(), p)),
      "{label}: base_for must match base_at"
    );
    assert_rebase_posix_and_resubmit(make_head, &inc, label);
    let resub = compose_and_submit_journal(make_head, version, &journal, &changed, label);
    assert_eq!(resub.mode("a"), direct.mode("a"), "{label}: mode");
    assert_eq!(
      resub.xattr("a", "user.k"),
      direct.xattr("a", "user.k"),
      "{label}: user.k"
    );
    assert_eq!(
      resub.xattr("a", "user.old"),
      direct.xattr("a", "user.old"),
      "{label}: user.old"
    );
  }
}

/// Round-27 `R26-M-S2`: Do rebase `Unlink(f) + Symlink(f, target) + RemoveXattr(f, user.a)`,
/// `Unlink(f) + RemoveXattr(f, user.a)`, `Rmdir(d) + RemoveXattr(d, user.d)`, and surviving-file
/// control `RemoveXattr(f, user.a)` across both `rebase` and `rebase_establishing_parts`. Expect:
/// `Green::submit` still accepts the `assert_r16_s5_remove_xattr_control` shape, restated journals
/// omit unreplayable `VolumeOp::RemoveXattr` on removed/symlink-replaced paths so recomposition
/// succeeds, and surviving-file `RemoveXattr` is still emitted.
#[test]
fn round27_r26_s2_rebase_omits_unreplayable_remove_xattr() {
  use crate::increment::{VolumeOp, compose_volume_planned};

  let make_head = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("f".into(), b"abc".to_vec())],
      dirs: vec!["d".into()],
      xattrs: vec![
        ("f".into(), "user.a".into(), b"1".to_vec()),
        ("d".into(), "user.d".into(), b"1".to_vec()),
      ],
      ..crate::origin::Origin::default()
    })
  };

  let mut unlink_sym = Draft::default();
  unlink_sym.alone(OpKind::Unlink, "f");
  unlink_sym.naming(OpKind::Symlink, "f", "target");
  unlink_sym.attribute("f", "user.a", b"");

  let mut unlink_only = Draft::default();
  unlink_only.alone(OpKind::Unlink, "f");
  unlink_only.attribute("f", "user.a", b"");

  let mut rmdir_only = Draft::default();
  rmdir_only.alone(OpKind::Rmdir, "d");
  rmdir_only.attribute("d", "user.d", b"");

  for (id, label, draft, can_recompose) in [
    (975u64, "S2 unlink+symlink", unlink_sym, false),
    (976u64, "S2 unlink+removexattr", unlink_only, true),
    (977u64, "S2 rmdir+removexattr", rmdir_only, true),
  ] {
    let inc = increment(draft, 0, id);
    let mut direct = make_head();
    assert!(
      matches!(direct.submit(&inc), Outcome::Accepted { .. }),
      "{label}"
    );
    let head = make_head();
    let Rebased::Rebased {
      version, journal, ..
    } = head.rebase(&inc)
    else {
      panic!("{label}: rebase must accept");
    };
    let RebasedParts::Rebased {
      journal: p_journal, ..
    } = head.rebase_establishing_parts(&inc, BTreeSet::new())
    else {
      panic!("{label}: rebase_parts must accept");
    };
    assert!(
      !journal
        .iter()
        .any(|op| matches!(op, VolumeOp::RemoveXattr { .. })),
      "{label}: rebase must omit unreplayable RemoveXattr: {journal:?}"
    );
    assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
    assert_posix_rebase_oracle(make_head(), &inc, label);
    if can_recompose {
      compose_volume_planned(&head.base_for(version, &journal), &journal)
        .unwrap_or_else(|err| panic!("{label}: recomposition failed: {err:?}"));
    }
  }

  // Positive control: RemoveXattr on a surviving file is still emitted.
  let mut survive = Draft::default();
  survive.attribute("f", "user.a", b"");
  let inc_survive = increment(survive, 0, 978);
  let head = make_head();
  let Rebased::Rebased { journal, .. } = head.rebase(&inc_survive) else {
    panic!("S2 surviving control must rebase");
  };
  assert!(
    journal.iter().any(
      |op| matches!(op, VolumeOp::RemoveXattr { path, name } if path == "f" && name == "user.a")
    ),
    "S2 surviving RemoveXattr must be emitted: {journal:?}"
  );
}

/// Round-27 `R26-M-S3`: Do submit stale-base `Rename(d/a -> b) + Rmdir(d)` and `Rename(d/a -> b) +
/// SetMode(b, 0o755)` after an intervening commit replaced `b` with hard link `b -> d/a`. Expect:
/// `init_cleared` and `non_noop_rename_source` consult `noop_same_file(src, dst, base)` so neither
/// `Rmdir(d)` nor `SetMode(b)` emits a spurious secondary `DeleteModify` conflict window alongside
/// `TypeChanged("b")`, matching across serial `submit` and `judge_computed`.
#[test]
fn round27_r26_s3_post_base_hardlink_rename_avoids_spurious_secondary_conflicts() {
  use crate::ops_doc::NodeOrigin;

  let seed_origin = || {
    let mut g = Green::with_origin(crate::origin::Origin {
      files: vec![("d/a".into(), b"A".to_vec()), ("b".into(), b"B".to_vec())],
      dirs: vec!["d".into()],
      modes: vec![("d/a".into(), 0o644)],
      ..crate::origin::Origin::default()
    });
    let mut relink = Draft::default();
    relink.alone(OpKind::Unlink, "b");
    draft_link(&mut relink, "b", "d/a", NodeOrigin::Base);
    assert!(matches!(
      g.submit(&increment(relink, 0, 1)),
      Outcome::Accepted { .. }
    ));
    g
  };

  let mut work_rmdir = Draft::default();
  work_rmdir.naming(OpKind::Rename, "b", "d/a");
  work_rmdir.alone(OpKind::Rmdir, "d");
  let inc_rmdir = increment(work_rmdir, 0, 979);

  let mut work_mode = Draft::default();
  work_mode.naming(OpKind::Rename, "b", "d/a");
  work_mode.mode("b", 0o755);
  let inc_mode = increment(work_mode, 0, 980);

  for (label, inc) in [("S3 rmdir", &inc_rmdir), ("S3 setmode", &inc_mode)] {
    let mut serial = seed_origin();
    let Outcome::Conflict { windows } = serial.submit(inc) else {
      panic!("{label}: expected conflict on b");
    };
    assert_eq!(
      windows,
      vec![Green::window("b", MergeConflictClass::TypeChanged)],
      "{label}: expected strictly TypeChanged(b) with zero spurious secondary windows"
    );
  }
}

/// Verifies `compute` at `origin` -> `intervening` commits -> `judge_computed(inc)` matches
/// serial `submit(inc)` on an identical clone (`A-947` Round-28 `R27-M5`).
fn assert_origin_computed_matches_serial(
  origin: crate::origin::Origin,
  intervening: &[Increment],
  inc: &Increment,
  label: &str,
) {
  let mut owner = Green::with_origin(origin.clone());
  let mut serial = Green::with_origin(origin);
  let computed = owner.compute(inc).expect("compute at origin head");
  for step in intervening {
    assert!(matches!(owner.submit(step), Outcome::Accepted { .. }));
    assert!(matches!(serial.submit(step), Outcome::Accepted { .. }));
  }
  let serial_out = serial.submit(inc);
  let judged = owner
    .judge_computed(inc, computed)
    .expect("judge_computed must not refuse position");
  assert_judged_equals_serial(&mut owner, &mut serial, judged, serial_out, false, label);
}

/// Round-28 `R27-M5`: Do submit, rebase, and `judge_computed` on (1) `B3a` swap `b <-> d/b` with
/// `Overwrite(hb)` where `hb -> b`, (2) `B3b` post-base relink `Unlink(b) + Link(b, Base(a))`
/// followed by stale base-0 `Overwrite(ha) + Rename(b -> a)`, and (3) `judge_computed`
/// invalidation when an intervening commit flips an outgoing rename `b -> b2` from no-op to
/// non-no-op. Expect: `B3a` refuses `TypeChanged("hb")` across submit/rebase/`judge_computed`,
/// `B3b` emits zero spurious `TypeChanged("ha")` windows, and `judge_computed` matches serial
/// `submit` bit-for-bit across outgoing-rename transitions.
#[test]
fn round28_r27_m5_handed_home_guards_moved_home_and_uses_noop_same_file() {
  use crate::ops_doc::NodeOrigin;

  // B3a: swap b <-> d/b + Overwrite(hb) must refuse TypeChanged("hb") instead of forking/dropping.
  let origin_b3a = crate::origin::Origin {
    files: vec![
      ("b".into(), b"BBB".to_vec()),
      ("d/b".into(), b"DBB".to_vec()),
    ],
    dirs: vec!["d".into()],
    hardlinks: vec![("hb".into(), "b".into())],
    ..crate::origin::Origin::default()
  };
  let mut swap_w = Draft::default();
  swap_w.naming(OpKind::Rename, "d/b", "b");
  swap_w.naming(OpKind::Rename, "b", "d/b");
  swap_w.content(OpKind::Overwrite, "hb", 0, b"Z");
  let inc_b3a = increment(swap_w, 0, 981);

  let mut serial_a = Green::with_origin(origin_b3a.clone());
  let out_a = serial_a.submit(&inc_b3a);
  assert!(
    matches!(
      out_a,
      Outcome::Conflict { ref windows }
        if windows
          .iter()
          .any(|w| w.path == "hb" && w.class == MergeConflictClass::TypeChanged)
    ),
    "B3a direct submit must refuse TypeChanged(hb), got {out_a:?}"
  );
  assert!(
    matches!(
      Green::with_origin(origin_b3a.clone()).rebase(&inc_b3a),
      Rebased::Conflict { .. }
    ),
    "B3a rebase must refuse"
  );
  let mut ind = Draft::default();
  ind.alone(OpKind::Create, "indep");
  assert_origin_computed_matches_serial(
    origin_b3a,
    &[increment(ind, 0, 982)],
    &inc_b3a,
    "R27-M5 B3a judge_computed parity",
  );

  // B3b: post-base relink Unlink(b) + Link(b, Base(a)) then stale base-0 Overwrite(ha) + Rename(b->a).
  let mut g_b = Green::with_origin(crate::origin::Origin {
    files: vec![
      ("a".into(), b"AAAA".to_vec()),
      ("b".into(), b"BBBB".to_vec()),
    ],
    hardlinks: vec![("ha".into(), "a".into())],
    ..crate::origin::Origin::default()
  });
  let mut relink = Draft::default();
  relink.alone(OpKind::Unlink, "b");
  draft_link(&mut relink, "b", "a", NodeOrigin::Base);
  assert!(matches!(
    g_b.submit(&increment(relink, 0, 983)),
    Outcome::Accepted { version: 1 }
  ));
  let mut work_b = Draft::default();
  work_b.content(OpKind::Overwrite, "ha", 0, b"XX");
  work_b.naming(OpKind::Rename, "a", "b");
  let inc_b = increment(work_b, 0, 984);
  let Outcome::Conflict { windows } = g_b.submit(&inc_b) else {
    panic!("B3b must conflict on replaced rename source b");
  };
  assert!(
    !windows
      .iter()
      .any(|w| w.path == "ha" && w.class == MergeConflictClass::TypeChanged),
    "B3b must emit zero spurious TypeChanged(ha) windows: {windows:?}"
  );

  // judge_computed invalidation when outgoing rename b -> b2 flips from no-op to non-no-op.
  let origin_flip = crate::origin::Origin {
    files: vec![("b".into(), b"BBB".to_vec()), ("c".into(), b"CCC".to_vec())],
    hardlinks: vec![("hb".into(), "b".into()), ("b2".into(), "b".into())],
    ..crate::origin::Origin::default()
  };
  let mut flip_iv = Draft::default();
  flip_iv.alone(OpKind::Unlink, "b2");
  flip_iv.alone(OpKind::Create, "b2");
  let mut flip_work = Draft::default();
  flip_work.naming(OpKind::Rename, "b2", "b");
  flip_work.naming(OpKind::Rename, "b", "c");
  flip_work.content(OpKind::Overwrite, "hb", 0, b"Z");
  assert_origin_computed_matches_serial(
    origin_flip,
    &[increment(flip_iv, 0, 985)],
    &increment(flip_work, 0, 986),
    "R27-M5 outgoing rename flip invalidates handed_home",
  );
}

/// Round-28 `R27-M6` + `S2` + `N1`: Do rebase `Rmdir(d) + Mkdir(d) + 200 × Rename(d/a_i -> d/b_i)`
/// (both plain and with hardlinks both inside `d` and outside `d` plus post-rename edits and
/// metadata). Expect: `BREAK_CYCLE_GRAPH_BUILDS` increases by at most 2 per call (constant wave
/// count, never O(N)), zero `REPLAY_CYCLE_FALLBACKS`, and exact `PosixFs` + resubmit parity.
#[test]
fn round28_r27_m6_shared_replaced_dir_renames_break_in_constant_graph_builds() {
  use crate::ops_doc::NodeOrigin;
  const COUNT: usize = 200;

  let mut files = Vec::with_capacity(COUNT);
  let mut draft = Draft::default();
  draft.alone(OpKind::Rmdir, "d");
  draft.alone(OpKind::Mkdir, "d");
  for idx in 0..COUNT {
    let src = format!("d/a{idx:04}");
    let dst = format!("d/b{idx:04}");
    files.push((src.clone(), format!("v{idx:04}").into_bytes()));
    draft.naming(OpKind::Rename, &dst, &src);
  }
  let make_plain = || {
    Green::with_origin(crate::origin::Origin {
      files: files.clone(),
      dirs: vec!["d".into()],
      ..crate::origin::Origin::default()
    })
  };
  let inc_plain = increment(draft, 0, 987);

  let fb_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let b1 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let Rebased::Rebased { journal, .. } = make_plain().rebase(&inc_plain) else {
    panic!("200 shared-dir renames must rebase");
  };
  let b2 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = make_plain().rebase_establishing_parts(&inc_plain, BTreeSet::new())
  else {
    panic!("200 shared-dir renames parts must rebase");
  };
  let b3 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let fb_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);

  let whole_builds = b2.saturating_sub(b1);
  let parts_builds = b3.saturating_sub(b2);
  assert!(
    (1..=2).contains(&whole_builds),
    "expected <= 2 graph builds for {COUNT} shared-dir renames, got {whole_builds}"
  );
  assert!(
    (1..=2).contains(&parts_builds),
    "expected <= 2 graph builds for {COUNT} shared-dir renames parts, got {parts_builds}"
  );
  assert_eq!(fb_after, fb_before, "expected 0 replay cycle fallbacks");
  assert_eq!(journal, p_journal);
  assert_posix_rebase_oracle(make_plain(), &inc_plain, "R27-M6 plain 200 shared-dir");

  // Hardlinked + post-rename edit + metadata variant under the same replaced directory `d`.
  let make_linked = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![
        ("d/a0".into(), b"AAA".to_vec()),
        ("d/a1".into(), b"BBB".to_vec()),
        ("d/a2".into(), b"CCC".to_vec()),
      ],
      dirs: vec!["d".into()],
      hardlinks: vec![("ext2".into(), "d/a2".into())],
      ..crate::origin::Origin::default()
    })
  };
  let mut linked = Draft::default();
  linked.alone(OpKind::Rmdir, "d");
  linked.alone(OpKind::Mkdir, "d");
  linked.naming(OpKind::Rename, "d/b0", "d/a0");
  linked.naming(OpKind::Rename, "d/b1", "d/a1");
  linked.naming(OpKind::Rename, "d/b2", "d/a2");
  draft_link(&mut linked, "d/l0", "d/a0", NodeOrigin::Base);
  draft_link(&mut linked, "ext1", "d/a1", NodeOrigin::Base);
  linked.content(OpKind::Overwrite, "d/b0", 0, b"X");
  linked.content(OpKind::Overwrite, "d/b1", 0, b"Y");
  linked.content(OpKind::Overwrite, "d/b2", 0, b"Z");
  linked.mode("d/b0", 0o755);
  linked.attribute("d/b0", "user.tag", b"ok");
  let inc_linked = increment(linked, 0, 988);

  let lb1 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  assert!(
    matches!(make_linked().rebase(&inc_linked), Rebased::Rebased { .. }),
    "hardlinked shared-dir must rebase"
  );
  let lb2 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let linked_builds = lb2.saturating_sub(lb1);
  assert!(
    (1..=2).contains(&linked_builds),
    "hardlinked shared-dir rebase must break in <= 2 graph builds, got {linked_builds}"
  );
  assert_rebase_posix_and_resubmit(make_linked, &inc_linked, "R27-M6 hardlinked shared-dir");
}

/// Helper: submits a composed journal on `origin` and checks `mode`/`xattr` isolation on `a`.
fn submit_journal_on_origin(
  origin: crate::origin::Origin,
  journal: &[crate::increment::VolumeOp],
  seed: u64,
) -> (Green, Outcome) {
  let mut green = Green::with_origin(origin);
  let base = green.base_at(0);
  let (doc, _) = crate::increment::compose_volume_planned(&base, journal).expect("compose");
  let mut id = [0u8; 32];
  id[..8].copy_from_slice(&seed.to_le_bytes());
  let inc = Increment {
    id,
    base: 0,
    doc,
    post_state: Vec::new(),
    evidence: Vec::new(),
    named: crate::named::Named::default(),
  };
  let out = green.submit(&inc);
  (green, out)
}

/// Helper for `R28-M1`: verifies concurrent `SetMode(a, 0o700)` vs `Rename(a->a.bak) + Create(a)
/// + SetMode(a, 0o600)` accepts with `a.mode == Some(0o600)` across both serial and computed paths.
fn assert_r28_m1_concurrent_setmode_vs_rename_create(base_origin: crate::origin::Origin) {
  use crate::increment::VolumeOp;
  let b0 = Green::with_origin(base_origin.clone()).base_at(0);
  let (d1, _) = crate::increment::compose_volume_planned(
    &b0,
    &[VolumeOp::SetMode {
      path: "a".into(),
      mode: 0o700,
    }],
  )
  .expect("d1");
  let (d2, _) = crate::increment::compose_volume_planned(
    &b0,
    &[
      VolumeOp::Rename {
        from: "a".into(),
        to: "a.bak".into(),
      },
      VolumeOp::Create { path: "a".into() },
      VolumeOp::SetMode {
        path: "a".into(),
        mode: 0o600,
      },
    ],
  )
  .expect("d2");
  let mk = |seed: u64, doc: OpsDoc| {
    let mut id = [0u8; 32];
    id[..8].copy_from_slice(&seed.to_le_bytes());
    Increment {
      id,
      base: 0,
      doc,
      post_state: Vec::new(),
      evidence: Vec::new(),
      named: crate::named::Named::default(),
    }
  };
  let inc1 = mk(993, d1);
  let inc2 = mk(994, d2);
  let mut serial = Green::with_origin(base_origin.clone());
  assert_eq!(serial.submit(&inc1), Outcome::Accepted { version: 1 });
  assert_eq!(serial.submit(&inc2), Outcome::Accepted { version: 2 });
  assert_eq!(serial.mode("a"), Some(0o600));
  assert_eq!(serial.xattr("a", "user.secret"), None);
  assert_origin_computed_matches_serial(
    base_origin,
    &[inc1],
    &inc2,
    "R28-M1 concurrent SetMode vs Rename+Create+SetMode",
  );
}

/// Helper for `R28-M1`: verifies `B2aSplit` (`Unlink(a) + Create(a)` with surviving hardlink
/// `h -> a`) drops stale mode/xattrs from fresh `a` while preserving them on `h`.
fn assert_r28_m1_b2a_split_drops_old_meta(mut linked_origin: crate::origin::Origin) {
  use crate::increment::VolumeOp;
  linked_origin.hardlinks.push(("h".into(), "a".into()));
  let (mut g2, out2) = submit_journal_on_origin(
    linked_origin,
    &[
      VolumeOp::Unlink { path: "a".into() },
      VolumeOp::Create { path: "a".into() },
    ],
    992,
  );
  assert_eq!(out2, Outcome::Accepted { version: 1 });
  assert_eq!(g2.mode("a"), None);
  assert_eq!(g2.xattr("a", "user.secret"), None);
  assert_eq!(g2.mode("h"), Some(0o755));
  assert_eq!(g2.xattr("h", "user.secret"), Some(&b"top"[..]));
  assert_eq!(g2.head_identity(), g2.head_identity_from_scratch());
}

/// Round-29 `R28-M1`: Do submit (1) backup-then-recreate `Rename(a -> a.bak) + Create(a)` over a
/// file with mode + xattr, (2) `B2aSplit` `Unlink(a) + Create(a)` with surviving hardlink `h -> a`,
/// and (3) concurrent `SetMode(a, 0o700)` vs `Rename(a -> a.bak) + Create(a) + SetMode(a, 0o600)`
/// across both serial `submit` and `judge_computed + commit_judgment`. Expect: (1) & (2) drop old
/// mode and xattr from fresh `a` (keeping `h`'s metadata in (2)), and (3) accepts with
/// `a.mode == Some(0o600)` and identical `judge_computed` parity.
#[test]
fn round29_r28_m1_fresh_create_replacement_drops_stale_metadata_and_avoids_spurious_meta_meta() {
  use crate::increment::VolumeOp;

  let base_origin = crate::origin::Origin {
    files: vec![("a".into(), b"secret".to_vec())],
    modes: vec![("a".into(), 0o755)],
    xattrs: vec![("a".into(), "user.secret".into(), b"top".to_vec())],
    ..crate::origin::Origin::default()
  };
  let (mut g1, out1) = submit_journal_on_origin(
    base_origin.clone(),
    &[
      VolumeOp::Rename {
        from: "a".into(),
        to: "a.bak".into(),
      },
      VolumeOp::Create { path: "a".into() },
    ],
    991,
  );
  assert_eq!(out1, Outcome::Accepted { version: 1 });
  assert_eq!(g1.mode("a"), None);
  assert_eq!(g1.xattr("a", "user.secret"), None);
  assert_eq!(g1.mode("a.bak"), Some(0o755));
  assert_eq!(g1.head_identity(), g1.head_identity_from_scratch());

  assert_r28_m1_b2a_split_drops_old_meta(base_origin.clone());
  assert_r28_m1_concurrent_setmode_vs_rename_create(base_origin);
}

/// Round-29 `R28-M3`: Do rebase and resubmit (1) replaced-directory `Base` hardlink swap
/// `Rmdir(d) + Mkdir(d) + Unlink(d/a) + Unlink(d/b) + Link(d/a, Base(d/b)) + Link(d/b, Base(d/a))`
/// where `d/a` carries mode `0o755` + xattr `user.secret="from_a"` and `d/b` carries neither, and
/// (2) swapped `Base` special (FIFO) hardlinks where `d/fa` has `user.secret="from_fa"` and `d/fb`
/// has none. Expect: resubmitted state matches direct `submit` on bytes, mode, and xattrs with
/// zero stale metadata leaked onto `d/a` or `d/fa`.
#[test]
fn round29_r28_m3_restate_materialized_and_metadata_recreate_preserve_exact_metadata() {
  use crate::ops_doc::NodeOrigin;

  let origin_files = crate::origin::Origin {
    files: vec![
      ("d/a".into(), b"aaa".to_vec()),
      ("d/b".into(), b"bbb".to_vec()),
    ],
    dirs: vec!["d".into()],
    modes: vec![("d/a".into(), 0o755)],
    xattrs: vec![("d/a".into(), "user.secret".into(), b"from_a".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut draft = Draft::default();
  draft.alone(OpKind::Rmdir, "d");
  draft.alone(OpKind::Mkdir, "d");
  draft.alone(OpKind::Unlink, "d/a");
  draft.alone(OpKind::Unlink, "d/b");
  draft_link(&mut draft, "d/a", "d/b", NodeOrigin::Base);
  draft_link(&mut draft, "d/b", "d/a", NodeOrigin::Base);
  let inc = increment(draft, 0, 995);

  let mut g_dir = Green::with_origin(origin_files.clone());
  assert_eq!(g_dir.submit(&inc), Outcome::Accepted { version: 1 });
  assert_eq!(g_dir.mode("d/a"), None);
  assert_eq!(g_dir.xattr("d/a", "user.secret"), None);
  assert_eq!(g_dir.mode("d/b"), Some(0o755));
  assert_eq!(g_dir.xattr("d/b", "user.secret"), Some(&b"from_a"[..]));
  assert_rebase_posix_and_resubmit(
    || Green::with_origin(origin_files.clone()),
    &inc,
    "R28-M3 replaced-dir Base hardlink swap",
  );

  // Special-node (FIFO) swap through restate_materialized must emit RemoveXattr for absent HEAD xattrs.
  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let origin_fifo = crate::origin::Origin {
    dirs: vec!["d".into()],
    specials: vec![("d/fa".into(), fifo), ("d/fb".into(), fifo)],
    xattrs: vec![("d/fa".into(), "user.secret".into(), b"from_fa".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut df = Draft::default();
  df.alone(OpKind::Rmdir, "d");
  df.alone(OpKind::Mkdir, "d");
  df.alone(OpKind::Unlink, "d/fa");
  df.alone(OpKind::Unlink, "d/fb");
  draft_link(&mut df, "d/fa", "d/fb", NodeOrigin::Base);
  draft_link(&mut df, "d/fb", "d/fa", NodeOrigin::Base);
  let inc_f = increment(df, 0, 996);
  let Rebased::Rebased { journal, .. } = Green::with_origin(origin_fifo.clone()).rebase(&inc_f)
  else {
    panic!("FIFO swap must rebase");
  };
  assert!(
    journal.iter().any(|op| matches!(
      op,
      crate::increment::VolumeOp::RemoveXattr { path, name }
        if path == "d/fa" && name == "user.secret"
    )),
    "restate_materialized must emit RemoveXattr(d/fa, user.secret): {journal:?}"
  );
  assert_rebase_posix_and_resubmit(
    || Green::with_origin(origin_fifo.clone()),
    &inc_f,
    "R28-M3 replaced-dir FIFO swap",
  );
}

/// Asserts that rebasing `inc` over `make_green` uses at most 2 cycle-break graph builds, zero
/// replay fallbacks, identical whole/parts journals, and exact `PosixFs` replay equivalence.
fn assert_constant_wave_rebase(make_green: impl Fn() -> Green, inc: &Increment, label: &str) {
  let fb_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let b1 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let Rebased::Rebased { journal, .. } = make_green().rebase(inc) else {
    panic!("{label}: rebase failed");
  };
  let b2 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = make_green().rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  let b3 = super::BREAK_CYCLE_GRAPH_BUILDS.with(std::cell::Cell::get);
  let fb_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);

  let whole_builds = b2.saturating_sub(b1);
  let parts_builds = b3.saturating_sub(b2);
  assert!(
    (1..=2).contains(&whole_builds),
    "{label}: expected <= 2 whole builds, got {whole_builds}"
  );
  assert!(
    (1..=2).contains(&parts_builds),
    "{label}: expected <= 2 parts builds, got {parts_builds}"
  );
  assert_eq!(fb_after, fb_before, "{label}: expected 0 cycle fallbacks");
  assert_eq!(journal, p_journal, "{label}: whole/parts journal mismatch");
  assert_posix_rebase_oracle(make_green(), inc, label);
}

/// Round-29 `R28-M5`: Do rebase (1) 1-replaced-dir cross-boundary swaps (`Rmdir(d)+Mkdir(d)+200 ×
/// (d/a_i <-> out/b_i)`), (2) 2-replaced-dir cross-dir swaps (`Rmdir(d1)+Mkdir(d1)+Rmdir(d2)+
/// Mkdir(d2)+200 × (d1/a_i <-> d2/b_i)`), and (3) 2-replaced-dir non-swap cross star (`200 ×
/// (d1/a_i -> d2/x_i)` + `200 × (d2/b_i -> d1/y_i)`). Expect: `BREAK_CYCLE_GRAPH_BUILDS <= 2`,
/// zero cycle fallbacks, and exact `PosixFs` replay equivalence on all three.
#[test]
fn round29_r28_m5_cross_boundary_replaced_dir_swaps_and_stars_break_in_constant_builds() {
  const COUNT: usize = 200;

  // (1) 1-replaced-dir cross-boundary swaps.
  let mut files1 = Vec::with_capacity(COUNT * 2);
  let mut d1 = Draft::default();
  d1.alone(OpKind::Rmdir, "d");
  d1.alone(OpKind::Mkdir, "d");
  for idx in 0..COUNT {
    let a = format!("d/a{idx:04}");
    let b = format!("out/b{idx:04}");
    files1.push((a.clone(), format!("va{idx}").into_bytes()));
    files1.push((b.clone(), format!("vb{idx}").into_bytes()));
    d1.naming(OpKind::Rename, &b, &a);
    d1.naming(OpKind::Rename, &a, &b);
  }
  let inc1 = increment(d1, 0, 997);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files1.clone(),
        dirs: vec!["d".into(), "out".into()],
        ..crate::origin::Origin::default()
      })
    },
    &inc1,
    "R28-M5 1-replaced-dir cross-boundary swaps",
  );

  // (2) 2-replaced-dir cross-dir swaps.
  let mut files2 = Vec::with_capacity(COUNT * 2);
  let mut d2 = Draft::default();
  for dir in ["d1", "d2"] {
    d2.alone(OpKind::Rmdir, dir);
    d2.alone(OpKind::Mkdir, dir);
  }
  for idx in 0..COUNT {
    let a = format!("d1/a{idx:04}");
    let b = format!("d2/b{idx:04}");
    files2.push((a.clone(), format!("va{idx}").into_bytes()));
    files2.push((b.clone(), format!("vb{idx}").into_bytes()));
    d2.naming(OpKind::Rename, &b, &a);
    d2.naming(OpKind::Rename, &a, &b);
  }
  let inc2 = increment(d2, 0, 998);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files2.clone(),
        dirs: vec!["d1".into(), "d2".into()],
        ..crate::origin::Origin::default()
      })
    },
    &inc2,
    "R28-M5 2-replaced-dir cross-dir swaps",
  );

  // (3) 2-replaced-dir non-swap cross star.
  let mut files3 = Vec::with_capacity(COUNT * 2);
  let mut d3 = Draft::default();
  for dir in ["d1", "d2"] {
    d3.alone(OpKind::Rmdir, dir);
    d3.alone(OpKind::Mkdir, dir);
  }
  for idx in 0..COUNT {
    let a = format!("d1/a{idx:04}");
    let b = format!("d2/b{idx:04}");
    let x = format!("d2/x{idx:04}");
    let y = format!("d1/y{idx:04}");
    files3.push((a.clone(), format!("va{idx}").into_bytes()));
    files3.push((b.clone(), format!("vb{idx}").into_bytes()));
    d3.naming(OpKind::Rename, &x, &a);
    d3.naming(OpKind::Rename, &y, &b);
  }
  let inc3 = increment(d3, 0, 999);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files3.clone(),
        dirs: vec!["d1".into(), "d2".into()],
        ..crate::origin::Origin::default()
      })
    },
    &inc3,
    "R28-M5 2-replaced-dir non-swap cross star",
  );
}

/// Round-30 `R29-M1`: Do rebase (1) 1-replaced-dir asymmetric cross-boundary cycles
/// (`Rmdir(d)+Mkdir(d)+200 × (d/a_i->out/x_i, out/x_i->d/b_i)`), (2) 2-replaced-dir outside-routed
/// cycles (`Rmdir(d1)+Mkdir(d1)+Rmdir(d2)+Mkdir(d2)+100 × (d1/a_i->out/x_i, out/x_i->d2/b_i,
/// d2/c_i->out/y_i, out/y_i->d1/e_i)`), (3) nested replaced directories (`a`, `a/b`, `a/b/c`) with
/// hardlinks, and (4) a 40-dir bidirected replaced-dir chain. Expect: `BREAK_CYCLE_GRAPH_BUILDS <=
/// 2`, zero cycle fallbacks, exact `PosixFs` replay equivalence, and full resubmit parity on the
/// nested hardlink case.
#[test]
fn round30_r29_m1_hub_boundary_cycles_break_in_constant_builds() {
  use crate::ops_doc::NodeOrigin;

  // (1) 1-replaced-dir asymmetric cross-boundary cycles.
  const ONE_DIR_COUNT: usize = 200;
  let mut files1 = Vec::with_capacity(ONE_DIR_COUNT * 2);
  let mut d1 = Draft::default();
  d1.alone(OpKind::Rmdir, "d");
  d1.alone(OpKind::Mkdir, "d");
  for idx in 0..ONE_DIR_COUNT {
    let a = format!("d/a_{idx:04}");
    let b = format!("d/b_{idx:04}");
    let x = format!("out/x_{idx:04}");
    files1.push((a.clone(), format!("A{idx:04}").into_bytes()));
    files1.push((x.clone(), format!("X{idx:04}").into_bytes()));
    d1.naming(OpKind::Rename, &b, &x);
    d1.naming(OpKind::Rename, &x, &a);
  }
  let inc1 = increment(d1, 0, 1001);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files1.clone(),
        dirs: vec!["d".into(), "out".into()],
        ..crate::origin::Origin::default()
      })
    },
    &inc1,
    "R29-M1 1-dir asymmetric cross-boundary",
  );

  // (2) 2-replaced-dir outside-routed cycles.
  const TWO_DIR_COUNT: usize = 100;
  let mut files2 = Vec::with_capacity(TWO_DIR_COUNT * 4);
  let mut d2 = Draft::default();
  for dir in ["d1", "d2"] {
    d2.alone(OpKind::Rmdir, dir);
    d2.alone(OpKind::Mkdir, dir);
  }
  for idx in 0..TWO_DIR_COUNT {
    let d1a = format!("d1/a_{idx:04}");
    let d1e = format!("d1/e_{idx:04}");
    let d2b = format!("d2/b_{idx:04}");
    let d2c = format!("d2/c_{idx:04}");
    let ox = format!("out/x_{idx:04}");
    let oy = format!("out/y_{idx:04}");
    files2.push((d1a.clone(), format!("A{idx:04}").into_bytes()));
    files2.push((d2c.clone(), format!("C{idx:04}").into_bytes()));
    files2.push((ox.clone(), format!("X{idx:04}").into_bytes()));
    files2.push((oy.clone(), format!("Y{idx:04}").into_bytes()));
    d2.naming(OpKind::Rename, &d2b, &ox);
    d2.naming(OpKind::Rename, &ox, &d1a);
    d2.naming(OpKind::Rename, &d1e, &oy);
    d2.naming(OpKind::Rename, &oy, &d2c);
  }
  let inc2 = increment(d2, 0, 1002);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files2.clone(),
        dirs: vec!["d1".into(), "d2".into(), "out".into()],
        ..crate::origin::Origin::default()
      })
    },
    &inc2,
    "R29-M1 2-dir outside-routed",
  );

  // (3) Nested replaced directories (`a`, `a/b`, `a/b/c`) with cross-boundary cycles + hardlinks.
  let mut d3 = Draft::default();
  for dir in ["a/b/c", "a/b", "a"] {
    d3.alone(OpKind::Rmdir, dir);
  }
  for dir in ["a", "a/b", "a/b/c"] {
    d3.alone(OpKind::Mkdir, dir);
  }
  d3.naming(OpKind::Rename, "out/x0", "a/b/c/f0");
  d3.naming(OpKind::Rename, "a/b/g0", "out/x0");
  d3.naming(OpKind::Rename, "out/x1", "a/b/c/f1");
  d3.naming(OpKind::Rename, "a/b/c/g1", "out/x1");
  draft_link(&mut d3, "a/l1", "out/x1", NodeOrigin::Base);
  let inc3 = increment(d3, 0, 1003);
  let make_nested = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![
        ("a/b/c/f0".into(), b"F0".to_vec()),
        ("a/b/c/f1".into(), b"F1".to_vec()),
        ("out/x0".into(), b"X0".to_vec()),
        ("out/x1".into(), b"X1".to_vec()),
      ],
      hardlinks: vec![("keep/hx0".into(), "out/x0".into())],
      modes: vec![
        ("a/b/c/f0".into(), 0o640),
        ("a/b/c/f1".into(), 0o750),
        ("out/x0".into(), 0o600),
        ("out/x1".into(), 0o644),
      ],
      xattrs: vec![
        ("a/b/c/f0".into(), "user.k".into(), b"f0".to_vec()),
        ("out/x0".into(), "user.k".into(), b"x0".to_vec()),
        ("out/x1".into(), "user.k".into(), b"x1".to_vec()),
      ],
      dirs: vec![
        "a".into(),
        "a/b".into(),
        "a/b/c".into(),
        "keep".into(),
        "out".into(),
      ],
      ..crate::origin::Origin::default()
    })
  };
  assert_constant_wave_rebase(
    make_nested,
    &inc3,
    "R29-M1 nested replaced dirs + hardlinks",
  );
  assert_rebase_posix_and_resubmit(
    make_nested,
    &inc3,
    "R29-M1 nested replaced dirs + hardlinks resubmit",
  );

  // (4) Bidirected 40-dir replaced-dir chain (must not degrade to K graph builds).
  const CHAIN_DIRS: usize = 40;
  let mut files4 = Vec::with_capacity(CHAIN_DIRS * 2);
  let mut dirs4 = Vec::with_capacity(CHAIN_DIRS);
  let mut d4 = Draft::default();
  for idx in 0..CHAIN_DIRS {
    let dir = format!("d{idx:02}");
    dirs4.push(dir.clone());
    d4.alone(OpKind::Rmdir, &dir);
    d4.alone(OpKind::Mkdir, &dir);
  }
  for idx in 0..(CHAIN_DIRS - 1) {
    let a = format!("d{idx:02}/a");
    let b = format!("d{:02}/b", idx + 1);
    let c = format!("d{:02}/c", idx + 1);
    let e = format!("d{idx:02}/e");
    files4.push((a.clone(), format!("A{idx:02}").into_bytes()));
    files4.push((c.clone(), format!("C{idx:02}").into_bytes()));
    d4.naming(OpKind::Rename, &b, &a);
    d4.naming(OpKind::Rename, &e, &c);
  }
  let inc4 = increment(d4, 0, 1004);
  assert_constant_wave_rebase(
    || {
      Green::with_origin(crate::origin::Origin {
        files: files4.clone(),
        dirs: dirs4.clone(),
        ..crate::origin::Origin::default()
      })
    },
    &inc4,
    "R29-M1 40-dir bidirected replaced-dir chain",
  );
}

/// Asserts that no `VolumeOp::RemoveXattr` targets a path freshly `Create`d earlier in `journal`
/// without an intervening `SetXattr` (`A-947` Round-31 `R30-M2`: real POSIX fails with `ENOATTR`).
fn assert_no_remove_xattr_after_create(journal: &[crate::increment::VolumeOp], label: &str) {
  use crate::increment::VolumeOp;
  let mut fresh: BTreeSet<&str> = BTreeSet::new();
  for op in journal {
    match op {
      VolumeOp::Create { path } => {
        fresh.insert(path.as_str());
      }
      VolumeOp::Unlink { path } | VolumeOp::SetXattr { path, .. } => {
        fresh.remove(path.as_str());
      }
      VolumeOp::RemoveXattr { path, name } => {
        assert!(
          !fresh.contains(path.as_str()),
          "{label}: emitted RemoveXattr({path}, {name}) on freshly Created file: {journal:?}"
        );
      }
      _ => {}
    }
  }
}

/// Round-31 `R30-M2`: Do rebase and resubmit (1) 2-file rename swap with standing HEAD modes and
/// xattrs, (2) 2-file swap with explicit `RemoveXattr` on one attr while preserving another,
/// (3) replaced-directory 3-file hub cycle with modes/xattrs + `SetMode` + `Link`, and
/// (4) replaced-directory `Base` hardlink swap through `restate_materialized`. Expect: exact
/// `submit` vs `rebase -> recompose -> resubmit` parity on bytes/modes/xattrs, identical whole
/// and parts journals, and zero `VolumeOp::RemoveXattr` on freshly `Create`d files.
#[test]
fn round31_r30_m2_cycle_break_metadata_preserved_and_create_never_removes_xattr() {
  use crate::ops_doc::NodeOrigin;

  // (1) 2-file swap preserving standing HEAD mode & xattrs on cycle-broken Created destination.
  let make_swap = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec()), ("b".into(), b"BBB".to_vec())],
      modes: vec![("a".into(), 0o644), ("b".into(), 0o644)],
      xattrs: vec![
        ("a".into(), "user.k".into(), b"va".to_vec()),
        ("b".into(), "user.k".into(), b"vb".to_vec()),
      ],
      ..crate::origin::Origin::default()
    })
  };
  let mut d_swap = Draft::default();
  d_swap.naming(OpKind::Rename, "b", "a");
  d_swap.naming(OpKind::Rename, "a", "b");
  let inc_swap = increment(d_swap, 0, 1010);
  let Rebased::Rebased {
    journal: j_swap, ..
  } = make_swap().rebase(&inc_swap)
  else {
    panic!("R30-M2 swap rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_swap, "R30-M2 swap");
  assert_rebase_posix_and_resubmit(make_swap, &inc_swap, "R30-M2 2-file swap");

  // (2) 2-file swap with explicit RemoveXattr(a, user.drop) + standing user.keep.
  let make_swap_drop = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("a".into(), b"AAA".to_vec()), ("b".into(), b"BBB".to_vec())],
      modes: vec![("a".into(), 0o644), ("b".into(), 0o644)],
      xattrs: vec![
        ("a".into(), "user.drop".into(), b"1".to_vec()),
        ("a".into(), "user.keep".into(), b"2".to_vec()),
        ("b".into(), "user.keep".into(), b"3".to_vec()),
      ],
      ..crate::origin::Origin::default()
    })
  };
  let mut d_drop = Draft::default();
  d_drop.naming(OpKind::Rename, "b", "a");
  d_drop.naming(OpKind::Rename, "a", "b");
  d_drop.attribute("a", "user.drop", b"");
  let inc_drop = increment(d_drop, 0, 1011);
  let Rebased::Rebased {
    journal: j_drop, ..
  } = make_swap_drop().rebase(&inc_drop)
  else {
    panic!("R30-M2 swap+drop rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_drop, "R30-M2 swap+drop");
  assert_rebase_posix_and_resubmit(make_swap_drop, &inc_drop, "R30-M2 swap+drop");

  // (3) Nested replaced-directory hub cycle with standing modes/xattrs + explicit SetMode.
  let make_hub = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![
        ("d/f1".into(), b"111".to_vec()),
        ("d/sub/f2".into(), b"222".to_vec()),
        ("out/f3".into(), b"333".to_vec()),
      ],
      dirs: vec!["d".into(), "d/sub".into(), "out".into()],
      modes: vec![
        ("d/f1".into(), 0o640),
        ("d/sub/f2".into(), 0o750),
        ("out/f3".into(), 0o600),
      ],
      xattrs: vec![
        ("d/f1".into(), "user.k".into(), b"v1".to_vec()),
        ("d/sub/f2".into(), "user.k".into(), b"v2".to_vec()),
        ("out/f3".into(), "user.k".into(), b"v3".to_vec()),
      ],
      ..crate::origin::Origin::default()
    })
  };
  let mut d_hub = Draft::default();
  for dir in ["d", "d/sub"] {
    d_hub.alone(OpKind::Rmdir, dir);
    d_hub.alone(OpKind::Mkdir, dir);
  }
  d_hub.naming(OpKind::Rename, "out/f3", "d/f1");
  d_hub.naming(OpKind::Rename, "d/sub/f2", "out/f3");
  d_hub.naming(OpKind::Rename, "d/f1", "d/sub/f2");
  draft_link(&mut d_hub, "d/sub/hl", "d/f1", NodeOrigin::Base);
  d_hub.mode("out/f3", 0o777);
  let inc_hub = increment(d_hub, 0, 1012);
  let Rebased::Rebased { journal: j_hub, .. } = make_hub().rebase(&inc_hub) else {
    panic!("R30-M2 hub rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_hub, "R30-M2 hub");
  assert_rebase_posix_and_resubmit(make_hub, &inc_hub, "R30-M2 hub resubmit");

  // (4) Materialized regular-file swap must never emit RemoveXattr on freshly Created d/a.
  let make_mat = || {
    Green::with_origin(crate::origin::Origin {
      files: vec![("d/a".into(), b"A".to_vec()), ("d/b".into(), b"B".to_vec())],
      dirs: vec!["d".into()],
      xattrs: vec![("d/a".into(), "user.note".into(), b"from_a".to_vec())],
      ..crate::origin::Origin::default()
    })
  };
  let mut d_mat = Draft::default();
  d_mat.alone(OpKind::Rmdir, "d");
  d_mat.alone(OpKind::Mkdir, "d");
  d_mat.alone(OpKind::Unlink, "d/a");
  d_mat.alone(OpKind::Unlink, "d/b");
  draft_link(&mut d_mat, "d/a", "d/b", NodeOrigin::Base);
  draft_link(&mut d_mat, "d/b", "d/a", NodeOrigin::Base);
  let inc_mat = increment(d_mat, 0, 1013);
  let Rebased::Rebased { journal: j_mat, .. } = make_mat().rebase(&inc_mat) else {
    panic!("R30-M2 materialized swap rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_mat, "R30-M2 materialized swap");
  assert_rebase_posix_and_resubmit(make_mat, &inc_mat, "R30-M2 materialized swap");
}

/// Builds a `len`-file rename shift chain `f00000 -> f00001 -> ... -> f{len:05}` with an optional
/// unrelated path `outside` (`A-947` Round-31 `R30-M3`).
fn rename_chain_fixture(len: usize, with_outside: bool) -> (crate::origin::Origin, Increment) {
  let mut origin = crate::origin::Origin::default();
  let mut draft = Draft::default();
  for idx in 0..len {
    let src = format!("f{idx:05}");
    let dst = format!("f{:05}", idx.saturating_add(1));
    origin.files.push((src.clone(), idx.to_le_bytes().to_vec()));
    draft.naming(OpKind::Rename, &dst, &src);
  }
  if with_outside {
    origin.files.push(("outside".into(), b"OUT".to_vec()));
  }
  (origin, increment(draft, 0, 1014))
}

/// Verifies `Green::compute` + `Green::judge_computed` parity against serial `submit_resolved`
/// over one intervening `advance` commit, asserting the expected rejudged-unit bound (`A-947`
/// Round-31 `R30-M3`).
fn assert_computed_parity_over(
  origin: &crate::origin::Origin,
  work: &Increment,
  advance: &Increment,
  expect_rejudged: Option<bool>,
  label: &str,
) {
  let mut g_computed = Green::with_origin(origin.clone());
  let mut g_serial = Green::with_origin(origin.clone());
  let computed = g_computed.compute(work).expect("compute work");
  assert_eq!(
    g_computed.submit(advance),
    Outcome::Accepted { version: 1 },
    "{label}: computed advance"
  );
  assert_eq!(
    g_serial.submit(advance),
    Outcome::Accepted { version: 1 },
    "{label}: serial advance"
  );
  let before = g_computed.judged_again();
  let judged = g_computed
    .judge_computed(work, computed)
    .expect("judge over advance");
  let rejudged = g_computed.judged_again().saturating_sub(before);
  match expect_rejudged {
    Some(false) => assert_eq!(rejudged, 0, "{label}: expected 0 rejudged units"),
    Some(true) => assert!(rejudged > 0, "{label}: expected >0 rejudged units"),
    None => {}
  }
  assert_eq!(
    g_computed.commit_judgment(judged),
    g_serial.submit_resolved(work),
    "{label}: outcome mismatch"
  );
  assert_eq!(
    g_computed.head_identity(),
    g_serial.head_identity(),
    "{label}: head identity mismatch"
  );
}

/// Round-31 `R30-M3`: Do compute and re-judge a 512-file rename shift chain via `Green::compute`
/// and `Green::judge_computed` against (1) an unrelated commit on `outside` (`again == 0` units
/// rejudged), (2) a conflicting create at the chain tail `f00512`, and (3) a transitive
/// cleared-destination hardlink relink turning a chain edge between no-op and real rename. Expect:
/// exact parity with serial `Green::submit_resolved` on every step without O(N^2) footprint walks.
#[test]
fn round31_r30_m3_deciding_rename_chain_linear_and_computed_parity() {
  use crate::ops_doc::NodeOrigin;

  const CHAIN_LEN: usize = 512;
  let (origin, work) = rename_chain_fixture(CHAIN_LEN, true);

  let mut d_out = Draft::default();
  d_out.content(OpKind::Overwrite, "outside", 0, b"NEW");
  assert_computed_parity_over(
    &origin,
    &work,
    &increment(d_out, 0, 1015),
    Some(false),
    "R30-M3 unrelated outside",
  );

  let tail_name = format!("f{CHAIN_LEN:05}");
  let mut d_tail = Draft::default();
  d_tail.alone(OpKind::Create, &tail_name);
  d_tail.content(OpKind::Insert, &tail_name, 0, b"BLOCK");
  assert_computed_parity_over(
    &origin,
    &work,
    &increment(d_tail, 0, 1016),
    Some(true),
    "R30-M3 chain tail conflict",
  );

  let hl_origin = crate::origin::Origin {
    files: vec![("a".into(), b"A".to_vec()), ("d".into(), b"D".to_vec())],
    hardlinks: vec![("b".into(), "a".into()), ("c".into(), "a".into())],
    ..crate::origin::Origin::default()
  };
  let mut d_chain = Draft::default();
  d_chain.naming(OpKind::Rename, "b", "a");
  d_chain.naming(OpKind::Rename, "c", "b");
  d_chain.naming(OpKind::Rename, "d", "c");
  let mut d_relink = Draft::default();
  d_relink.alone(OpKind::Unlink, "d");
  draft_link(&mut d_relink, "d", "a", NodeOrigin::Base);
  assert_computed_parity_over(
    &hl_origin,
    &increment(d_chain, 0, 1017),
    &increment(d_relink, 0, 1018),
    Some(true),
    "R30-M3 transitive hardlink relink",
  );
}

/// Builds the replaced-directory cycle fixture where `d2/l` materializes `d1/a` and `d2/x` links
/// from `d2/l` (`A-947` Round-32 `R31-M1`).
fn r31_m1_materialized_cycle_draft() -> Draft {
  use crate::ops_doc::NodeOrigin;

  let mut draft = Draft::default();
  for dir in ["d1", "d2"] {
    draft.alone(OpKind::Rmdir, dir);
    draft.alone(OpKind::Mkdir, dir);
  }
  draft.naming(OpKind::Rename, "d2/x", "d1/a");
  draft.naming(OpKind::Rename, "d1/y", "d2/b");
  draft.naming(OpKind::Rename, "d1/z", "d2/x");
  draft_link(&mut draft, "d2/l", "d1/a", NodeOrigin::Base);
  draft_link(&mut draft, "d1/m", "d2/b", NodeOrigin::Base);
  draft
}

/// Round-32 `R31-M1`: Do rebase and resubmit a replaced-directory hardlink cycle whose broken
/// regular-file leader `d2/l` receives (1) redirected `RemoveXattr("d2/x", "user.k")` and
/// (2) redirected `RemoveXattr("d2/x", "user.drop")` + `SetXattr("d2/x", "user.k", b"new")` +
/// `SetMode("d2/x", 0o751)`. Expect: exact `submit` vs `rebase -> recompose -> resubmit` parity on
/// bytes/modes/xattrs, zero `RemoveXattr` on freshly `Create`d `d2/l`, and single final `SetXattr`
/// / `SetMode` emission on `d2/l`.
#[test]
fn round32_r31_m1_materialized_leader_folds_redirected_xattr_and_mode_ops() {
  use crate::increment::VolumeOp;

  let make_origin = || crate::origin::Origin {
    files: vec![
      ("d1/a".into(), b"AAA".to_vec()),
      ("d2/b".into(), b"BBB".to_vec()),
      ("d2/x".into(), b"OLDX".to_vec()),
    ],
    dirs: vec!["d1".into(), "d2".into()],
    modes: vec![("d1/a".into(), 0o640)],
    xattrs: vec![
      ("d1/a".into(), "user.k".into(), b"same_v".to_vec()),
      ("d1/a".into(), "user.drop".into(), b"gone".to_vec()),
      ("d2/x".into(), "user.k".into(), b"same_v".to_vec()),
      ("d2/x".into(), "user.drop".into(), b"gone".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };

  let mut d_rm = r31_m1_materialized_cycle_draft();
  d_rm.attribute("d2/x", "user.k", b"");
  let inc_rm = increment(d_rm, 0, 1020);
  let Rebased::Rebased { journal: j_rm, .. } = Green::with_origin(make_origin()).rebase(&inc_rm)
  else {
    panic!("R31-M1 remove rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_rm, "R31-M1 remove");
  assert!(
    !j_rm.iter().any(
      |op| matches!(op, VolumeOp::SetXattr { path, name, .. } if path == "d2/l" && name == "user.k")
    ),
    "R31-M1 must fold RemoveXattr into MaterializedEntry instead of emitting SetXattr(d2/l, user.k): {j_rm:?}"
  );
  assert_rebase_posix_and_resubmit(
    || Green::with_origin(make_origin()),
    &inc_rm,
    "R31-M1 remove",
  );

  let mut d_mix = r31_m1_materialized_cycle_draft();
  d_mix.attribute("d2/x", "user.drop", b"");
  d_mix.attribute("d2/x", "user.k", b"new_v");
  d_mix.mode("d2/x", 0o751);
  let inc_mix = increment(d_mix, 0, 1021);
  let Rebased::Rebased { journal: j_mix, .. } = Green::with_origin(make_origin()).rebase(&inc_mix)
  else {
    panic!("R31-M1 mix rebase failed");
  };
  assert_no_remove_xattr_after_create(&j_mix, "R31-M1 mix");
  let set_k_count = j_mix
    .iter()
    .filter(|op| matches!(op, VolumeOp::SetXattr { path, name, .. } if path == "d2/l" && name == "user.k"))
    .count();
  assert_eq!(
    set_k_count, 1,
    "R31-M1 mix must emit SetXattr(d2/l, user.k) once: {j_mix:?}"
  );
  assert_rebase_posix_and_resubmit(|| Green::with_origin(make_origin()), &inc_mix, "R31-M1 mix");
}

/// Round-32 `R31-S3` / Round-33 `R32-S1`: Do rebase (1) cross-kind `Unlink(file "p") +
/// Mkdir("p") + RemoveXattr("p", "user.k")`, (2) standing-dir `Rmdir("d") + Mkdir("d") +
/// RemoveXattr("d", "user.k")`, and (3) plain `RemoveXattr("d", "user.k")` on a base directory
/// carrying `user.k`. Expect: (1) cross-kind `Unlink + Mkdir` omits `VolumeOp::RemoveXattr` on the
/// new directory; (2) standing-dir `Rmdir + Mkdir + RemoveXattr` keeps `VolumeOp::RemoveXattr` so
/// `submit == rebase -> recompose -> resubmit` achieves exact head-identity parity; (3) plain
/// standing-dir `RemoveXattr` emits `VolumeOp::RemoveXattr`.
#[test]
fn round32_r31_s3_recreated_dir_rebase_omits_remove_xattr_and_preserves_plain_dir_removal() {
  use crate::increment::VolumeOp;

  let origin = crate::origin::Origin {
    files: vec![("p".into(), b"file".to_vec())],
    dirs: vec!["d".into()],
    xattrs: vec![
      ("p".into(), "user.k".into(), b"file_val".to_vec()),
      ("d".into(), "user.k".into(), b"val".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };

  // (1) Cross-kind file -> dir replacement omits stale RemoveXattr on the newly created directory.
  let mut d_cross = Draft::default();
  d_cross.alone(OpKind::Unlink, "p");
  d_cross.alone(OpKind::Mkdir, "p");
  d_cross.attribute("p", "user.k", b"");
  let inc_cross = increment(d_cross, 0, 1022);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased {
    journal: j_cross, ..
  } = head.rebase(&inc_cross)
  else {
    panic!("R32-S1 cross-kind dir rebase failed");
  };
  let RebasedParts::Rebased {
    journal: jp_cross, ..
  } = head.rebase_establishing_parts(&inc_cross, BTreeSet::new())
  else {
    panic!("R32-S1 cross-kind dir parts rebase failed");
  };
  assert_eq!(j_cross, jp_cross);
  assert!(
    !j_cross
      .iter()
      .any(|op| matches!(op, VolumeOp::RemoveXattr { path, .. } if path == "p")),
    "cross-kind Unlink(file)+Mkdir(dir) must omit stale RemoveXattr: {j_cross:?}"
  );

  // (2) Standing-dir Rmdir+Mkdir+RemoveXattr preserves submit == rebase->recompose->resubmit parity.
  let mut d_recreate = Draft::default();
  d_recreate.alone(OpKind::Rmdir, "d");
  d_recreate.alone(OpKind::Mkdir, "d");
  d_recreate.attribute("d", "user.k", b"");
  let inc_recreate = increment(d_recreate, 0, 1024);
  let mut direct = Green::with_origin(origin.clone());
  assert_eq!(
    direct.submit(&inc_recreate),
    Outcome::Accepted { version: 1 }
  );
  assert_eq!(direct.xattr("d", "user.k"), None);
  let Rebased::Rebased {
    version,
    changed,
    journal: j_recreate,
  } = head.rebase(&inc_recreate)
  else {
    panic!("R32-S1 standing-dir recreate rebase failed");
  };
  let mut resub = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &j_recreate,
    &changed,
    "R32-S1 standing-dir recreate",
  );
  assert_eq!(resub.xattr("d", "user.k"), None);
  assert_eq!(resub.head_identity(), direct.head_identity());

  // (3) Plain standing-dir RemoveXattr still emits VolumeOp::RemoveXattr.
  let mut d_plain = Draft::default();
  d_plain.attribute("d", "user.k", b"");
  let inc_plain = increment(d_plain, 0, 1023);
  let Rebased::Rebased {
    journal: j_plain, ..
  } = head.rebase(&inc_plain)
  else {
    panic!("R31-S3 plain dir rebase failed");
  };
  assert!(
    j_plain.iter().any(
      |op| matches!(op, VolumeOp::RemoveXattr { path, name } if path == "d" && name == "user.k")
    ),
    "standing dir must still emit RemoveXattr: {j_plain:?}"
  );
}

/// Asserts exact metadata parity (`mode` and named `xattrs`) between `direct` submit and
/// `rebase -> recompose -> resubmit` on `probe_paths`, returning the resubmitted `Green`.
fn assert_rebase_metadata_parity(
  make_origin: &dyn Fn() -> crate::origin::Origin,
  inc: &Increment,
  probe_paths: &[(&str, &[&str])],
  label: &str,
) -> Green {
  let mut direct = Green::with_origin(make_origin());
  assert_eq!(
    direct.submit(inc),
    Outcome::Accepted { version: 1 },
    "{label}: direct submit failed"
  );
  let head = Green::with_origin(make_origin());
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: parts_journal,
    ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  assert_eq!(journal, parts_journal, "{label}: whole vs parts journal");
  assert_no_remove_xattr_after_create(&journal, label);
  let resub = compose_and_submit_journal(
    || Green::with_origin(make_origin()),
    version,
    &journal,
    &changed,
    label,
  );
  for &(path, names) in probe_paths {
    let d_home = direct.hardlink(path).unwrap_or(path);
    let r_home = resub.hardlink(path).unwrap_or(path);
    assert_eq!(
      resub.mode(r_home),
      direct.mode(d_home),
      "{label}: mode mismatch on {path}"
    );
    for &name in names {
      assert_eq!(
        resub.xattr(r_home, name),
        direct.xattr(d_home, name),
        "{label}: xattr({path}, {name}) mismatch"
      );
    }
  }
  resub
}

/// Round-33 `R32-M2`: Do submit and rebase->recompose->resubmit (1) direct non-redirected
/// `RemoveXattr` on a materialized `Base` hardlink leader (`d/f`), (2) a `LinkFromSurvivor`
/// regular-file rename (`d/a -> d/b`) linked onto a materialized leader (`d/c`) where `d/a` holds
/// `user.a` absent on `d/b` (`A-618` standing destination baseline), and (3) a `LinkFromSurvivor`
/// rename onto a fresh destination (`d/fresh`) with no HEAD metadata. Expect: exact `submit ==
/// rebase -> recompose -> resubmit` parity on bytes, modes, and xattrs with zero `RemoveXattr`
/// after `Create`.
#[test]
fn round33_r32_m2_materialized_leader_direct_remove_xattr_and_survivor_rename_baseline() {
  use crate::ops_doc::NodeOrigin;

  // Case 1: direct non-redirected RemoveXattr on materialized leader preserves hand-over xattrs.
  let make_case1 = || crate::origin::Origin {
    dirs: vec!["d".into()],
    files: vec![
      ("d/a".into(), b"AAA".to_vec()),
      ("d/f".into(), b"FFF".to_vec()),
    ],
    xattrs: vec![
      ("d/a".into(), "user.old".into(), b"FROM_A".to_vec()),
      ("d/a".into(), "user.keep".into(), b"KEEP".to_vec()),
      ("d/f".into(), "user.old".into(), b"FROM_F".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d1 = Draft::default();
  d1.alone(OpKind::Unlink, "d/a");
  d1.alone(OpKind::Unlink, "d/f");
  d1.alone(OpKind::Rmdir, "d");
  d1.alone(OpKind::Mkdir, "d");
  draft_link(&mut d1, "d/f", "d/a", NodeOrigin::Base);
  d1.attribute("d/f", "user.old", b"");
  let r1 = assert_rebase_metadata_parity(
    &make_case1,
    &increment(d1, 0, 1030),
    &[("d/f", &["user.old", "user.keep"])],
    "R32-M2 Case 1 direct RemoveXattr",
  );
  assert_eq!(r1.xattr("d/f", "user.old"), Some(&b"FROM_A"[..]));

  // Case 2: LinkFromSurvivor + materialized leader seeds A-618 destination baseline (d/b).
  let make_case2 = || crate::origin::Origin {
    dirs: vec!["d".into()],
    files: vec![
      ("d/a".into(), b"AAA".to_vec()),
      ("d/b".into(), b"BBB".to_vec()),
    ],
    modes: vec![("d/a".into(), 0o600), ("d/b".into(), 0o700)],
    xattrs: vec![
      ("d/a".into(), "user.a".into(), b"1".to_vec()),
      ("d/a".into(), "user.b".into(), b"2".to_vec()),
      ("d/b".into(), "user.b".into(), b"OLD_B".to_vec()),
      ("d/b".into(), "user.only_b".into(), b"KEEP_B".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.alone(OpKind::Rmdir, "d");
  d2.alone(OpKind::Mkdir, "d");
  d2.naming(OpKind::Rename, "d/b", "d/a");
  d2.naming(OpKind::Rename, "d/a", "d/b");
  draft_link(&mut d2, "d/c", "d/a", NodeOrigin::Base);
  d2.mode("d/b", 0o755);
  d2.attribute("d/b", "user.b", b"NEW");
  d2.attribute("d/b", "user.a", b"");
  let r2 = assert_rebase_metadata_parity(
    &make_case2,
    &increment(d2, 0, 1031),
    &[
      ("d/b", &["user.a", "user.b", "user.only_b"]),
      ("d/a", &["user.a", "user.b"]),
    ],
    "R32-M2 Case 2 LinkFromSurvivor A-618 baseline",
  );
  let r2_home = r2.hardlink("d/b").unwrap_or("d/b");
  assert_eq!(r2.xattr(r2_home, "user.a"), None);
  assert_eq!(r2.xattr(r2_home, "user.b"), Some(&b"NEW"[..]));
  assert_eq!(r2.xattr(r2_home, "user.only_b"), Some(&b"KEEP_B"[..]));
  assert_eq!(r2.mode(r2_home), Some(0o755));

  // Case 2b: LinkFromSurvivor onto fresh destination drops source metadata (matches Green::submit).
  let mut d3 = Draft::default();
  d3.alone(OpKind::Rmdir, "d");
  d3.alone(OpKind::Mkdir, "d");
  d3.naming(OpKind::Rename, "d/fresh", "d/a");
  d3.alone(OpKind::Unlink, "d/b");
  draft_link(&mut d3, "d/c", "d/a", NodeOrigin::Base);
  let r3 = assert_rebase_metadata_parity(
    &make_case2,
    &increment(d3, 0, 1032),
    &[("d/fresh", &["user.a", "user.b"])],
    "R32-M2 Case 2b fresh rename destination",
  );
  let r3_home = r3.hardlink("d/fresh").unwrap_or("d/fresh");
  assert_eq!(r3.mode(r3_home), None);
  assert_eq!(r3.xattr(r3_home, "user.a"), None);
}

/// Round-33 `R32-M3`: Do rebase (1) a cross-kind materialized `SpecialNode::Fifo` replacing a
/// HEAD regular file carrying `user.old` and (2) direct `Unlink(file) + Mknod(fifo) +
/// RemoveXattr(user.old)`. Expect: zero `VolumeOp::RemoveXattr` emitted after cross-kind `Mknod`
/// (avoiding real APFS `ENOATTR`) while preserving `SetXattr` for the source FIFO's attributes.
#[test]
fn round33_r32_m3_cross_kind_materialized_special_omits_remove_xattr() {
  use crate::increment::VolumeOp;
  use crate::ops_doc::NodeOrigin;

  let fifo = crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  };
  let origin = crate::origin::Origin {
    dirs: vec!["d".into()],
    specials: vec![("d/s".into(), fifo)],
    files: vec![("d/f".into(), b"FFF".to_vec())],
    xattrs: vec![
      ("d/f".into(), "user.old".into(), b"OLD".to_vec()),
      ("d/s".into(), "user.s".into(), b"VS".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };

  // (1) Materialized cross-kind Special replacing regular file d/f.
  let mut d_mat = Draft::default();
  d_mat.alone(OpKind::Unlink, "d/s");
  d_mat.alone(OpKind::Unlink, "d/f");
  d_mat.alone(OpKind::Rmdir, "d");
  d_mat.alone(OpKind::Mkdir, "d");
  draft_link(&mut d_mat, "d/f", "d/s", NodeOrigin::Base);
  let inc_mat = increment(d_mat, 0, 1033);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased { journal: j_mat, .. } = head.rebase(&inc_mat) else {
    panic!("R32-M3 materialized special rebase failed");
  };
  let RebasedParts::Rebased {
    journal: jp_mat, ..
  } = head.rebase_establishing_parts(&inc_mat, BTreeSet::new())
  else {
    panic!("R32-M3 materialized special parts rebase failed");
  };
  assert_eq!(j_mat, jp_mat);
  assert!(
    !j_mat
      .iter()
      .any(|op| matches!(op, VolumeOp::RemoveXattr { path, .. } if path == "d/f")),
    "cross-kind materialized Mknod must not emit RemoveXattr: {j_mat:?}"
  );
  assert!(
    j_mat.iter().any(|op| matches!(
      op,
      VolumeOp::SetXattr { path, name, value }
        if path == "d/f" && name == "user.s" && value == b"VS"
    )),
    "cross-kind materialized Mknod must preserve source FIFO xattr: {j_mat:?}"
  );

  // (2) Direct same-type Effect::Special replacing d/s (Fifo mtime 0 -> 1) + RemoveXattr emits
  // RemoveXattr BEFORE Unlink+Mknod (zero ENOATTR on the newly created FIFO) and preserves full
  // submit == rebase -> recompose -> resubmit parity (`A-947` Round-34 `R33-M1`).
  let fifo2 = crate::special::SpecialNode { mtime: 1, ..fifo };
  let mut d_dir = Draft::default();
  d_dir.content(OpKind::Mknod, "d/s", 0, &fifo2.encode());
  d_dir.attribute("d/s", "user.s", b"");
  let inc_dir = increment(d_dir, 0, 1034);
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(&inc_dir), Outcome::Accepted { version: 1 });
  assert_eq!(g_sub.xattr("d/s", "user.s"), None);
  let Rebased::Rebased {
    version,
    changed,
    journal: j_dir,
  } = head.rebase(&inc_dir)
  else {
    panic!("R32-M3 direct same-type Mknod rebase failed");
  };
  let RebasedParts::Rebased {
    journal: jp_dir, ..
  } = head.rebase_establishing_parts(&inc_dir, BTreeSet::new())
  else {
    panic!("R32-M3 direct same-type Mknod parts rebase failed");
  };
  assert_eq!(j_dir, jp_dir);
  assert_remove_xattr_strictly_before_unlink_and_mknod(&j_dir, "d/s", "user.s", "R33-M1 Case 2");
  let g_resub = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &j_dir,
    &changed,
    "R33-M1 Case 2",
  );
  assert_eq!(g_resub.special("d/s"), g_sub.special("d/s"));
  assert_eq!(g_resub.xattr("d/s", "user.s"), None);
}

/// Asserts that `journal` emits `RemoveXattr(target, attr)` strictly before `Unlink(target)` and
/// `Mknod(target)`, and emits zero `RemoveXattr(target, ..)` after `Mknod(target)` (`R33-M1`).
fn assert_remove_xattr_strictly_before_unlink_and_mknod(
  journal: &[crate::increment::VolumeOp],
  target: &str,
  attr: &str,
  label: &str,
) {
  use crate::increment::VolumeOp;
  let rm_pos = journal.iter().position(
    |op| matches!(op, VolumeOp::RemoveXattr { path, name } if path == target && name == attr),
  );
  let unlink_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Unlink { path } if path == target));
  let mknod_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Mknod { path, .. } if path == target));
  let (Some(r), Some(u), Some(m)) = (rm_pos, unlink_pos, mknod_pos) else {
    panic!("{label}: missing RemoveXattr/Unlink/Mknod for {target}: {journal:?}");
  };
  assert!(
    r < u && u < m,
    "{label}: expected RemoveXattr({r}) < Unlink({u}) < Mknod({m}): {journal:?}"
  );
  assert!(
    !journal[m..]
      .iter()
      .any(|op| matches!(op, VolumeOp::RemoveXattr { path, .. } if path == target)),
    "{label}: post-Mknod RemoveXattr would fail APFS ENOATTR: {journal:?}"
  );
}

/// Builds a `SpecialNode::Fifo` with `mtime` for `R33-M1` tests.
fn test_fifo(mtime: i64) -> crate::special::SpecialNode {
  crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Fifo,
    uid: 0,
    gid: 0,
    atime: 0,
    mtime,
    ctime: 0,
    btime: 0,
  }
}

/// Builds a `SpecialNode::Gitlink` with commit byte `byte` for `R33-M1` tests.
fn test_gitlink(byte: u8) -> crate::special::SpecialNode {
  crate::special::SpecialNode {
    kind: crate::special::SpecialKind::Gitlink {
      commit: crate::push::ObjectKey::new(&[byte; 20]).expect("20-byte sha1"),
    },
    uid: 0,
    gid: 0,
    atime: 0,
    mtime: 0,
    ctime: 0,
    btime: 0,
  }
}

/// Verifies whole == parts rebase, pre-unlink `RemoveXattr` ordering, and exact `submit` vs
/// `rebase -> recompose -> resubmit` parity for a same-type `SpecialNode` increment (`R33-M1`).
fn assert_r33_m1_special_parity(
  origin: &crate::origin::Origin,
  inc: &Increment,
  (target, cleared_attr): (&str, &str),
  label: &str,
) -> Green {
  let mut g_dir = Green::with_origin(origin.clone());
  assert_eq!(g_dir.submit(inc), Outcome::Accepted { version: 1 });
  assert_eq!(g_dir.xattr(target, cleared_attr), None);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  assert_remove_xattr_strictly_before_unlink_and_mknod(&journal, target, cleared_attr, label);
  assert_posix_rebase_oracle(head, inc, label);
  let mut g_resub = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &journal,
    &changed,
    label,
  );
  assert_eq!(
    g_resub.head_identity(),
    g_dir.head_identity(),
    "{label}: resubmitted head identity diverged"
  );
  g_resub
}

/// Round-34 `R33-M1`: Do test all 4 same-type `SpecialNode` xattr & APFS `ENOATTR` parity cases:
/// (1) `compose_volume_planned` on `Unlink + Mknod(Fifo mtime 0->1) + RemoveXattr`, (2) direct
/// `Gitlink(commit 1->2) + RemoveXattr` rebase parity, (3) materialized different-mtime FIFO
/// replacing a HEAD FIFO with `user.old`, and (4) materialized identical FIFO replacing a HEAD
/// FIFO with `user.old`. Expect: pre-unlink `RemoveXattr` strictly before `Unlink < Mknod`, zero
/// post-`Mknod` `RemoveXattr`, identical whole/parts journals, and exact resubmit parity.
#[test]
fn round34_r33_m1_same_type_special_updates_and_pre_unlink_xattr_parity() {
  use crate::increment::{VolumeOp, compose_volume_planned};
  use crate::ops_doc::NodeOrigin;

  // (1) compose_volume_planned on same-type differing Fifo mtime 0 -> 1 + RemoveXattr.
  let o1 = crate::origin::Origin {
    dirs: vec!["d".into()],
    specials: vec![("d/s".into(), test_fifo(0))],
    xattrs: vec![("d/s".into(), "user.s".into(), b"VS".to_vec())],
    ..crate::origin::Origin::default()
  };
  let j1 = [
    VolumeOp::Unlink { path: "d/s".into() },
    VolumeOp::Mknod {
      path: "d/s".into(),
      node: test_fifo(1),
      mode: 0o644,
    },
    VolumeOp::RemoveXattr {
      path: "d/s".into(),
      name: "user.s".into(),
    },
  ];
  let g1 = Green::with_origin(o1.clone());
  let (doc1, plan1) = compose_volume_planned(&g1.base_at(0), &j1).expect("case 1 compose");
  let post1 = pack_post_state(&doc1, &plan1, &BTreeMap::new(), &j1, "R33-M1 case 1");
  let inc1 = Increment {
    id: [0xA1; 32],
    base: 0,
    doc: doc1,
    post_state: post1,
    named: Default::default(),
    evidence: Vec::new(),
  };
  let res1 = assert_r33_m1_special_parity(&o1, &inc1, ("d/s", "user.s"), "R33-M1 case 1 fifo");
  assert_eq!(res1.special("d/s"), Some(test_fifo(1)));

  // (2) Gitlink commit 1 -> 2 + RemoveXattr rebase parity.
  let o2 = crate::origin::Origin {
    specials: vec![("sub".into(), test_gitlink(1))],
    modes: vec![("sub".into(), 0o644)],
    xattrs: vec![("sub".into(), "user.s".into(), b"VS".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.content(OpKind::Mknod, "sub", 0, &test_gitlink(2).encode());
  d2.attribute("sub", "user.s", b"");
  let inc2 = increment(d2, 0, 1041);
  let res2 = assert_r33_m1_special_parity(&o2, &inc2, ("sub", "user.s"), "R33-M1 case 2 gitlink");
  assert_eq!(res2.special("sub"), Some(test_gitlink(2)));

  // (3) Materialized different-mtime FIFO and (4) identical FIFO replacing HEAD FIFO.
  for (label, src_mtime, id_seed) in [
    ("R33-M1 case 3 diff-mtime materialized fifo", 1i64, 1042u64),
    ("R33-M1 case 4 identical materialized fifo", 0i64, 1043u64),
  ] {
    let origin = crate::origin::Origin {
      dirs: vec!["d".into()],
      specials: vec![
        ("d/s".into(), test_fifo(src_mtime)),
        ("d/f".into(), test_fifo(0)),
      ],
      modes: vec![("d/s".into(), 0o644), ("d/f".into(), 0o644)],
      xattrs: vec![
        ("d/f".into(), "user.old".into(), b"OLD".to_vec()),
        ("d/s".into(), "user.s".into(), b"VS".to_vec()),
      ],
      ..crate::origin::Origin::default()
    };
    let mut draft = Draft::default();
    draft.alone(OpKind::Unlink, "d/s");
    draft.alone(OpKind::Unlink, "d/f");
    draft.alone(OpKind::Rmdir, "d");
    draft.alone(OpKind::Mkdir, "d");
    draft_link(&mut draft, "d/f", "d/s", NodeOrigin::Base);
    let inc = increment(draft, 0, id_seed);
    let resub = assert_r33_m1_special_parity(&origin, &inc, ("d/f", "user.old"), label);
    assert_eq!(resub.special("d/f"), Some(test_fifo(src_mtime)));
    assert_eq!(resub.xattr("d/f", "user.s"), Some(&b"VS"[..]));
  }
}

/// Verifies `CopyTree` + post-copy `Rmdir` rebase has `REPLAY_CYCLE_FALLBACKS == 0`, identical
/// whole/parts journals, child `Rmdir` before parent `Rmdir`, and strict `PosixFs` parity.
fn assert_r33_m2_copy_rmdir_acyclic(
  origin: &crate::origin::Origin,
  inc: &Increment,
  (child_dir, parent_dir): (&str, &str),
  label: &str,
) {
  use crate::increment::VolumeOp;
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(inc), Outcome::Accepted { version: 1 });
  let fb_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased { journal, .. } = head.rebase(inc) else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  let fb_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  assert_eq!(
    fb_after, fb_before,
    "{label}: CopyTree/Rmdir 2-cycle tripped REPLAY_CYCLE_FALLBACKS"
  );
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  let child_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Rmdir { path } if path == child_dir))
    .unwrap_or_else(|| panic!("{label}: missing Rmdir({child_dir}): {journal:?}"));
  let parent_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Rmdir { path } if path == parent_dir))
    .unwrap_or_else(|| panic!("{label}: missing Rmdir({parent_dir}): {journal:?}"));
  assert!(
    child_pos < parent_pos,
    "{label}: Rmdir({child_dir})@{child_pos} must precede Rmdir({parent_dir})@{parent_pos}: {journal:?}"
  );
  assert_posix_rebase_oracle(head, inc, label);
}

/// Round-34 `R33-M2`: Do rebase all 3 `CopyTree` + post-copy `Rmdir` shapes: (1) nested replacing
/// dir copy under copied `Rmdir`, (2) nested replacing file copy under `Rmdir(dst/p) + Rmdir(dst)`,
/// and (3) single `Copy(s1 -> c)` emptied and `Rmdir`'d bottom-up. Expect: zero
/// `REPLAY_CYCLE_FALLBACKS`, child `Rmdir` strictly before parent `Rmdir`, identical whole/parts
/// journals, and strict `PosixFs` parity (no `ENOTEMPTY`).
#[test]
fn round34_r33_m2_copytree_post_copy_rmdir_acyclic_bottom_up() {
  // (1) Copy(s1->c) + Copy(s3->c/d/sub, replace) + Unlink(c/d/a) + Rmdir(c/d/sub) + Rmdir(c/d)
  let o1 = crate::origin::Origin {
    dirs: vec!["s1".into(), "s1/d".into(), "s1/d/sub".into(), "s3".into()],
    files: vec![
      ("s1/d/a".into(), b"A".to_vec()),
      ("s1/d/sub/old".into(), b"OLD".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d1 = Draft::default();
  d1.copy("c", "s1", 0, false);
  d1.copy("c/d/sub", "s3", 0, true);
  d1.alone(OpKind::Unlink, "c/d/a");
  d1.alone(OpKind::Rmdir, "c/d/sub");
  d1.alone(OpKind::Rmdir, "c/d");
  assert_r33_m2_copy_rmdir_acyclic(
    &o1,
    &increment(d1, 0, 1044),
    ("c/d/sub", "c/d"),
    "R33-M2 case 1",
  );

  // (2) Copy(src->dst) + Copy(other->dst/p/sub, replace) + Unlink(dst/p/sub) + Rmdir(dst/p) + Rmdir(dst)
  let o2 = crate::origin::Origin {
    dirs: vec!["src".into(), "src/p".into(), "src/p/sub".into()],
    files: vec![
      ("src/p/sub/z".into(), b"deep".to_vec()),
      ("other".into(), b"file".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.copy("dst", "src", 0, false);
  d2.copy("dst/p/sub", "other", 0, true);
  d2.alone(OpKind::Unlink, "dst/p/sub");
  d2.alone(OpKind::Rmdir, "dst/p");
  d2.alone(OpKind::Rmdir, "dst");
  assert_r33_m2_copy_rmdir_acyclic(
    &o2,
    &increment(d2, 0, 1045),
    ("dst/p", "dst"),
    "R33-M2 case 2",
  );

  // (3) Single Copy(s1->c) emptied + Rmdir(c/d) + Rmdir(c)
  let o3 = crate::origin::Origin {
    dirs: vec!["s1".into(), "s1/d".into()],
    files: vec![("s1/d/a".into(), b"A".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d3 = Draft::default();
  d3.copy("c", "s1", 0, false);
  d3.alone(OpKind::Unlink, "c/d/a");
  d3.alone(OpKind::Rmdir, "c/d");
  d3.alone(OpKind::Rmdir, "c");
  assert_r33_m2_copy_rmdir_acyclic(&o3, &increment(d3, 0, 1046), ("c/d", "c"), "R33-M2 case 3");
}

/// Asserts that `origin` + `inc` rebases identically under whole/parts without emitting any
/// `RemoveXattr` on `shared_path`, passes the POSIX replay oracle, and optionally round-trips
/// `recompose -> resubmit` to the exact direct `submit` head identity (`A-947` Round-35 `R34-M1`).
fn assert_r34_m1_shared_special_case(
  origin: &crate::origin::Origin,
  inc: &Increment,
  shared_path: &str,
  check_resubmit: bool,
  label: &str,
) -> Green {
  use crate::increment::VolumeOp;
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(inc), Outcome::Accepted { version: 1 });
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  assert!(
    !journal
      .iter()
      .any(|op| matches!(op, VolumeOp::RemoveXattr { path, .. } if path == shared_path)),
    "{label}: must never emit RemoveXattr on shared special inode {shared_path}: {journal:?}"
  );
  assert_posix_rebase_oracle(head, inc, label);
  if check_resubmit {
    let mut g_resub = compose_and_submit_journal(
      || Green::with_origin(origin.clone()),
      version,
      &journal,
      &changed,
      label,
    );
    assert_eq!(
      g_resub.head_identity(),
      g_sub.head_identity(),
      "{label}: resubmitted head identity diverged"
    );
    return g_resub;
  }
  g_sub
}

/// Builds Case 1 (and its identical-FIFO / explicit-RemoveXattr variants) of `R34-M1`.
fn r34_m1_case1_fixture(
  s2_mtime: i64,
  add_explicit_remove: bool,
  id_seed: u64,
) -> (crate::origin::Origin, Increment) {
  use crate::ops_doc::NodeOrigin;
  let origin = crate::origin::Origin {
    dirs: vec!["d".into()],
    specials: vec![
      ("d/s1".into(), test_fifo(0)),
      ("d/s2".into(), test_fifo(s2_mtime)),
    ],
    modes: vec![("d/s1".into(), 0o644), ("d/s2".into(), 0o644)],
    xattrs: vec![
      ("d/s1".into(), "user.s1".into(), b"V1".to_vec()),
      ("d/s2".into(), "user.s2".into(), b"V2".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut draft = Draft::default();
  draft_link(&mut draft, "h", "d/s1", NodeOrigin::Base);
  draft.alone(OpKind::Unlink, "d/s1");
  draft.alone(OpKind::Unlink, "d/s2");
  draft.alone(OpKind::Rmdir, "d");
  draft.alone(OpKind::Mkdir, "d");
  draft_link(&mut draft, "d/s1", "d/s2", NodeOrigin::Base);
  if add_explicit_remove {
    draft.attribute("d/s1", "user.s1", b"");
  }
  (origin, increment(draft, 0, id_seed))
}

/// Builds Case 2 (2-way FIFO swap `s1 <-> s2`) and Case 3 (pre-existing HEAD hardlink `h -> d/s1`)
/// fixtures for `R34-M1` shared-inode xattr preservation.
fn assert_r34_m1_swap_and_preexisting_hardlink() {
  use crate::ops_doc::NodeOrigin;

  let o2 = crate::origin::Origin {
    specials: vec![("s1".into(), test_fifo(0)), ("s2".into(), test_fifo(1))],
    modes: vec![("s1".into(), 0o644), ("s2".into(), 0o644)],
    xattrs: vec![
      ("s1".into(), "user.s1".into(), b"V1".to_vec()),
      ("s2".into(), "user.s2".into(), b"V2".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.alone(OpKind::Unlink, "s1");
  d2.alone(OpKind::Unlink, "s2");
  draft_link(&mut d2, "s1", "s2", NodeOrigin::Base);
  draft_link(&mut d2, "s2", "s1", NodeOrigin::Base);
  let g2 = assert_r34_m1_shared_special_case(
    &o2,
    &increment(d2, 0, 1053),
    "s1",
    false,
    "R34-M1 case 2 swap",
  );
  assert_eq!(g2.special("s2"), Some(test_fifo(0)));
  assert_eq!(g2.xattr("s2", "user.s1"), Some(&b"V1"[..]));
  assert_eq!(g2.special("s1"), Some(test_fifo(1)));
  assert_eq!(g2.xattr("s1", "user.s2"), Some(&b"V2"[..]));

  let o3 = crate::origin::Origin {
    dirs: vec!["d".into()],
    specials: vec![("d/s1".into(), test_fifo(0)), ("d/s2".into(), test_fifo(1))],
    hardlinks: vec![("h".into(), "d/s1".into())],
    modes: vec![("d/s1".into(), 0o644), ("d/s2".into(), 0o644)],
    xattrs: vec![
      ("d/s1".into(), "user.s1".into(), b"V1".to_vec()),
      ("d/s2".into(), "user.s2".into(), b"V2".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d3 = Draft::default();
  d3.alone(OpKind::Unlink, "d/s1");
  d3.alone(OpKind::Unlink, "d/s2");
  d3.alone(OpKind::Rmdir, "d");
  d3.alone(OpKind::Mkdir, "d");
  draft_link(&mut d3, "d/s1", "d/s2", NodeOrigin::Base);
  let g3 =
    assert_r34_m1_shared_special_case(&o3, &increment(d3, 0, 1054), "d/s1", false, "R34-M1 case 3");
  assert_eq!(g3.xattr("h", "user.s1"), Some(&b"V1"[..]));
  assert_eq!(g3.xattr("d/s1", "user.s2"), Some(&b"V2"[..]));
}

/// Round-35 `R34-M1` + `M7`: Do rebase hardlink-shared HEAD special replacements across (1)
/// `Link(h -> d/s1)` with `d` recreated and `d/s1` replaced by `d/s2` (both distinct and identical
/// `SpecialNode`), (2) 2-way FIFO swap `s1 <-> s2`, (3) pre-existing HEAD hardlink `h -> d/s1`, and
/// (4) explicit `OpKind::RemoveXattr(d/s1, user.s1)` beside a materialized shared special (`M7`).
/// Expect: zero `RemoveXattr` on the shared inode (never clobbering `h`/`s2` on POSIX/APFS and
/// zero post-`Mknod` `ENOATTR`), exact POSIX oracle parity, and exact `recompose -> resubmit`
/// parity keeping `h` / `s2` on the base inode (`fifo(0)`, `user.s1 = V1`) separate from the newly
/// created `d/s1` / `s1` (`fifo(s2_mtime)`, `user.s2 = V2`).
#[test]
fn round35_r34_m1_shared_special_hardlink_xattrs_and_resubmit_parity() {
  for (label, s2_mtime, explicit_rm, seed) in [
    ("R34-M1 case 1 diff-mtime", 1i64, false, 1050u64),
    ("R34-M1 case 1 identical-fifo", 0i64, false, 1051u64),
    ("R34-M1 case 1 M7 explicit remove", 1i64, true, 1052u64),
  ] {
    let (origin, inc) = r34_m1_case1_fixture(s2_mtime, explicit_rm, seed);
    let g = assert_r34_m1_shared_special_case(&origin, &inc, "d/s1", true, label);
    assert_eq!(g.special("h"), Some(test_fifo(0)));
    assert_eq!(g.hardlink("h"), None);
    assert_eq!(g.xattr("h", "user.s1"), Some(&b"V1"[..]));
    assert_eq!(g.xattr("h", "user.s2"), None);
    assert_eq!(g.special("d/s1"), Some(test_fifo(s2_mtime)));
    assert_eq!(g.xattr("d/s1", "user.s1"), None);
    assert_eq!(g.xattr("d/s1", "user.s2"), Some(&b"V2"[..]));
  }
  assert_r34_m1_swap_and_preexisting_hardlink();
}

/// Verifies recreated-dir + `CopyTree` + post-copy vacate rebase is acyclic (`REPLAY_CYCLE_FALLBACKS
/// == 0`), orders `Rmdir(dir) < Mkdir(dir) < Copy(sub)`, and passes the POSIX oracle (`R34-M2`).
fn assert_r34_m2_recreated_dir_copy_acyclic(
  origin: &crate::origin::Origin,
  inc: &Increment,
  (dir, copy_sub): (&str, &str),
  label: &str,
) {
  use crate::increment::VolumeOp;
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(inc), Outcome::Accepted { version: 1 });
  let fb_before = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased { journal, .. } = head.rebase(inc) else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  let fb_after = super::REPLAY_CYCLE_FALLBACKS.with(std::cell::Cell::get);
  assert_eq!(
    fb_after, fb_before,
    "{label}: tripped REPLAY_CYCLE_FALLBACKS"
  );
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  let rmdir_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Rmdir { path } if path == dir))
    .unwrap_or_else(|| panic!("{label}: missing Rmdir({dir}): {journal:?}"));
  let mkdir_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Mkdir { path } if path == dir))
    .unwrap_or_else(|| panic!("{label}: missing Mkdir({dir}): {journal:?}"));
  let copy_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Copy { to, .. } if to == copy_sub))
    .unwrap_or_else(|| panic!("{label}: missing Copy({copy_sub}): {journal:?}"));
  assert!(
    rmdir_pos < mkdir_pos && mkdir_pos < copy_pos,
    "{label}: expected Rmdir({rmdir_pos}) < Mkdir({mkdir_pos}) < Copy({copy_pos}): {journal:?}"
  );
  assert_posix_rebase_oracle(head, inc, label);
}

/// Round-35 `R34-M2`: Do rebase recreated directories hosting nested `CopyTree` + post-copy vacates
/// (`Unlink` and `Rmdir`) across standing HEAD dirs, copied dirs, and 2-level nested recreations
/// with a pre-`Rmdir` sibling vacate. Expect: `REPLAY_CYCLE_FALLBACKS == 0`, strict
/// `Rmdir(anc) < Mkdir(anc) < Copy(anc/sub)` ordering, identical whole/parts journals, and exact
/// `PosixFs` replay (zero `ENOTEMPTY`).
#[test]
fn round35_r34_m2_recreated_dir_copytree_post_copy_vacate_acyclic() {
  // Case 1: Standing HEAD dir `d` (with pre-rmdir file `d/old`) recreated + Copy(s2->d/sub) + Unlink(d/sub/drop).
  let o1 = crate::origin::Origin {
    dirs: vec!["d".into(), "s2".into()],
    files: vec![
      ("d/old".into(), b"OLD".to_vec()),
      ("s2/keep".into(), b"KEEP".to_vec()),
      ("s2/drop".into(), b"DROP".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d1 = Draft::default();
  d1.alone(OpKind::Unlink, "d/old");
  d1.alone(OpKind::Rmdir, "d");
  d1.alone(OpKind::Mkdir, "d");
  d1.copy("d/sub", "s2", 0, false);
  d1.alone(OpKind::Unlink, "d/sub/drop");
  assert_r34_m2_recreated_dir_copy_acyclic(
    &o1,
    &increment(d1, 0, 1055),
    ("d", "d/sub"),
    "R34-M2 case 1",
  );

  // Case 2: Copied dir `c` emptied + recreated + Copy(s2->c/sub) + Unlink(c/sub/drop).
  let o2 = crate::origin::Origin {
    dirs: vec!["s1".into(), "s2".into()],
    files: vec![
      ("s1/f".into(), b"F".to_vec()),
      ("s2/keep".into(), b"KEEP".to_vec()),
      ("s2/drop".into(), b"DROP".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.copy("c", "s1", 0, false);
  d2.alone(OpKind::Unlink, "c/f");
  d2.alone(OpKind::Rmdir, "c");
  d2.alone(OpKind::Mkdir, "c");
  d2.copy("c/sub", "s2", 0, false);
  d2.alone(OpKind::Unlink, "c/sub/drop");
  assert_r34_m2_recreated_dir_copy_acyclic(
    &o2,
    &increment(d2, 0, 1056),
    ("c", "c/sub"),
    "R34-M2 case 2",
  );

  // Case 3: Copied dir `c` recreated + Copy(s2->c/sub) + Unlink(c/sub/g) + Rmdir(c/sub).
  let o3 = crate::origin::Origin {
    dirs: vec!["s1".into(), "s2".into()],
    files: vec![
      ("s1/f".into(), b"F".to_vec()),
      ("s2/g".into(), b"G".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut d3 = Draft::default();
  d3.copy("c", "s1", 0, false);
  d3.alone(OpKind::Unlink, "c/f");
  d3.alone(OpKind::Rmdir, "c");
  d3.alone(OpKind::Mkdir, "c");
  d3.copy("c/sub", "s2", 0, false);
  d3.alone(OpKind::Unlink, "c/sub/g");
  d3.alone(OpKind::Rmdir, "c/sub");
  assert_r34_m2_recreated_dir_copy_acyclic(
    &o3,
    &increment(d3, 0, 1057),
    ("c", "c/sub"),
    "R34-M2 case 3",
  );
}

/// Verifies recreated directory `RemoveXattr` hoisting strictly before `Rmdir < Mkdir` with zero
/// post-`Mkdir` `RemoveXattr`, POSIX oracle parity, and resubmit parity (`A-947` Round-35 `R34-M3`).
fn assert_r34_m3_recreated_dir_xattr_parity(
  origin: &crate::origin::Origin,
  inc: &Increment,
  (dir, attr): (&str, &str),
  label: &str,
) {
  use crate::increment::VolumeOp;
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(inc), Outcome::Accepted { version: 1 });
  assert_eq!(g_sub.xattr(dir, attr), None);
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  let rm_pos = journal
    .iter()
    .position(
      |op| matches!(op, VolumeOp::RemoveXattr { path, name } if path == dir && name == attr),
    )
    .unwrap_or_else(|| panic!("{label}: missing RemoveXattr({dir}, {attr}): {journal:?}"));
  let rmdir_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Rmdir { path } if path == dir))
    .unwrap_or_else(|| panic!("{label}: missing Rmdir({dir}): {journal:?}"));
  let mkdir_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Mkdir { path } if path == dir))
    .unwrap_or_else(|| panic!("{label}: missing Mkdir({dir}): {journal:?}"));
  assert!(
    rm_pos < rmdir_pos && rmdir_pos < mkdir_pos,
    "{label}: expected RemoveXattr({rm_pos}) < Rmdir({rmdir_pos}) < Mkdir({mkdir_pos}): {journal:?}"
  );
  assert!(
    !journal[mkdir_pos..]
      .iter()
      .any(|op| matches!(op, VolumeOp::RemoveXattr { path, .. } if path == dir)),
    "{label}: post-Mkdir RemoveXattr would fail APFS ENOATTR: {journal:?}"
  );
  assert_posix_rebase_oracle(head, inc, label);
  let mut g_resub = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &journal,
    &changed,
    label,
  );
  assert_eq!(
    g_resub.xattr(dir, attr),
    None,
    "{label}: resubmitted xattr resurrected"
  );
  assert_eq!(
    g_resub.head_identity(),
    g_sub.head_identity(),
    "{label}: identity diverged"
  );
}

/// Round-35 `R34-M3`: Do rebase recreated directories with xattrs: (1) copied dir
/// `Copy(src->dst)` followed by `Rmdir(dst/sub)`, `Mkdir(dst/sub)`, and
/// `RemoveXattr(dst/sub, user.k)`, (2) standing HEAD dir `d` recreated with explicit
/// `RemoveXattr(d, user.k)`, and (3) standing HEAD dir `d` recreated without explicit
/// `RemoveXattr`. Expect: `RemoveXattr` hoisted strictly before `Rmdir < Mkdir`, zero
/// post-`Mkdir` `RemoveXattr` (zero APFS `ENOATTR`), and exact `recompose -> resubmit` parity.
#[test]
fn round35_r34_m3_recreated_dir_xattr_hoisted_before_rmdir_for_copied_and_standing_dirs() {
  let o1 = crate::origin::Origin {
    dirs: vec!["src".into(), "src/sub".into()],
    xattrs: vec![("src/sub".into(), "user.k".into(), b"V".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d1 = Draft::default();
  d1.copy("dst", "src", 0, false);
  d1.alone(OpKind::Rmdir, "dst/sub");
  d1.alone(OpKind::Mkdir, "dst/sub");
  d1.attribute("dst/sub", "user.k", b"");
  assert_r34_m3_recreated_dir_xattr_parity(
    &o1,
    &increment(d1, 0, 1058),
    ("dst/sub", "user.k"),
    "R34-M3 case 1",
  );

  let o2 = crate::origin::Origin {
    dirs: vec!["d".into()],
    xattrs: vec![("d".into(), "user.k".into(), b"V".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.alone(OpKind::Rmdir, "d");
  d2.alone(OpKind::Mkdir, "d");
  d2.attribute("d", "user.k", b"");
  assert_r34_m3_recreated_dir_xattr_parity(
    &o2,
    &increment(d2, 0, 1059),
    ("d", "user.k"),
    "R34-M3 case 2",
  );

  let mut d3 = Draft::default();
  d3.alone(OpKind::Rmdir, "d");
  d3.alone(OpKind::Mkdir, "d");
  assert_r34_m3_recreated_dir_xattr_parity(
    &o2,
    &increment(d3, 0, 1060),
    ("d", "user.k"),
    "R34-M3 case 3",
  );
}

/// Verifies `Copy(src -> dst, replace: true)` + post-copy entry restatement matches direct `submit`
/// across whole/parts journals, POSIX oracle replay, and `recompose -> resubmit` (`R34-M5`).
fn assert_r34_m5_post_copy_parity(
  origin: &crate::origin::Origin,
  inc: &Increment,
  label: &str,
) -> Vec<crate::increment::VolumeOp> {
  let mut g_sub = Green::with_origin(origin.clone());
  assert_eq!(g_sub.submit(inc), Outcome::Accepted { version: 1 });
  let head = Green::with_origin(origin.clone());
  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = head.rebase(inc)
  else {
    panic!("{label}: rebase failed");
  };
  let RebasedParts::Rebased {
    journal: p_journal, ..
  } = head.rebase_establishing_parts(inc, BTreeSet::new())
  else {
    panic!("{label}: parts rebase failed");
  };
  assert_eq!(journal, p_journal, "{label}: whole vs parts journal");
  assert_posix_rebase_oracle(head, inc, label);
  let mut g_resub = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &journal,
    &changed,
    label,
  );
  assert_eq!(
    g_resub.head_identity(),
    g_sub.head_identity(),
    "{label}: identity diverged"
  );
  journal
}

/// Round-35 `R34-M5`: Do rebase post-`Copy(src -> dst, replace: true)` mutations where pre-copy
/// HEAD disagrees with the copied source tree `src`: (1) `src/x = Gone, dst/x = Sym` with
/// `Symlink(dst/x)` (`0 5 s`), (2) `src/x = Gone, dst/x = File` with `Create(dst/x) +
/// Insert(dst/x)` (`0 1 fxuf`), (3) `src/x = Gone, dst/x = Fifo` with `Mknod(dst/x)`, and (4)
/// `src/x = Fifo, dst/x = File` with `Unlink(dst/x)`. Expect: restatement checks effective
/// post-copy presence (no spurious `Unlink` on absent `dst/x`, emits `Create` before `Insert` on
/// absent `dst/x`, unlinks copied `Fifo` cleanly), identical whole/parts journals, POSIX oracle
/// parity, and exact `recompose -> resubmit` parity.
#[test]
fn round35_r34_m5_post_copy_replace_restate_reads_copied_tree() {
  use crate::increment::VolumeOp;

  // (1) src/x = Gone, dst/x = Sym(1) -> Copy(replace: true) + Symlink(dst/x, target2) (no Unlink).
  let o1 = crate::origin::Origin {
    dirs: vec!["src".into(), "dst".into()],
    symlinks: vec![("dst/x".into(), "target1".into())],
    ..crate::origin::Origin::default()
  };
  let mut d1 = Draft::default();
  d1.copy("dst", "src", 0, true);
  d1.naming(OpKind::Symlink, "dst/x", "target2");
  let j1 = assert_r34_m5_post_copy_parity(&o1, &increment(d1, 0, 1061), "R34-M5 symlink");
  assert!(
    !j1.iter().any(|op| matches!(op, VolumeOp::Unlink { .. })),
    "spurious Unlink: {j1:?}"
  );

  // (2) src/x = Gone, dst/x = File -> Copy(replace: true) + Create(dst/x) + Insert (must emit Create).
  let o2 = crate::origin::Origin {
    dirs: vec!["src".into(), "dst".into()],
    files: vec![("dst/x".into(), b"OLD".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d2 = Draft::default();
  d2.copy("dst", "src", 0, true);
  d2.alone(OpKind::Create, "dst/x");
  d2.content(OpKind::Insert, "dst/x", 0, b"NEW");
  let j2 = assert_r34_m5_post_copy_parity(&o2, &increment(d2, 0, 1062), "R34-M5 create");
  assert!(
    j2.iter()
      .any(|op| matches!(op, VolumeOp::Create { path } if path == "dst/x")),
    "missing Create(dst/x): {j2:?}"
  );

  // (3) src/x = Gone, dst/x = Fifo(1) -> Copy(replace: true) + Mknod(dst/x, Fifo(2)) (no Unlink).
  let o3 = crate::origin::Origin {
    dirs: vec!["src".into(), "dst".into()],
    specials: vec![("dst/x".into(), test_fifo(1))],
    ..crate::origin::Origin::default()
  };
  let mut d3 = Draft::default();
  d3.copy("dst", "src", 0, true);
  d3.content(OpKind::Mknod, "dst/x", 0, &test_fifo(2).encode());
  d3.mode("dst/x", 0o600);
  let j3 = assert_r34_m5_post_copy_parity(&o3, &increment(d3, 0, 1063), "R34-M5 mknod");
  assert!(
    !j3.iter().any(|op| matches!(op, VolumeOp::Unlink { .. })),
    "spurious Unlink: {j3:?}"
  );

  // (4) src/x = Fifo(1) with user.drop, dst/x = File -> Copy(replace: true) + Unlink(dst/x).
  let o4 = crate::origin::Origin {
    dirs: vec!["src".into(), "dst".into()],
    files: vec![("dst/x".into(), b"OLD".to_vec())],
    specials: vec![("src/x".into(), test_fifo(1))],
    modes: vec![("src/x".into(), 0o600)],
    xattrs: vec![("src/x".into(), "user.drop".into(), b"D".to_vec())],
    ..crate::origin::Origin::default()
  };
  let mut d4 = Draft::default();
  d4.copy("dst", "src", 0, true);
  d4.alone(OpKind::Unlink, "dst/x");
  let j4 = assert_r34_m5_post_copy_parity(&o4, &increment(d4, 0, 1064), "R34-M5 copied fifo");
  let copy_pos = j4
    .iter()
    .position(|op| matches!(op, VolumeOp::Copy { to, replace: true, .. } if to == "dst"))
    .unwrap_or_else(|| panic!("missing Copy(dst): {j4:?}"));
  let unlink_pos = j4
    .iter()
    .position(|op| matches!(op, VolumeOp::Unlink { path } if path == "dst/x"))
    .unwrap_or_else(|| panic!("missing Unlink(dst/x): {j4:?}"));
  assert!(copy_pos < unlink_pos, "expected Copy < Unlink: {j4:?}");
}

/// Asserts that submitting `draft` against `origin` refuses `MergeConflictClass::TypeChanged`.
fn assert_unsplit_special_type_changed(
  origin: &crate::origin::Origin,
  draft: Draft,
  seed: u64,
  label: &str,
) {
  let mut green = Green::with_origin(origin.clone());
  let out = green.submit(&increment(draft, 0, seed));
  assert!(
    matches!(
      out,
      Outcome::Conflict { ref windows }
        if windows.iter().any(|w| w.class == MergeConflictClass::TypeChanged)
    ),
    "{label}: expected TypeChanged conflict, got {out:?}"
  );
}

/// Round-36 `R35-S1`: Do finish and submit (1) an increment splitting 64 base FIFOs with 64
/// `NodeOrigin::Base` hard links under both whole `submit` and 1-unit-per-step `begin_computing`/
/// `computing_step`, (2) bare `Unlink + Mknod` without any separating `Base` link, and (3)
/// `Unlink + Mknod` paired only with a `NodeOrigin::Made` link. Expect: (1) stepped and whole
/// compute agree identically and `submit` accepts with every `h_i` keeping its old base FIFO and
/// every `s_i` holding its recreated FIFO; (2) and (3) both refuse `MergeConflictClass::TypeChanged`.
#[test]
fn round36_r35_s1_finishing_base_link_targets_index_stepped_and_exact() {
  // Shape: 64 split specials exercises multi-entry stepped `BaseLinkTargets -> Specials` cursor reset.
  const SPLIT_COUNT: i64 = 64;
  let mut origin = crate::origin::Origin::default();
  let mut draft = Draft::default();
  for idx in 0..SPLIT_COUNT {
    let s = format!("s_{idx:03}");
    let h = format!("h_{idx:03}");
    origin.specials.push((s.clone(), test_fifo(idx)));
    origin.modes.push((s.clone(), 0o600));
    draft_link(&mut draft, &h, &s, NodeOrigin::Base);
    draft.alone(OpKind::Unlink, &s);
    draft.content(OpKind::Mknod, &s, 0, &test_fifo(100 + idx).encode());
    draft.mode(&s, 0o600);
  }
  let inc = increment(draft, 0, 1070);
  let mut green = Green::with_origin(origin);
  let whole = green.compute(&inc).expect("computed whole");
  let mut computing = green.begin_computing(&inc);
  let stepped = loop {
    if let Some(done) = green.computing_step(&inc, &mut computing, &mut || true) {
      break done.expect("computed stepped");
    }
  };
  assert_eq!(stepped.applied(), whole.applied());
  assert!(matches!(green.submit(&inc), Outcome::Accepted { .. }));
  for idx in 0..SPLIT_COUNT {
    let (s, h) = (format!("s_{idx:03}"), format!("h_{idx:03}"));
    assert_eq!(green.special(&h), Some(test_fifo(idx)), "{h}");
    assert_eq!(green.hardlink(&h), None, "{h}");
    assert_eq!(green.special(&s), Some(test_fifo(100 + idx)), "{s}");
  }

  let single_origin = crate::origin::Origin {
    specials: vec![("s".into(), test_fifo(1))],
    modes: vec![("s".into(), 0o600)],
    ..crate::origin::Origin::default()
  };
  let mut bare = Draft::default();
  bare.alone(OpKind::Unlink, "s");
  bare.content(OpKind::Mknod, "s", 0, &test_fifo(2).encode());
  assert_unsplit_special_type_changed(&single_origin, bare, 1071, "bare Unlink+Mknod");

  let mut made_only = Draft::default();
  draft_link(&mut made_only, "h", "s", NodeOrigin::Made);
  made_only.alone(OpKind::Unlink, "s");
  made_only.content(OpKind::Mknod, "s", 0, &test_fifo(2).encode());
  assert_unsplit_special_type_changed(&single_origin, made_only, 1072, "Made-only Unlink+Mknod");

  // Cursor-reset guard (`A-947` Round-37 `R36-S1`): `z -> f` sorts strictly after `a`, so
  // `Stage::BaseLinkTargets` must reset `self.after = None` before `Stage::Specials` inspects `a`.
  assert_finishing_cursor_reset_refuses_lower_special();
}

/// Asserts that a `Base` hardlink (`z -> f`) sorting after a bare recreated special (`a`) still
/// refuses `TypeChanged` on `a` under both stepped and whole compute (`A-947` Round-37 `R36-S1`).
fn assert_finishing_cursor_reset_refuses_lower_special() {
  let origin = crate::origin::Origin {
    files: vec![("f".into(), b"file".to_vec())],
    specials: vec![("a".into(), test_fifo(1))],
    modes: vec![("f".into(), 0o600), ("a".into(), 0o600)],
    ..crate::origin::Origin::default()
  };
  let make_draft = || {
    let mut draft = Draft::default();
    draft_link(&mut draft, "z", "f", NodeOrigin::Base);
    draft.alone(OpKind::Unlink, "a");
    draft.content(OpKind::Mknod, "a", 0, &test_fifo(2).encode());
    draft
  };
  let inc = increment(make_draft(), 0, 1073);
  let green = Green::with_origin(origin.clone());
  let mut comp = green.begin_computing(&inc);
  let stepped = loop {
    if let Some(done) = green.computing_step(&inc, &mut comp, &mut || true) {
      break done.expect("computed stepped");
    }
  };
  assert!(
    stepped.windows().is_some_and(|windows| {
      windows
        .iter()
        .any(|w| w.path == "a" && w.class == MergeConflictClass::TypeChanged)
    }),
    "stepped z>a cursor-reset guard expected TypeChanged on a, got {stepped:?}"
  );
  assert_unsplit_special_type_changed(
    &origin,
    make_draft(),
    1073,
    "z>a BaseLinkTargets->Specials cursor reset",
  );
}

/// Asserts that `journal` has no `RemoveXattr` on `path` before `Unlink(path)`.
fn assert_no_pre_unlink_xattr_remove(journal: &[crate::increment::VolumeOp], path: &str) {
  use crate::increment::VolumeOp;
  let unlink_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Unlink { path: p } if p == path));
  let rm_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::RemoveXattr { path: p, .. } if p == path));
  assert!(
    !(unlink_pos.is_some() && rm_pos.is_some_and(|r| Some(r) < unlink_pos)),
    "shared special {path} must never hoist RemoveXattr before Unlink: {journal:?}"
  );
}

/// Asserts that `via_rebase` matches `direct` across all `count` FIFOs and odd split hardlinks.
fn assert_r36_p1_batch_matches(direct: &Green, via_rebase: &Green, count: i64) {
  for idx in 0..count {
    let f = format!("f_{idx:03}");
    assert_eq!(via_rebase.special(&f), direct.special(&f), "{f} special");
    assert_eq!(
      via_rebase.xattr(&f, "user.keep"),
      direct.xattr(&f, "user.keep"),
      "{f} user.keep"
    );
    assert_eq!(
      via_rebase.xattr(&f, "user.drop"),
      direct.xattr(&f, "user.drop"),
      "{f} user.drop"
    );
    if idx % 2 == 1 {
      let h = format!("h_{idx:03}");
      assert_eq!(via_rebase.special(&h), direct.special(&h), "{h} special");
      assert_eq!(
        via_rebase.xattr(&h, "user.keep"),
        Some(b"v1".as_slice()),
        "{h} shared base xattr preserved"
      );
    }
  }
}

/// Round-37 `R36-P1`: Do rebase a batch of 64 standing FIFOs carrying xattrs where odd indices are
/// split by `Base` hard links (`h_i -> f_i`) and even indices are unshared in-place updates (with
/// explicit `RemoveXattr` on unshared FIFOs). Expect: precomputed `base_linked_homes` preserves
/// exact shared-inode protection (zero pre-unlink `RemoveXattr` on odd shared FIFOs, pre-unlink
/// `RemoveXattr` + surviving-xattr preservation on even unshared FIFOs) and `rebase -> recompose
/// -> resubmit` matches direct `submit` on every path.
#[test]
fn round37_r36_p1_pre_remove_base_linked_homes_batch_exact() {
  // Shape: 64 FIFOs (32 shared, 32 unshared) exercises multi-entry `base_linked_homes` lookup.
  const COUNT: i64 = 64;
  let mut origin = crate::origin::Origin::default();
  let mut draft = Draft::default();
  for idx in 0..COUNT {
    let f = format!("f_{idx:03}");
    origin.specials.push((f.clone(), test_fifo(idx)));
    origin.modes.push((f.clone(), 0o600));
    origin
      .xattrs
      .push((f.clone(), "user.keep".into(), b"v1".to_vec()));
    if idx % 2 == 1 {
      let h = format!("h_{idx:03}");
      draft_link(&mut draft, &h, &f, NodeOrigin::Base);
      draft.alone(OpKind::Unlink, &f);
      draft.content(OpKind::Mknod, &f, 0, &test_fifo(100 + idx).encode());
      draft.mode(&f, 0o600);
    } else {
      origin
        .xattrs
        .push((f.clone(), "user.drop".into(), b"old".to_vec()));
      draft.content(OpKind::Mknod, &f, 0, &test_fifo(100 + idx).encode());
      draft.attribute(&f, "user.drop", &[]);
    }
  }
  let inc = increment(draft, 0, 1074);
  let mut direct = Green::with_origin(origin.clone());
  assert!(matches!(direct.submit(&inc), Outcome::Accepted { .. }));

  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = Green::with_origin(origin.clone()).rebase(&inc)
  else {
    panic!("expected Rebased");
  };
  let RebasedParts::Rebased {
    journal: parts_journal,
    ..
  } = Green::with_origin(origin.clone()).rebase_establishing_parts(&inc, BTreeSet::new())
  else {
    panic!("expected RebasedParts::Rebased");
  };
  assert_eq!(journal, parts_journal);
  for idx in 0..COUNT {
    if idx % 2 == 1 {
      assert_no_pre_unlink_xattr_remove(&journal, &format!("f_{idx:03}"));
    }
  }
  let via_rebase = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &journal,
    &changed,
    "R36-P1 batch",
  );
  assert_r36_p1_batch_matches(&direct, &via_rebase, COUNT);
}

/// Builds the origin and increment for [`round37_r36_p2_copy_prefix_index_latest_ancestor_and_uncovered_batch`].
fn r36_p2_copy_prefix_fixture(count: i64) -> (crate::origin::Origin, Increment) {
  let mut origin = crate::origin::Origin {
    files: vec![("src/file".into(), b"body".to_vec())],
    dirs: vec![
      "src".into(),
      "src/sub".into(),
      "src/sub/d".into(),
      "src_alt".into(),
      "src_alt/d".into(),
    ],
    modes: vec![("src/file".into(), 0o600)],
    xattrs: vec![
      ("src/sub/d".into(), "user.outer".into(), b"outer".to_vec()),
      ("src_alt/d".into(), "user.inner".into(), b"inner".to_vec()),
    ],
    ..crate::origin::Origin::default()
  };
  let mut draft = Draft::default();
  for idx in 0..count {
    draft.copy(&format!("c_{idx}"), "src", 0, false);
    let z = format!("z_{idx:03}");
    origin.specials.push((z.clone(), test_fifo(10 + idx)));
    origin.modes.push((z.clone(), 0o600));
    origin
      .xattrs
      .push((z.clone(), "user.z".into(), b"keep".to_vec()));
    draft.content(OpKind::Mknod, &z, 0, &test_fifo(200 + idx).encode());
  }
  draft.copy("c_1/sub", "src_alt", 0, true);
  draft.alone(OpKind::Rmdir, "c_1/sub/d");
  draft.alone(OpKind::Mkdir, "c_1/sub/d");
  (origin, increment(draft, 0, 1075))
}

/// Round-37 `R36-P2`: Do rebase an increment with 64 sibling `CopyTree` ops plus a nested
/// replacing copy (`c_1` -> `c_1/sub`) covering a recreated copied directory (`c_1/sub/d`)
/// alongside 64 uncovered standing FIFOs (`z_000..z_063`), all carrying xattrs. Expect:
/// `CopyPrefixIndex` resolves the latest covering copy ancestor (`c_1/sub` over shadowed `c_1`,
/// never colliding sibling prefixes `c_1` vs `c_10`), hoists `user.inner` (never `user.outer`)
/// strictly before `Rmdir`, and `rebase -> recompose -> resubmit` matches direct `submit`.
#[test]
fn round37_r36_p2_copy_prefix_index_latest_ancestor_and_uncovered_batch() {
  use crate::increment::VolumeOp;
  // Shape: 64 sibling copies + nested override covers sibling prefix collisions (`c_1`/`c_10`).
  const COUNT: i64 = 64;
  let (origin, inc) = r36_p2_copy_prefix_fixture(COUNT);
  let mut direct = Green::with_origin(origin.clone());
  let direct_out = direct.submit(&inc);
  assert!(
    matches!(direct_out, Outcome::Accepted { .. }),
    "direct submit refused: {direct_out:?}"
  );

  let Rebased::Rebased {
    version,
    changed,
    journal,
  } = Green::with_origin(origin.clone()).rebase(&inc)
  else {
    panic!("expected Rebased");
  };
  let RebasedParts::Rebased {
    journal: parts_journal,
    ..
  } = Green::with_origin(origin.clone()).rebase_establishing_parts(&inc, BTreeSet::new())
  else {
    panic!("expected RebasedParts::Rebased");
  };
  assert_eq!(journal, parts_journal);
  let rm_inner = journal.iter().position(|op| {
    matches!(op, VolumeOp::RemoveXattr { path, name } if path == "c_1/sub/d" && name == "user.inner")
  });
  let rmdir_pos = journal
    .iter()
    .position(|op| matches!(op, VolumeOp::Rmdir { path } if path == "c_1/sub/d"));
  assert!(
    rm_inner.is_some() && rmdir_pos.is_some() && rm_inner < rmdir_pos,
    "expected hoisted RemoveXattr(user.inner) < Rmdir(c_1/sub/d): {journal:?}"
  );
  assert!(
    !journal.iter().any(|op| {
      matches!(op, VolumeOp::RemoveXattr { path, name } if path == "c_1/sub/d" && name == "user.outer")
    }),
    "shadowed outer copy xattr user.outer must never be hoisted: {journal:?}"
  );
  let via_rebase = compose_and_submit_journal(
    || Green::with_origin(origin.clone()),
    version,
    &journal,
    &changed,
    "R36-P2 copy prefix index",
  );
  assert_eq!(via_rebase.xattr("c_1/sub/d", "user.inner"), None);
  assert_eq!(via_rebase.xattr("c_1/sub/d", "user.outer"), None);
  assert_eq!(via_rebase.special("z_000"), Some(test_fifo(200)));
  assert_eq!(
    via_rebase.xattr("z_000", "user.z"),
    Some(b"keep".as_slice())
  );
}
